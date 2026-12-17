use super::*;

async fn assert_response_status(
    response: axum::response::Response,
    expected: StatusCode,
    context: &str,
) -> axum::response::Response {
    if response.status() != expected {
        let actual = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        panic!(
            "{context}: expected {expected}, got {actual}; sanitized response body: {}",
            String::from_utf8_lossy(&body)
        );
    }
    response
}

#[tokio::test]
#[serial_test::serial]
async fn structured_purge_waits_for_a_pending_runner_retirement() -> anyhow::Result<()> {
    use crate::acp::runner_lifecycle::{test_support::FakeProcessControl, ProcessControl};
    use crate::acp::supervisor::test_support::{recording_gated_launcher, spawn_request, Gate};
    use crate::process::worker_registry;
    use std::sync::{atomic::Ordering, Arc};
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("purge pending handshake", "/tmp");
    row.view = crate::session::View::Structured;
    row.source_profile = "default".into();
    crate::server::test_support::seed_instances_on_disk_for_test(
        &row.source_profile,
        vec![row.clone()],
    );
    let control = Arc::new(FakeProcessControl::default());
    control.alive(4848);
    let gate = Gate::default();
    let (launcher, deleted) = recording_gated_launcher(
        &gate,
        4848,
        &row.id,
        "native-purge-id",
        Some(crate::process::ProcessBirthIdentity {
            boot_id: "fixture-boot".into(),
            start_id: format!("gated-original-4848-{}", row.id),
        }),
    );
    let state = crate::server::test_support::build_test_app_state_impl(
        vec![row.clone()],
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| {
            supervisor
                .with_process_control(control.clone())
                .with_launcher(launcher)
        },
    );
    let reservation = state
        .acp_supervisor
        .reserve_spawn(
            &row.id,
            crate::acp::supervisor::ResumeKind::SpawnFirst,
            crate::process::worker_registry::ResumeAuthority::Explicit,
        )
        .await?;
    let lease = reservation.lease().clone();
    let mut request = spawn_request(&row.id);
    request.source_profile = Some(row.source_profile.clone());
    let supervisor = state.acp_supervisor.clone();
    let spawner = tokio::spawn(async move { supervisor.spawn_inner(request, reservation).await });
    gate.entered.notified().await;
    let retirement = state.acp_supervisor.capture_retirement(&row.id)?;
    let identity = retirement.identity.expect("the gated runner was born");
    let finishing = super::delete::finish_structured_purge(&state, &row.id, &retirement);
    tokio::pin!(finishing);
    assert!(
        futures_util::poll!(&mut finishing).is_pending(),
        "purge cannot mark structured cleanup complete before retirement"
    );
    assert!(state.acp_supervisor.test_cancel_requested(&lease));
    assert!(matches!(
        state.acp_supervisor.forget_session(&row.id),
        Err(crate::acp::supervisor::SupervisorError::TeardownPending(_))
    ));
    gate.open.notify_one();
    finishing.await?;
    assert!(spawner.await?.is_err());
    assert!(deleted.load(Ordering::SeqCst));
    assert!(control.signals().contains(&(4848, "TERM")));
    assert!(!control.is_alive(identity));
    assert!(worker_registry::load(&row.id)?.is_none());
    assert!(!state.acp_supervisor.is_owned(&row.id).await);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn committed_purge_preserves_a_reused_rows_structured_projection() -> anyhow::Result<()> {
    use crate::session::deletion::{DeletionRequest, PurgeTransaction};
    for recovered_with_replacement_worker in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let mut row = Instance::new("original projection", "");
        let scratch = crate::session::scratch::provision_scratch_dir(&row.id)?;
        row.project_path = scratch.to_string_lossy().into_owned();
        row.scratch = true;
        row.view = crate::session::View::Structured;
        row.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let retirement = state.acp_supervisor.capture_retirement(&row.id)?;
        let request = DeletionRequest {
            session_id: row.id.clone(),
            instance: row.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        };
        let committed = tokio::task::spawn_blocking(move || {
            let Ok(transaction) = PurgeTransaction::reserve_unwatched(request)? else {
                anyhow::bail!("selected original row must reserve");
            };
            transaction
                .begin_irreversible(None)
                .map_err(|result| anyhow::anyhow!(result.errors.join("; ")))
        })
        .await??;
        let storage = Storage::open_unwatched("default")?;
        let (committed, retirement) = if recovered_with_replacement_worker {
            drop(committed);
            let mut recovered = tokio::task::spawn_blocking(|| {
                crate::session::deletion::recover_committed_purge(
                    &mut std::collections::HashSet::new(),
                )
            })
            .await??
            .expect("the removed original owner must recover");
            let retirement =
                recovered.capture_retirement_target(|id| {
                    assert!(storage.instance_lifecycle_lock_is_held_for_test(id),
                "recovery must freeze its target before releasing its real preparation flock");
                    state
                        .acp_supervisor
                        .capture_retirement(id)
                        .map_err(anyhow::Error::from)
                })?;
            (recovered, retirement)
        } else {
            (committed, retirement)
        };
        let owner_token = committed.owner_token().to_owned();
        let mut replacement = row.clone();
        replacement.title = "replacement without a worker".into();
        replacement.lifecycle_generation += 10;
        {
            let _identity = crate::session::acquire_session_identity_lock()?;
            let _lifecycle = storage.acquire_instance_lifecycle_lock(&row.id)?;
            storage.update(|rows, _| {
                rows.push(replacement.clone());
                Ok(())
            })?;
        }
        *state.instances.write().await = vec![replacement.clone()];
        let instance_held = state.instance_lock(&row.id).await.lock_owned().await;
        let submission_held = state.session_service.prompt_submission(&row.id).await;
        let sentinel = crate::acp::Event::Stopped {
            reason: "replacement transcript sentinel".into(),
            initiator: None,
        };
        state.acp_event_store.record(&row.id, 17, &sentinel)?;
        let replacement_commands = if recovered_with_replacement_worker {
            Some(
                state
                    .acp_supervisor
                    .test_insert_worker_cmd_recording(&row.id)
                    .await,
            )
        } else {
            None
        };
        let retirement_result =
            super::delete::finish_structured_purge(&state, &row.id, &retirement).await;
        if let Some(commands) = replacement_commands {
            assert!(
                retirement_result.is_err(),
                "old uncaptured owner must not adopt a replacement producer"
            );
            assert!(
                commands.lock().unwrap().is_empty(),
                "replacement received an old purge command"
            );
            assert_eq!(
                state.acp_supervisor.worker_state(&row.id).await,
                crate::daemon::AcpWorkerState::Running
            );
        } else {
            retirement_result?;
        }
        let result = super::delete::finish_committed_purge(state.clone(), committed).await?;
        assert!(!result.success, "a reused row must refuse original cleanup");
        assert!(!super::delete::release_removed_session_locks(&state, &row.id, "default").await?);
        let next_instance = state
            .session_service
            .instance_lock(&row.id)
            .await
            .lock_owned();
        tokio::pin!(next_instance);
        assert!(
            futures_util::poll!(&mut next_instance).is_pending(),
            "old purge split replacement instance authority"
        );
        let next_submission = state.session_service.prompt_submission(&row.id);
        tokio::pin!(next_submission);
        assert!(
            futures_util::poll!(&mut next_submission).is_pending(),
            "old purge split replacement submission authority"
        );
        drop(instance_held);
        drop(submission_held);
        let _instance = next_instance.await;
        let _submission = next_submission.await;
        assert_eq!(
            state.acp_event_store.highest_seq(&row.id),
            17,
            "original purge erased replacement event counter"
        );
        assert!(state.acp_event_store.replay_from(&row.id, 0).iter().any(|(_, event)| {
        matches!(event, crate::acp::Event::Stopped { reason, .. } if reason == "replacement transcript sentinel")
    }));
        assert_eq!(storage.load()?[0].title, replacement.title);
        assert!(scratch.exists());
        let journal: serde_json::Value = serde_json::from_slice(&std::fs::read(
            crate::session::get_app_dir()?.join("pending-purge-owners.json"),
        )?)?;
        assert!(journal["owners"]
            .as_array()
            .unwrap()
            .iter()
            .any(|owner| owner["token"] == owner_token));
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn removed_row_pruning_keeps_held_and_queued_instance_and_submission_authority_on_reuse(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("gate authority", "/tmp");
    row.source_profile = "default".into();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let storage = Storage::open_unwatched("default")?;
    {
        let instance_held = state.instance_lock(&row.id).await.lock_owned().await;
        let instance_waiter = state
            .session_service
            .instance_lock(&row.id)
            .await
            .lock_owned();
        tokio::pin!(instance_waiter);
        assert!(futures_util::poll!(&mut instance_waiter).is_pending());
        let submission_held = state.session_service.prompt_submission(&row.id).await;
        let submission_waiter = state.session_service.prompt_submission(&row.id);
        tokio::pin!(submission_waiter);
        assert!(futures_util::poll!(&mut submission_waiter).is_pending());
        storage.update(|rows, _| {
            rows.clear();
            Ok(())
        })?;
        state.instances.write().await.clear();
        assert!(super::delete::release_removed_session_locks(&state, &row.id, "default").await?);
        let mut reused = row.clone();
        reused.title = "reused gate authority".into();
        reused.lifecycle_generation += 1;
        storage.update(|rows, _| {
            rows.push(reused.clone());
            Ok(())
        })?;
        *state.instances.write().await = vec![reused];
        let later_instance = state.instance_lock(&row.id).await.lock_owned();
        tokio::pin!(later_instance);
        assert!(
            futures_util::poll!(&mut later_instance).is_pending(),
            "reuse split instance mutex authority"
        );
        let later_submission = state.session_service.prompt_submission(&row.id);
        tokio::pin!(later_submission);
        assert!(
            futures_util::poll!(&mut later_submission).is_pending(),
            "reuse split submission mutex authority"
        );
        drop(instance_held);
        let queued_instance = instance_waiter.await;
        assert!(futures_util::poll!(&mut later_instance).is_pending());
        drop(queued_instance);
        let instance = later_instance.await;
        drop(submission_held);
        let queued_submission = submission_waiter.await;
        assert!(futures_util::poll!(&mut later_submission).is_pending());
        drop(queued_submission);
        let submission = later_submission.await;
        drop(instance);
        drop(submission);
    }
    storage.update(|rows, _| {
        rows.clear();
        Ok(())
    })?;
    state.instances.write().await.clear();
    assert!(super::delete::release_removed_session_locks(&state, &row.id, "default").await?);
    assert!(!state.instance_locks.read().await.contains_key(&row.id));
    assert_eq!(state.session_service.prompt_locks_len().await, 0);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn committed_purge_settles_only_its_live_preconfiguration_producer() -> anyhow::Result<()> {
    use crate::session::deletion::{DeletionRequest, PurgeTransaction};
    for (tool, window, replacement) in [
        ("claude", 0, false),
        ("prime-agent", 0, false),
        ("claude", 1, false),
        ("prime-agent", 1, false),
        ("claude", 2, false),
        ("prime-agent", 2, false),
        ("claude", 3, false),
        ("prime-agent", 3, false),
        ("claude", 4, false),
        ("prime-agent", 4, false),
        ("claude", 0, true),
        ("prime-agent", 0, true),
    ] {
        let recovered = window != 0;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let mut row = Instance::new("preconfiguration producer", "");
        let scratch = crate::session::scratch::provision_scratch_dir(&row.id)?;
        row.project_path = scratch.to_string_lossy().into_owned();
        row.scratch = true;
        row.view = crate::session::View::Structured;
        row.source_profile = "default".into();
        row.tool = tool.into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let producer = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await?;
        let producer_lease = producer.lease().clone();
        producer_lease.set_admission(Some(crate::acp::supervisor::LaunchAdmission {
            store: Arc::new(Storage::open_unwatched(&row.source_profile)?),
            generation: row.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
        }));
        let retirement = state.acp_supervisor.capture_retirement(&row.id)?;
        assert!(retirement.identity.is_none());
        assert_eq!(
            retirement.prime,
            crate::acp::runner_lifecycle::PrimeOwnership::Unresolved
        );
        let frozen = retirement.clone();
        let request = DeletionRequest {
            session_id: row.id.clone(),
            instance: row.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        };
        let committed = tokio::task::spawn_blocking(move || {
            let Ok(transaction) = PurgeTransaction::reserve_unwatched(request)? else {
                anyhow::bail!("preconfiguration purge must reserve its row");
            };
            transaction
                .begin_irreversible(Some(&frozen))
                .map_err(|result| anyhow::anyhow!(result.errors.join("; ")))
        })
        .await??;
        let mut committed = if recovered {
            drop(committed);
            tokio::task::spawn_blocking(|| {
                crate::session::deletion::recover_committed_purge(
                    &mut std::collections::HashSet::new(),
                )
            })
            .await??
            .expect("live producer owner must recover")
        } else {
            committed
        };
        if replacement {
            drop(producer);
            assert!(producer_lease.was_cancelled_before_birth());
            assert!(producer_lease.spawned_runner().is_none());
            let storage = Arc::new(Storage::open_unwatched("default")?);
            let mut newer_row = row.clone();
            newer_row.title = "replacement row".into();
            newer_row.lifecycle_generation += 2;
            storage.update(|rows, _| {
                rows.push(newer_row.clone());
                Ok(())
            })?;
            let newer = state
                .acp_supervisor
                .reserve_spawn(
                    &row.id,
                    crate::acp::supervisor::ResumeKind::SpawnFirst,
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await?;
            newer
                .lease()
                .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                    store: storage.clone(),
                    generation: newer_row.lifecycle_generation,
                    namespace: Some(state.profile_namespace.clone()),
                }));
            let mut current = state.acp_supervisor.capture_retirement(&row.id)?;
            assert!(
                committed.ensure_retirement_target(&mut current).is_err(),
                "an old owner cannot cancel a newer producer epoch"
            );
            assert!(
                super::delete::finish_structured_purge(&state, &row.id, &retirement)
                    .await
                    .is_err()
            );
            assert!(
                !newer.lease().cancellation().is_cancelled(),
                "a frozen old request cannot cancel an unborn replacement"
            );
            committed.complete_retirement(&retirement)?;
            assert!(
                state
                    .acp_supervisor
                    .acknowledge_retirement(&retirement)
                    .is_err(),
                "an old durable receipt cannot acknowledge the newer lease"
            );
            let result =
                tokio::task::spawn_blocking(move || committed.finish(|_, _| Ok(()))).await?;
            assert!(
                !result.success,
                "positive old no-child proof cannot erase a replacement row"
            );
            assert!(scratch.exists());
            assert_eq!(storage.load()?[0].title, "replacement row");
            drop(newer);
            continue;
        }
        let mut retirement = if recovered {
            drop(retirement);
            committed.capture_retirement_target(|id| {
                state
                    .acp_supervisor
                    .capture_retirement(id)
                    .map_err(Into::into)
            })?
        } else {
            retirement
        };
        committed.ensure_retirement_target(&mut retirement)?;
        committed.release_retirement_exclusion();
        let cancellation = producer.lease().cancellation().clone();
        let producer = if window == 4 {
            drop(producer);
            assert!(producer_lease.was_cancelled_before_birth());
            assert!(producer_lease.spawned_runner().is_none());
            None
        } else {
            Some(producer)
        };
        let cleanup_state = state.clone();
        let target = retirement.clone();
        let id = row.id.clone();
        let finishing = tokio::spawn(async move {
            super::delete::finish_structured_purge(&cleanup_state, &id, &target).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), cancellation.cancelled()).await?;
        if window != 4 {
            assert!(
                !finishing.is_finished(),
                "cancellation alone must not finish a live producer"
            );
        }
        let (mut committed, retirement) = if recovered {
            if window >= 2 {
                drop(producer);
                assert!(producer_lease.was_cancelled_before_birth());
                assert!(producer_lease.spawned_runner().is_none());
                state.acp_supervisor.retry_pending_teardowns().await;
                let settled =
                    tokio::time::timeout(std::time::Duration::from_secs(10), finishing).await?;
                settled??;
                committed.complete_retirement(&retirement)?;
                if window == 2 {
                    use crate::acp::runner_lifecycle::{
                        LifecycleTable, PrimeOwnership, ResumeKind,
                    };
                    let epoch = retirement.lease.as_ref().unwrap().epoch();
                    let mut restarted = LifecycleTable::new(epoch);
                    let replacement = restarted.admit(&row.id, ResumeKind::Spawn).unwrap();
                    assert_eq!(replacement.epoch(), epoch);
                    restarted.begin_stop(&row.id, "user_stopped", true);
                    assert!(restarted.abandon(&replacement));
                    let mut foreign = crate::acp::supervisor::RetirementTarget {
                        lease: Some(replacement.clone()),
                        identity: None,
                        scopes: Vec::new(),
                        prime: PrimeOwnership::NotPrime,
                        journalled: false,
                    };
                    assert!(committed.ensure_retirement_target(&mut foreign).is_err(),
                        "same SID and numeric epoch in a new construction cannot borrow the old durable proof");
                    assert!(scratch.exists());
                    assert!(
                        replacement.was_cancelled_before_birth(),
                        "the foreign construction completed its own real cancellation barrier"
                    );
                    assert!(
                        state
                            .acp_supervisor
                            .capture_retirement(&row.id)?
                            .lease
                            .is_some(),
                        "rejected foreign authority cannot release the original journal debt"
                    );
                }
                if window == 3 {
                    state.acp_supervisor.acknowledge_retirement(&retirement)?;
                }
                drop(retirement);
                drop(committed);
            } else {
                finishing.abort();
                assert!(finishing.await.unwrap_err().is_cancelled());
                drop(retirement);
                drop(committed);
                drop(producer);
                assert!(producer_lease.was_cancelled_before_birth());
                assert!(producer_lease.spawned_runner().is_none());
                state.acp_supervisor.retry_pending_teardowns().await;
            }
            let mut committed = tokio::task::spawn_blocking(|| {
                crate::session::deletion::recover_committed_purge(
                    &mut std::collections::HashSet::new(),
                )
            })
            .await??
            .expect("interrupted exact-epoch owner must recover");
            let retirement = committed.capture_retirement_target(|id| {
                state
                    .acp_supervisor
                    .capture_retirement(id)
                    .map_err(Into::into)
            })?;
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                super::delete::finish_structured_purge(&state, &row.id, &retirement),
            )
            .await??;
            (committed, retirement)
        } else {
            drop(producer);
            assert!(producer_lease.was_cancelled_before_birth());
            assert!(producer_lease.spawned_runner().is_none());
            state.acp_supervisor.retry_pending_teardowns().await;
            let settled =
                tokio::time::timeout(std::time::Duration::from_secs(10), finishing).await?;
            settled??;
            (committed, retirement)
        };
        if window != 3 {
            assert!(
                matches!(
                    state
                        .acp_supervisor
                        .reserve_spawn(
                            &row.id,
                            crate::acp::supervisor::ResumeKind::SpawnFirst,
                            crate::process::worker_registry::ResumeAuthority::Explicit
                        )
                        .await,
                    Err(crate::acp::supervisor::SupervisorError::TeardownPending(_))
                ),
                "completed construction remains admission-fenced before durable acknowledgement"
            );
        }
        committed.complete_retirement(&retirement)?;
        state.acp_supervisor.acknowledge_retirement(&retirement)?;
        let result = tokio::task::spawn_blocking(move || committed.finish(|_, _| Ok(()))).await?;
        assert!(result.success, "{result:?}");
        assert!(!scratch.exists());
        assert!(Storage::open_unwatched("default")?.load()?.is_empty());
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
        assert!(crate::session::deletion::recover_committed_purge(
            &mut std::collections::HashSet::new()
        )?
        .is_none());
        assert!(state
            .acp_supervisor
            .capture_retirement(&row.id)?
            .lease
            .is_none());
        let next = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await?;
        drop(next);
        assert!(
            state
                .acp_supervisor
                .capture_retirement(&row.id)?
                .lease
                .is_none(),
            "ordinary cancellation cannot retain a journal acknowledgement debt"
        );
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn committed_structured_purge_releases_admission_exclusion_before_retirement(
) -> anyhow::Result<()> {
    use crate::acp::runner_lifecycle::{test_support::FakeProcessControl, ProcessControl};
    use crate::acp::supervisor::test_support::{recording_gated_launcher, spawn_request, Gate};
    use crate::session::deletion::{DeletionRequest, PurgeTransaction};
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    for (recovered, running) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut exited = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()?;
        let pid = exited.id();
        anyhow::ensure!(exited.wait()?.success(), "process fixture failed");
        let mut row = Instance::new("purge admission", "");
        let scratch = crate::session::scratch::provision_scratch_dir(&row.id)?;
        row.project_path = scratch.to_string_lossy().into_owned();
        row.scratch = true;
        row.view = crate::session::View::Structured;
        row.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let control = Arc::new(FakeProcessControl::default());
        control.alive(pid);
        let gate = Gate::default();
        let (launcher, _) = recording_gated_launcher(
            &gate,
            pid,
            &row.id,
            "native-purge-admission",
            Some(crate::process::ProcessBirthIdentity {
                boot_id: "fixture-boot".into(),
                start_id: format!("gated-original-{pid}-{}", row.id),
            }),
        );
        let state = crate::server::test_support::build_test_app_state_impl(
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            None,
            false,
            |_| {},
            |supervisor| {
                supervisor
                    .with_process_control(control.clone())
                    .with_launcher(launcher)
            },
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let reservation = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await?;
        let mut request = spawn_request(&row.id);
        request.source_profile = Some(row.source_profile.clone());
        let supervisor = state.acp_supervisor.clone();
        let spawner =
            tokio::spawn(async move { supervisor.spawn_inner(request, reservation).await });
        gate.entered.notified().await;
        let spawner = if running {
            gate.open.notify_one();
            spawner.await??;
            assert_eq!(
                state.acp_supervisor.worker_state(&row.id).await,
                crate::daemon::AcpWorkerState::Running
            );
            None
        } else {
            Some(spawner)
        };
        let deletion = DeletionRequest {
            session_id: row.id.clone(),
            instance: row.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        };
        let retirement = state.acp_supervisor.capture_retirement(&row.id)?;
        let identity = retirement.identity.expect("the gated runner was born");
        let committed = tokio::task::spawn_blocking(move || {
            let Ok(transaction) = PurgeTransaction::reserve_unwatched(deletion)? else {
                anyhow::bail!("purge must reserve the selected row");
            };
            transaction
                .begin_irreversible(None)
                .map_err(|result| anyhow::anyhow!(result.errors.join("; ")))
        })
        .await??;
        let mut committed = if recovered {
            drop(committed);
            tokio::task::spawn_blocking(|| {
                crate::session::deletion::recover_committed_purge(
                    &mut std::collections::HashSet::new(),
                )
            })
            .await??
            .expect("committed owner must recover")
        } else {
            committed
        };
        let mut retirement = if recovered {
            committed.capture_retirement_target(|id| {
                state
                    .acp_supervisor
                    .capture_retirement(id)
                    .map_err(anyhow::Error::from)
            })?
        } else {
            retirement
        };
        committed.ensure_retirement_target(&mut retirement)?;
        committed.release_retirement_exclusion();
        let storage = Storage::open_unwatched("default")?;
        assert!(
            storage.load()?.is_empty(),
            "row removal must already be durable"
        );
        let held = storage.instance_lifecycle_lock_is_held_for_test(&row.id);
        // Always release the producer, including the red lock-inversion assertion path.
        gate.open.notify_one();
        assert!(!held, "committed purge must release the launch admission flock before retirement (recovered={recovered})");
        super::delete::finish_structured_purge(&state, &row.id, &retirement).await?;
        if let Some(spawner) = spawner {
            assert!(matches!(
                spawner.await?,
                Err(crate::acp::supervisor::SupervisorError::SessionGone(_))
            ));
        }
        assert!(!control.is_alive(identity));
        assert!(
            matches!(
                state
                    .acp_supervisor
                    .reserve_spawn(
                        &row.id,
                        crate::acp::supervisor::ResumeKind::SpawnFirst,
                        crate::process::worker_registry::ResumeAuthority::Explicit,
                    )
                    .await,
                Err(crate::acp::supervisor::SupervisorError::TeardownPending(_))
            ),
            "physical retirement must retain the journal fence until durable acknowledgement (running={running}, recovered={recovered})"
        );
        committed.complete_retirement(&retirement)?;
        state.acp_supervisor.acknowledge_retirement(&retirement)?;
        let result = tokio::task::spawn_blocking(move || committed.finish(|_, _| Ok(()))).await?;
        assert!(result.success, "{result:?}");
        assert!(!scratch.exists());
        assert!(!control.is_alive(identity));
        assert!(crate::process::worker_registry::load(&row.id)?.is_none());
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
        assert!(crate::session::deletion::recover_committed_purge(
            &mut std::collections::HashSet::new()
        )?
        .is_none());
        let next = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await?;
        drop(next);
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn create_receipts_include_published_rows_and_idempotent_retries() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let project = tempfile::tempdir()?;
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let _storage = Storage::new("creation-receipt", state.file_watch.clone())?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let mut created_id = None;
    let mut panes = Vec::new();
    for expected_status in [StatusCode::CREATED, StatusCode::OK] {
        let body = serde_json::from_value(serde_json::json!({
            "title": "creation receipt", "path": project.path(),
            "tool": "claude", "command_override": "sleep 120",
            "profile": "creation-receipt", "idempotency_key": "one-creation",
            "group": "team/sub",
            "fork_session_id": created_id.is_some().then_some("missing-parent")
        }))?;
        let response = create_session(
            State(state.clone()),
            axum::extract::Query(create::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(body)),
        )
        .await
        .into_response();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        for instance in _storage.load()? {
            panes.push(crate::tmux::test_helpers::TmuxTestSession::from_name(
                crate::tmux::Session::generate_name(&instance.id, &instance.title),
            ));
        }
        assert_eq!(
            status,
            expected_status,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let row: SessionResponse = serde_json::from_slice(&bytes)?;
        let epoch = headers
            .get(crate::daemon::RUNTIME_EPOCH_HEADER)
            .expect("creation must return its publication epoch")
            .to_str()?;
        let revision = headers
            .get(crate::daemon::RUNTIME_REVISION_HEADER)
            .expect("creation must return its publication revision")
            .to_str()?
            .parse::<u64>()?;
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(snapshot.value.cursor.epoch, epoch);
        assert!(snapshot.value.cursor.revision >= revision);
        let published = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|item| item.id == row.id)
            .expect("the receipt precedes the canonical row");
        assert_eq!(published.profile, "creation-receipt");
        let profile = snapshot
            .value
            .contents
            .profiles
            .iter()
            .find(|profile| profile.name == "creation-receipt")
            .unwrap();
        assert!(profile.groups.iter().any(|group| group.path == "team"));
        assert!(profile.groups.iter().any(|group| group.path == "team/sub"));
        if let Some(id) = &created_id {
            assert_eq!(&row.id, id, "retry created another session");
        }
        created_id = Some(row.id);
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn an_always_yolo_agent_records_yolo_mode_whatever_the_request_says() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let adapters = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::test_support::write_stub_adapter(adapters.path(), "pi-acp");
    crate::session::test_support::write_stub_adapter(adapters.path(), "own-pi-acp");
    crate::session::config::update_config(|config| {
        for (name, base) in [("my-pi", "pi"), ("own-pi", "pi")] {
            config
                .session
                .custom_agents
                .insert(name.into(), base.into());
            config
                .session
                .agent_detect_as
                .insert(name.into(), base.into());
        }
        config
            .session
            .agent_acp_cmd
            .insert("own-pi".into(), "own-pi-acp".into());
    })?;
    let project = tempfile::tempdir()?;
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(Vec::new(), launcher);
    let storage = Storage::new("always-yolo", state.file_watch.clone())?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let mut panes = Vec::new();
    let mut guarded = std::collections::HashSet::new();
    // A structured session runs the agent `agent_name` picks, not `tool`.
    let terminal = serde_json::json!({ "command_override": "sleep 120" });
    let structured = |agent: &str| serde_json::json!({ "view": "structured", "agent_name": agent });
    for (tool, extra, expected) in [
        ("pi", terminal.clone(), true),
        ("claude", terminal.clone(), false),
        ("pi", structured("claude"), false),
        ("claude", structured("pi"), true),
        // A custom agent without its own adapter runs the base it inherits.
        ("claude", structured("my-pi"), true),
        // One with its own adapter runs that in a structured session, and the base CLI in a terminal.
        ("claude", structured("own-pi"), false),
        ("own-pi", terminal, true),
    ] {
        let label = format!("{tool} {extra}");
        let mut body = serde_json::json!({
            "title": format!("yolo {tool}"), "path": project.path(),
            "tool": tool, "profile": "always-yolo", "yolo_mode": false,
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let body = serde_json::from_value(body)?;
        let response = create_session(
            State(state.clone()),
            axum::extract::Query(create::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(body)),
        )
        .await
        .into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        for instance in storage.load()? {
            if !guarded.insert(instance.id.clone()) {
                continue;
            }
            panes.push(crate::tmux::test_helpers::TmuxTestSession::from_name(
                crate::tmux::Session::generate_name(&instance.id, &instance.title),
            ));
        }
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{label}: {}",
            String::from_utf8_lossy(&bytes)
        );
        let row: SessionResponse = serde_json::from_slice(&bytes)?;
        assert_eq!(row.yolo_mode, expected, "{label}");
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn a_workspace_keeps_its_launch_repo_agent_detect_as() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let adapters = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::test_support::write_stub_adapter(adapters.path(), "pi-acp");
    let workspaces = tempfile::tempdir()?;
    crate::session::config::update_config(|config| {
        config
            .session
            .custom_agents
            .insert("my-pi".into(), "pi".into());
        config.worktree.workspace_path_template =
            format!("{}/{{session-id}}", workspaces.path().display());
    })?;
    let (project, _repo) = crate::git::test_support::init_repo();
    std::fs::create_dir(project.path().join(".agent-of-empires"))?;
    std::fs::write(
        project.path().join(".agent-of-empires/config.toml"),
        "[session.agent_detect_as]\nmy-pi = \"pi\"\n",
    )?;
    let (launched_tx, mut launched) = tokio::sync::mpsc::unbounded_channel();
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _id| {
        let _ = launched_tx.send(config);
        Box::pin(async {
            Err::<crate::acp::acp_client::AcpClient, _>(crate::acp::acp_client::AcpError::Spawn(
                "test launcher".into(),
            ))
        })
    });
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(Vec::new(), launcher);
    let _storage = Storage::new("detect", state.file_watch.clone())?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let (status, json) = post_create(
        &state,
        serde_json::json!({
            "title": "detect", "path": project.path(), "tool": "my-pi", "view": "structured",
            "profile": "detect",
            "worktree_branch": "feat/detect", "create_new_branch": true, "workspace": true,
        }),
    )
    .await;
    let instance = state.instances.read().await.first().cloned();
    if let Some(instance) = &instance {
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&instance.id, &instance.title),
        );
    }
    assert_eq!(status, StatusCode::CREATED, "{json}");
    let instance = instance.expect("created row");
    let checkout = &instance.workspace_info.as_ref().expect("workspace").repos[0].worktree_path;
    assert_eq!(instance.view, crate::session::View::Structured, "{json}");
    let launch = tokio::time::timeout(std::time::Duration::from_secs(30), launched.recv())
        .await?
        .expect("structured creation launches the agent");
    assert_eq!(launch.agent_key, "pi");
    assert_eq!(
        launch.wrapper_substitution,
        Some(("my-pi".to_string(), "pi".to_string()))
    );
    assert_eq!(launch.cwd, std::path::Path::new(&instance.project_path));
    assert_eq!(launch.config_path, std::path::Path::new(checkout));
    let restart = crate::server::api::acp::spawn_request_for(&instance, "pi".into(), None);
    assert_eq!(restart.config_path, std::path::Path::new(checkout));
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn canonical_fork_refusals_do_not_create_sessions() -> anyhow::Result<()> {
    async fn request(state: Arc<AppState>, body: serde_json::Value) -> axum::response::Response {
        create_session(
            State(state),
            axum::extract::Query(create::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(create_body_from_json(body))),
        )
        .await
        .into_response()
    }

    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir()?;
    let mut source = Instance::new("fork source", project.path().to_str().unwrap());
    source.source_profile = "fork-source".into();
    source.tool = "claude".into();
    source.status = Status::Stopped;
    source.agent_session_id = Some("11111111-1111-4111-8111-111111111111".into());
    let id = source.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![source.clone()]);
    let storage = Storage::new("fork-source", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(source.clone());
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    for (row, raw, tool, expected) in [
        (
            Some("missing-parent"),
            None,
            "claude",
            StatusCode::NOT_FOUND,
        ),
        (Some(id.as_str()), None, "codex", StatusCode::BAD_REQUEST),
        (
            Some(id.as_str()),
            Some("parent-id"),
            "claude",
            StatusCode::BAD_REQUEST,
        ),
        (None, Some("../escape"), "claude", StatusCode::BAD_REQUEST),
    ] {
        let response = request(
            state.clone(),
            serde_json::json!({
                "path": project.path(), "profile": "fork-source", "tool": tool,
                "fork_session_id": row, "fork_from": raw,
            }),
        )
        .await;
        assert_eq!(response.status(), expected);
    }
    state.instances.write().await[0].try_acquire_lifecycle_reservation(
        crate::session::LifecycleOperation::Launch,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;
    let body = serde_json::json!({
        "path": project.path(), "profile": "fork-source", "tool": "claude",
        "fork_session_id": id,
    });
    let response = request(state.clone(), body.clone()).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::LifecycleLocked)
    );
    {
        let mut rows = state.instances.write().await;
        rows[0].lifecycle_reservation = None;
        rows[0].agent_session_id = None;
    }
    assert_eq!(
        request(state.clone(), body).await.status(),
        StatusCode::BAD_REQUEST
    );
    let snapshot = state.runtime.snapshot(&state).await?;
    assert_eq!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        vec![id.as_str()]
    );
    let cityhall = crate::server::test_support::build_test_app_state_cityhall(vec![source]);
    for parent in [id.as_str(), "missing-parent"] {
        let response = request(
            cityhall.clone(),
            serde_json::json!({
                "path": project.path(), "tool": "claude", "fork_session_id": parent,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
            Some(crate::daemon::ApiErrorCode::CityhallMode)
        );
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn tool_ensure_refuses_restricted_or_degraded_runtime() {
    let _home = crate::session::test_support::isolate_app_dir();
    for (read_only, cityhall, degraded, status, code) in [
        (
            true,
            false,
            false,
            StatusCode::FORBIDDEN,
            Some(crate::daemon::ApiErrorCode::ReadOnly),
        ),
        (
            false,
            true,
            false,
            StatusCode::FORBIDDEN,
            Some(crate::daemon::ApiErrorCode::CityhallMode),
        ),
        (false, false, true, StatusCode::SERVICE_UNAVAILABLE, None),
    ] {
        let row = Instance::new("denied tool", "/unused-tool-project");
        let id = row.id.clone();
        let state =
            crate::server::test_support::build_test_app_state_configured(vec![row], |state| {
                state.read_only = read_only;
                state.cityhall_mode = cityhall;
            });
        if degraded {
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::Metadata,
                profiles: Vec::new(),
            };
        }
        let response = ensure_tool(
            State(state),
            Path(id),
            Ok(Json(crate::daemon::EnsureToolBody {
                tool_name: "probe".into(),
                size: None,
                adoption: None,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), status);
        assert_eq!(
            crate::daemon::ApiErrorCode::from_headers(status, response.headers(), false),
            code
        );
        assert!(!response
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
    }
}

#[tokio::test]
#[serial_test::serial]
async fn metadata_commit_rejects_partial_rows_without_rewriting_them() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("complete commit", "/tmp/complete-commit");
    row.source_profile = "complete".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);

    let storage = Storage::new("complete", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let mut partial: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(storage.sessions_path())?)?;
    partial.push(serde_json::json!({"id": 5}));
    let damaged = serde_json::to_vec(&partial)?;
    std::fs::write(storage.sessions_path(), &damaged)?;
    let response = update_session_pin(
        State(state.clone()),
        Path(id.clone()),
        axum::http::HeaderMap::new(),
        Ok(Json(serde_json::from_value(
            serde_json::json!({"pinned": true}),
        )?)),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response
        .headers()
        .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
    assert_eq!(std::fs::read(storage.sessions_path())?, damaged);
    assert!(!storage
        .sessions_path()
        .with_file_name("sessions.corrupt.jsonl")
        .exists());
    assert_eq!(
        *state.canonical_health.read().await,
        crate::daemon::RuntimeHealth::Degraded {
            code: crate::daemon::ReloadFailureCode::ProfileData,
            profiles: vec!["complete".into()],
        }
    );
    let rows = state.instances.read().await;
    assert!(!rows.iter().find(|row| row.id == id).unwrap().is_pinned());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn trash_preserves_idempotency_and_rejects_stale_generations_or_profiles(
) -> anyhow::Result<()> {
    use crate::session::LifecycleOperation;
    for (already_trashed, precondition, omit_body, peer, wrong_profile) in [
        (false, true, false, None, false),
        (true, true, false, None, false),
        (true, false, false, None, false),
        (true, false, true, None, false),
        (true, false, false, Some(LifecycleOperation::Purge), false),
        (true, false, false, Some(LifecycleOperation::Trash), false),
        (false, false, false, None, true),
        (true, false, false, None, true),
    ] {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let mut row = Instance::new("stale trash", "/tmp/stale-trash");
        row.source_profile = "receipt".into();
        let expected_generation = row.lifecycle_generation;
        row.lifecycle_generation += 1;
        if already_trashed {
            row.trash();
        }
        if let Some(operation) = peer {
            row.try_acquire_lifecycle_reservation(
                operation,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )?;
        }
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let before = std::fs::read(storage.sessions_path())?;
        let response = trash_session(
            State(state.clone()),
            Path(id),
            (!omit_body).then_some(Json(TrashSessionBody {
                kill_pane: true,
                expected_generation: precondition.then_some(expected_generation),
                expected_profile: wrong_profile.then(|| "different-profile".into()),
            })),
        )
        .await
        .into_response();
        let response = assert_response_status(
            response,
            if precondition || peer.is_some() || wrong_profile {
                StatusCode::CONFLICT
            } else {
                StatusCode::OK
            },
            "Trash generation/idempotency",
        )
        .await;
        if precondition || wrong_profile {
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::LifecycleSuperseded.as_str()
            );
        }
        if peer.is_some() {
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::LifecycleLocked.as_str()
            );
        }
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        if precondition || peer.is_some() || wrong_profile {
            assert!(!response
                .headers()
                .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        } else {
            assert!(response
                .headers()
                .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let body: serde_json::Value = serde_json::from_slice(&body)?;
            assert_eq!(body["outcome"]["relocation"]["status"], "skipped", "{body}");
        }
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn trash_teardown_failure_allows_explicit_restore_and_purge() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    for restore_first in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        let project = tempfile::tempdir()?;
        let mut row = Instance::new("failed trash teardown", project.path().to_str().unwrap());
        row.source_profile = "receipt".into();
        row.view = crate::session::View::Terminal;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let name = crate::server::pane::respawn_paired_if_dead(&state, &id, &row, 0).await?;
        let pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        assert!(crate::tmux::session_exists(pane.name()));
        let tmux = which::which("tmux")?;
        let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\nif [ \"$arg\" = kill-session ]; then echo teardown-fault >&2; exit 1; fi\ndone\nexec {} \"$@\"\n",
        shell_words::quote(tmux.to_str().unwrap()),
    );
        let fault = crate::session::test_support::install_login_shell_path_command(
            project.path(),
            "tmux",
            &script,
        );
        let response = trash_session(State(state.clone()), Path(id.clone()), None)
            .await
            .into_response();
        drop(fault);
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(
            body["outcome"]["relocation"]["status"], "teardown_failed",
            "{body}"
        );
        let stored = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(stored.is_trashed());
        assert_eq!(stored.status, Status::Error);
        assert!(stored.lifecycle_reservation.is_none());
        if restore_first {
            let response = restore_session(State(state.clone()), Path(id.clone()))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = delete_session(State(state), Path(id.clone()), None)
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!storage.load()?.iter().any(|row| row.id == id));
        assert!(!crate::tmux::session_exists(pane.name()));
    }
    Ok(())
}

/// A failed Trash teardown leaves the pane alive; the startup sweep must not
/// move the checkout out from under it.
#[tokio::test]
#[serial_test::serial]
async fn startup_reconcile_keeps_worktree_after_failed_trash_teardown() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    let root = tempfile::tempdir()?;
    let main = root.path().join("main");
    let worktree = root.path().join("worktree");
    let repo = git2::Repository::init(&main)?;
    let signature = git2::Signature::now("Test", "test@example.com")?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    crate::git::GitWorktree::new(main.clone())?.create_worktree(
        "failed-teardown",
        &worktree,
        true,
        None,
    )?;
    let mut row = Instance::new("failed teardown", worktree.to_str().unwrap());
    row.source_profile = "receipt".into();
    row.view = crate::session::View::Terminal;
    row.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "failed-teardown".into(),
        main_repo_path: main.to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row.clone());
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let name = crate::server::pane::respawn_paired_if_dead(&state, &id, &row, 0).await?;
    let pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
    // Keep the pane's process alive so it counts as a live pane.
    assert!(crate::tmux::tmux_command()
        .args(["respawn-pane", "-k", "-t", pane.name(), "sleep", "600"])
        .output()?
        .status
        .success());
    assert!(!crate::tmux::utils::is_pane_dead(pane.name()));
    // Real Trash with the teardown fault: kill-session fails, the pane survives.
    let tmux = which::which("tmux")?;
    let script = format!(
        "#!/bin/sh\nfor arg in \"$@\"; do\nif [ \"$arg\" = kill-session ]; then echo teardown-fault >&2; exit 1; fi\ndone\nexec {} \"$@\"\n",
        shell_words::quote(tmux.to_str().unwrap()),
    );
    let fault =
        crate::session::test_support::install_login_shell_path_command(&main, "tmux", &script);
    let response = trash_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    drop(fault);
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        body["outcome"]["relocation"]["status"], "teardown_failed",
        "{body}"
    );
    assert!(crate::tmux::session_exists(pane.name()));
    // Trash SIGKILLs the pane process and the fault only blocks kill-session, so the pane is
    // dead but its session remains. Only a user-made secondary window is alive.
    assert!(crate::tmux::utils::is_pane_dead(pane.name()));
    let target = format!("={}:", pane.name());
    assert!(crate::tmux::tmux_command()
        .args([
            "new-window",
            "-d",
            "-t",
            &target,
            "-n",
            "secondary",
            "sleep",
            "600"
        ])
        .output()?
        .status
        .success());
    assert!(crate::tmux::utils::is_pane_dead(pane.name()));
    let trashed = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(trashed.is_trashed());
    assert_eq!(trashed.project_path, worktree.to_str().unwrap(), "{body}");
    drop(state);

    // Fresh daemon-equivalent state rebuilt from disk, as after a restart.
    let state = crate::server::test_support::build_test_app_state(storage.load()?);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let failed = super::delete::reconcile_trashed_worktrees(&state).await;
    assert!(failed.is_empty(), "{failed:?}");

    let stored = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(stored.is_trashed());
    assert_eq!(stored.project_path, worktree.to_str().unwrap());
    assert!(stored.pre_trash_project_path.is_none());
    assert!(worktree.exists(), "checkout must stay under the live pane");

    // Once the last surviving pane exits the same row relocates as before.
    assert!(crate::tmux::tmux_command()
        .args(["kill-window", "-t", &format!("={}:secondary", pane.name())])
        .output()?
        .status
        .success());
    let state = crate::server::test_support::build_test_app_state(storage.load()?);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let failed = super::delete::reconcile_trashed_worktrees(&state).await;
    assert!(failed.is_empty(), "{failed:?}");
    let stored = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    let holding = crate::session::trash::trash_holding_path(&worktree, &id).unwrap();
    assert_eq!(stored.project_path, holding.to_str().unwrap());
    assert!(holding.exists() && !worktree.exists());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn trash_retry_releases_missing_worktree_for_direct_purge() -> anyhow::Result<()> {
    for (relocated, committed, obstruction) in [
        (false, false, "none"),
        (true, false, "none"),
        (true, true, "none"),
        (true, true, "original"),
        (false, false, "holding"),
        (false, false, "dangling"),
        (false, false, "dangling_current_slash"),
        (false, false, "dangling_current_dot"),
        (false, false, "loop"),
        (false, false, "dangling_parent"),
        (false, false, "file_parent"),
        (false, false, "unknown_original"),
    ] {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        let root = tempfile::tempdir()?;
        let main = root.path().join("main");
        let worktree = root.path().join("worktree");
        let repo = git2::Repository::init(&main)?;
        let signature = git2::Signature::now("Test", "test@example.com")?;
        let tree = repo.find_tree(repo.index()?.write_tree()?)?;
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
        crate::git::GitWorktree::new(main.clone())?.create_worktree(
            "missing-trash",
            &worktree,
            true,
            None,
        )?;
        let mut row = Instance::new("missing trash", worktree.to_str().unwrap());
        row.source_profile = "receipt".into();
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "missing-trash".into(),
            main_repo_path: main.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        row.try_acquire_lifecycle_reservation(
            crate::session::LifecycleOperation::Trash,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now()
                - Instance::LIFECYCLE_RESERVATION_TTL
                - crate::time::Duration::seconds(1),
        )?;
        row.trash();
        let mut moved = row.clone();
        if relocated {
            assert!(matches!(
                crate::session::trash::relocate_worktree_to_trash(&mut moved),
                crate::session::trash::RelocateOutcome::Relocated { .. }
            ));
        }
        std::fs::remove_dir_all(&moved.project_path)?;
        if committed {
            row = moved;
        }
        let holding = crate::session::trash::trash_holding_path(&worktree, &row.id).unwrap();
        for path in [std::path::Path::new(&row.project_path), &worktree, &holding] {
            assert!(matches!(path.try_exists(), Ok(false)));
        }
        let parent = holding.parent().unwrap();
        match obstruction {
            "none" => {}
            "original" => std::fs::create_dir_all(&worktree)?,
            "holding" => std::fs::create_dir_all(&holding)?,
            "dangling" => {
                std::fs::create_dir_all(parent)?;
                std::os::unix::fs::symlink(root.path().join("gone"), &holding)?;
                assert!(std::fs::symlink_metadata(&holding)?
                    .file_type()
                    .is_symlink());
                assert!(matches!(holding.try_exists(), Ok(false)));
            }
            "dangling_current_slash" | "dangling_current_dot" => {
                std::os::unix::fs::symlink(root.path().join("gone"), &worktree)?;
                let suffix = if obstruction == "dangling_current_slash" {
                    "/"
                } else {
                    "/."
                };
                row.project_path = format!("{}{suffix}", worktree.display());
            }
            "loop" => {
                std::os::unix::fs::symlink(parent, parent)?;
                assert!(holding.try_exists().is_err());
            }
            "dangling_parent" => {
                std::os::unix::fs::symlink(root.path().join("gone"), parent)?;
                assert!(matches!(holding.try_exists(), Ok(false)));
            }
            "file_parent" => {
                std::fs::write(parent, b"not a directory")?;
                assert!(holding.try_exists().is_err());
            }
            "unknown_original" => row.project_path = holding.to_string_lossy().into_owned(),
            _ => unreachable!(),
        }
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let response = trash_session(State(state.clone()), Path(id.clone()), None)
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let stored = storage
            .load()?
            .into_iter()
            .find(|item| item.id == id)
            .unwrap();
        assert!(stored.is_trashed());
        assert_eq!(stored.trashed_at, row.trashed_at);
        assert_eq!(stored.trash_lifecycle_id, row.trash_lifecycle_id);
        assert_eq!(stored.lifecycle_generation, row.lifecycle_generation + 1);
        assert_eq!(stored.project_path, row.project_path);
        assert_eq!(stored.pre_trash_project_path, row.pre_trash_project_path);
        let blocked = obstruction != "none";
        assert_eq!(
            stored.lifecycle_reservation.is_some(),
            blocked,
            "relocated={relocated}, committed={committed}, obstruction={obstruction}"
        );
        let before = std::fs::read(storage.sessions_path())?;
        if !blocked {
            let response = trash_session(State(state.clone()), Path(id.clone()), None)
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(std::fs::read(storage.sessions_path())?, before);
        }
        let response = delete_session(State(state), Path(id.clone()), None)
            .await
            .into_response();
        if blocked {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::TrashIncomplete.as_str(),
            );
            assert_eq!(std::fs::read(storage.sessions_path())?, before);
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!storage.load()?.iter().any(|item| item.id == id));
        }
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn trash_retry_finishes_expired_transition_after_startup() -> anyhow::Result<()> {
    for (startup, moved_before_crash, recreated, shared_original) in [
        (false, false, false, false),
        (true, false, false, false),
        (true, true, false, false),
        (true, true, true, false),
        (true, true, true, true),
        (true, false, false, true),
    ] {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
        let root = tempfile::tempdir()?;
        let main_repo = root.path().join("main");
        let worktree = root.path().join("worktree");
        let repo = git2::Repository::init(&main_repo)?;
        let signature = git2::Signature::now("Test", "test@example.com")?;
        let tree = repo.find_tree(repo.index()?.write_tree()?)?;
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
        crate::git::GitWorktree::new(main_repo.clone())?.create_worktree(
            "interrupted-trash",
            &worktree,
            true,
            None,
        )?;
        std::fs::write(worktree.join("payload"), b"retained")?;
        let mut row = Instance::new("interrupted trash", worktree.to_str().unwrap());
        row.source_profile = "receipt".into();
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "interrupted-trash".into(),
            main_repo_path: main_repo.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let pane = if crate::tmux::is_tmux_available() {
            let name = crate::server::pane::respawn_paired_if_dead(&state, &id, &row, 0).await?;
            Some(crate::tmux::test_helpers::TmuxTestSession::from_name(name))
        } else {
            None
        };
        row.try_acquire_lifecycle_reservation(
            crate::session::LifecycleOperation::Trash,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now()
                - Instance::LIFECYCLE_RESERVATION_TTL
                - crate::time::Duration::seconds(1),
        )?;
        row.trash();
        let mut generation = row.lifecycle_generation;
        let stamp = row.trashed_at;
        let trash_id = row.trash_lifecycle_id.clone();
        if moved_before_crash {
            let mut uncommitted = row.clone();
            assert!(matches!(
                crate::session::trash::relocate_worktree_to_trash(&mut uncommitted),
                crate::session::trash::RelocateOutcome::Relocated { .. },
            ));
        }
        if recreated {
            std::fs::create_dir(&worktree)?;
            std::fs::write(worktree.join("unrelated"), b"keep me")?;
        }
        let peer = shared_original.then(|| {
            let mut peer = Instance::new("original owner", worktree.to_str().unwrap());
            peer.source_profile = "receipt".into();
            peer
        });
        storage.update(|rows, _| {
            rows[0] = row.clone();
            rows.extend(peer.clone());
            Ok(())
        })?;
        *state.instances.write().await = std::iter::once(row).chain(peer).collect();
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        if startup {
            let before = std::fs::read(storage.sessions_path())?;
            crate::server::startup_recovery::repair_startup_profile_ownership(&state.file_watch)?;
            assert_eq!(std::fs::read(storage.sessions_path())?, before);
            let failed = super::delete::reconcile_trashed_worktrees(&state).await;
            assert!(failed.contains(&id));
            assert_eq!(std::fs::read(storage.sessions_path())?, before);
            assert!(crate::session::trash::reconcile_trashed_profile("receipt")?.is_empty());
            assert_eq!(std::fs::read(storage.sessions_path())?, before);
        }
        for (restore, force_delete) in [(true, false), (false, false), (false, true)] {
            let before = std::fs::read(storage.sessions_path())?;
            let response = if restore {
                restore_session(State(state.clone()), Path(id.clone()))
                    .await
                    .into_response()
            } else {
                delete_session(
                    State(state.clone()),
                    Path(id.clone()),
                    Some(Json(DeleteSessionBody {
                        delete_worktree: true,
                        force_delete,
                        ..Default::default()
                    })),
                )
                .await
                .into_response()
            };
            assert_eq!(response.status(), StatusCode::CONFLICT, "restore={restore}");
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::TrashIncomplete.as_str()
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let body: serde_json::Value = serde_json::from_slice(&body)?;
            assert_eq!(body["operation"], "trash");
            assert!(body["message"].as_str().unwrap().contains("retry Trash"));
            let payload = if moved_before_crash {
                crate::session::trash::trash_holding_path(&worktree, &id).unwrap()
            } else {
                worktree.clone()
            };
            assert_eq!(std::fs::read(payload.join("payload"))?, b"retained");
            if let Some(pane) = &pane {
                assert!(crate::tmux::session_exists(pane.name()));
            }
            assert_eq!(std::fs::read(storage.sessions_path())?, before);
        }
        if !startup {
            let holding = crate::session::trash::trash_holding_path(&worktree, &id).unwrap();
            std::fs::create_dir_all(&holding)?;
            std::fs::write(holding.join("unrelated"), b"keep holding")?;
            let response = trash_session(State(state.clone()), Path(id.clone()), None)
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let body: serde_json::Value = serde_json::from_slice(&body)?;
            assert_eq!(body["outcome"]["relocation"]["status"], "failed");
            assert_eq!(std::fs::read(holding.join("unrelated"))?, b"keep holding");
            assert_eq!(std::fs::read(worktree.join("payload"))?, b"retained");
            let response = restore_session(State(state.clone()), Path(id.clone()))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            let response = delete_session(State(state.clone()), Path(id.clone()), None)
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!storage.load()?.iter().any(|row| row.id == id));
            assert_eq!(std::fs::read(holding.join("unrelated"))?, b"keep holding");
            assert_eq!(std::fs::read(worktree.join("payload"))?, b"retained");
            continue;
        }
        if moved_before_crash && !recreated && !shared_original {
            let holding = crate::session::trash::trash_holding_path(&worktree, &id).unwrap();
            let holding_repo = git2::Repository::open(&holding)?;
            holding_repo
                .find_branch("interrupted-trash", git2::BranchType::Local)?
                .rename("unconfirmed-trash-location", false)?;
            for _ in 0..2 {
                let response = trash_session(State(state.clone()), Path(id.clone()), None)
                    .await
                    .into_response();
                assert_eq!(response.status(), StatusCode::OK);
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
                let body: serde_json::Value = serde_json::from_slice(&body)?;
                assert_eq!(body["outcome"]["relocation"]["status"], "failed");
                let pending = storage
                    .load()?
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert!(pending.has_pending_trash());
                assert!(!pending.has_fresh_lifecycle_reservation(crate::time::Timestamp::now()));
                assert_eq!(pending.lifecycle_generation, generation + 1);
                generation = pending.lifecycle_generation;
                let response = restore_session(State(state.clone()), Path(id.clone()))
                    .await
                    .into_response();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let response = delete_session(State(state.clone()), Path(id.clone()), None)
                    .await
                    .into_response();
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert_eq!(std::fs::read(holding.join("payload"))?, b"retained");
            }
            holding_repo
                .find_branch("unconfirmed-trash-location", git2::BranchType::Local)?
                .rename("interrupted-trash", false)?;
        }
        let response = trash_session(
            State(state.clone()),
            Path(id.clone()),
            Some(Json(TrashSessionBody {
                kill_pane: true,
                expected_generation: Some(generation),
                expected_profile: None,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(
            body["outcome"]["relocation"]["status"],
            if shared_original && !moved_before_crash {
                "skipped"
            } else {
                "relocated"
            },
            "{body}"
        );
        let stored = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(stored.lifecycle_generation, generation + 1);
        assert!(stored.lifecycle_reservation.is_none());
        assert_eq!(stored.trashed_at, stamp);
        assert_eq!(stored.trash_lifecycle_id, trash_id);
        assert_eq!(
            std::fs::read(std::path::Path::new(&stored.project_path).join("payload"))?,
            b"retained"
        );
        assert_eq!(
            worktree.exists(),
            recreated || (shared_original && !moved_before_crash)
        );
        if let Some(pane) = pane {
            assert!(!crate::tmux::session_exists(pane.name()));
        }
        let before = std::fs::read(storage.sessions_path())?;
        let response = trash_session(State(state.clone()), Path(id.clone()), None)
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        if recreated {
            let response = restore_session(State(state.clone()), Path(id.clone()))
                .await
                .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(std::fs::read(worktree.join("unrelated"))?, b"keep me");
            assert_eq!(
                std::fs::read(std::path::Path::new(&stored.project_path).join("payload"))?,
                b"retained"
            );
            if shared_original {
                let rows = storage.load()?;
                assert_eq!(
                    rows.iter().find(|row| row.id != id).unwrap().project_path,
                    worktree.to_string_lossy()
                );
                continue;
            }
            std::fs::remove_file(worktree.join("unrelated"))?;
            std::fs::remove_dir(&worktree)?;
        }
        let response = restore_session(State(state), Path(id))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(std::fs::read(worktree.join("payload"))?, b"retained");
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn lifecycle_requests_reject_a_peer_reservation_without_acknowledging_it(
) -> anyhow::Result<()> {
    use crate::session::LifecycleOperation;
    for (action, operation, status) in [
        ("stop", LifecycleOperation::Stop, Status::Idle),
        ("start", LifecycleOperation::Launch, Status::Stopped),
        ("archive", LifecycleOperation::Stop, Status::Waiting),
        ("trash", LifecycleOperation::Purge, Status::Deleting),
        ("restore", LifecycleOperation::Purge, Status::Deleting),
    ] {
        let _guard = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("reserved lifecycle", "/tmp/reserved-lifecycle");
        row.source_profile = "receipt".into();
        row.status = status;
        if action == "restore" {
            row.trash();
        }
        row.try_acquire_lifecycle_reservation(
            operation,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )?;
        let id = row.id.clone();
        let generation = row.lifecycle_generation;
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);

        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let response = match action {
            "start" => start_session(
                State(state.clone()),
                Path(id.clone()),
                HeaderMap::new(),
                None,
                Ok(None),
            )
            .await
            .into_response(),
            "stop" => stop_session(
                State(state.clone()),
                Path(id.clone()),
                axum::body::Bytes::new(),
            )
            .await
            .into_response(),
            "archive" => update_session_archive(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(UpdateArchiveBody {
                    archived: true,
                    kill_pane: false,
                })),
            )
            .await
            .into_response(),
            "trash" => trash_session(
                State(state.clone()),
                Path(id.clone()),
                Some(Json(TrashSessionBody {
                    kill_pane: false,
                    ..Default::default()
                })),
            )
            .await
            .into_response(),
            "restore" => restore_session(State(state.clone()), Path(id.clone()))
                .await
                .into_response(),
            _ => unreachable!(),
        };
        assert_eq!(response.status(), StatusCode::CONFLICT, "{action}");
        assert_eq!(
            response
                .headers()
                .get(crate::daemon::ERROR_CODE_HEADER)
                .unwrap(),
            crate::daemon::ApiErrorCode::LifecycleLocked.as_str()
        );
        assert!(!response
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        assert_eq!(
            *state.canonical_health.read().await,
            crate::daemon::RuntimeHealth::Healthy
        );
        let row = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(row.status, status);
        assert!(row.lifecycle_reservation_is_owned(operation, generation));
        assert_eq!(
            state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .status,
            status
        );
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn restart_refusal_preserves_authoritative_launch_fields() -> anyhow::Result<()> {
    for refusal in [
        "read_only",
        "cityhall",
        "degraded",
        "reserved",
        "profile_collision",
        "missing_profile",
        "empty_profile",
        "non_exclusive_pane",
        "late_split",
        "late_split_with_edit",
        "atomic_split_with_edit",
        "late_exit_with_edit",
        "deferred_split_with_edit",
        #[cfg(unix)]
        "sandbox_late_split",
        #[cfg(unix)]
        "sandbox_atomic_split",
    ] {
        let sandbox_split = matches!(refusal, "sandbox_late_split" | "sandbox_atomic_split");
        let atomic_split = matches!(refusal, "atomic_split_with_edit" | "sandbox_atomic_split");
        let late_exit = refusal == "late_exit_with_edit";
        let deferred_split = refusal == "deferred_split_with_edit";
        let concurrent_edit = late_exit
            || deferred_split
            || matches!(refusal, "late_split_with_edit" | "atomic_split_with_edit");
        let late_split = late_exit
            || deferred_split
            || sandbox_split
            || atomic_split
            || matches!(refusal, "late_split" | "late_split_with_edit");
        let _home = crate::session::test_support::isolate_app_dir();
        if late_split {
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })?;
        }
        let project = tempfile::tempdir()?;
        let split_case = refusal == "non_exclusive_pane" || late_split;
        let mut row = Instance::new(
            "restart refusal",
            if split_case {
                project.path().to_str().unwrap()
            } else {
                "/tmp/restart-refusal"
            },
        );
        row.source_profile = "receipt".into();
        row.tool = "claude".into();
        row.command = "original-wrapper".into();
        row.extra_args = "--original".into();
        row.agent_session_id = Some("original-session".into());
        row.snooze(30);
        row.status = Status::Running;
        #[cfg(unix)]
        let runtime = sandbox_split.then(|| {
            crate::session::test_support::sandbox_needing_login(project.path(), &mut row);
            crate::session::test_support::existing_container_runtime(project.path(), "claude", true)
        });
        if refusal == "reserved" {
            row.try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )?;
        }
        let before = row.clone();
        let id = row.id.clone();
        let split_pane = |name: &str| -> anyhow::Result<()> {
            let output = crate::tmux::tmux_command()
                .args(["split-window", "-d", "-t", name, "exec sleep 60"])
                .output()?;
            anyhow::ensure!(output.status.success(), "split failed: {:?}", output);
            Ok(())
        };
        let _pane_guard = if split_case {
            if !crate::tmux::is_tmux_available() {
                crate::test_require::skip_or_fail("tmux not available");
                continue;
            }
            let tmux = row.tmux_session()?;
            tmux.create(
                project.path().to_str().unwrap(),
                Some("exec sleep 60"),
                "receipt",
            )?;
            if refusal == "non_exclusive_pane" {
                split_pane(tmux.name())?;
            }
            if late_exit {
                let pane = crate::tmux::test_helpers::only_pane_id(tmux.name());
                let output = crate::tmux::tmux_command()
                    .args(["set-option", "-p", "-t", &pane, "remain-on-exit", "on"])
                    .output()?;
                anyhow::ensure!(output.status.success(), "{output:?}");
                crate::tmux::test_helpers::wait_for_pane_command(&pane, "sleep");
            }
            Some(crate::tmux::test_helpers::TmuxTestSession::from_name(
                tmux.name(),
            ))
        } else {
            None
        };
        let target = if split_case {
            let tmux = row.tmux_session()?;
            let pane = crate::tmux::test_helpers::pane_field(tmux.name(), "#{pane_id}:#{pane_pid}");
            assert!(!pane.is_empty());
            Some(pane)
        } else {
            None
        };
        let state = crate::server::test_support::build_test_app_state_configured(
            vec![row.clone()],
            |state| {
                state.read_only = refusal == "read_only";
                state.cityhall_mode = refusal == "cityhall";
            },
        );
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        if refusal == "profile_collision" {
            Storage::new("target", state.file_watch.clone())?.update(|rows, _| {
                rows.push(Instance::new("restart refusal", "/tmp/restart-refusal/"));
                Ok(())
            })?;
        }
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        if refusal == "degraded" {
            *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::Metadata,
                profiles: Vec::new(),
            };
        }
        let request = restart_session(
            State(state.clone()),
            Path(id.clone()),
            Ok(Some(Json(crate::daemon::RestartSessionBody {
                profile: match refusal {
                    "profile_collision" => Some("target".into()),
                    "missing_profile" => Some("missing".into()),
                    "empty_profile" => Some(String::new()),
                    _ => None,
                },
                tool: Some("codex".into()),
                command_override: Some("replacement-wrapper".into()),
                extra_args: Some("--replacement".into()),
                unsnooze: true,
                skip_on_launch: true,
                ..Default::default()
            }))),
        );
        let response = if atomic_split {
            use crate::tmux::test_helpers::pane_field;
            use std::sync::atomic::{AtomicBool, Ordering};

            let tmux = before.tmux_session()?;
            let entered = Arc::new(AtomicBool::new(false));
            let observed = entered.clone();
            let profile = before.source_profile.clone();
            let _guard = crate::tmux::utils::owned_probe_test_support::SharedBeforeRemoval::install(
                pane_field(tmux.name(), "#{socket_path}"),
                pane_field(tmux.name(), "#{pane_id}"),
                move |target| {
                    let storage = Storage::new_unwatched(&profile).unwrap();
                    let admitted = storage.load().unwrap().remove(0);
                    assert_eq!(admitted.tool, "codex");
                    assert!(admitted.lifecycle_reservation.is_some());
                    assert_eq!(admitted.is_sandboxed(), sandbox_split);
                    if concurrent_edit {
                        storage
                            .update(|rows, _| {
                                rows[0].extra_args = "--concurrent".into();
                                Ok(())
                            })
                            .unwrap();
                    }
                    split_pane(&target.identity.pane_id).unwrap();
                    observed.store(true, Ordering::Release);
                },
            );
            let response = Box::pin(request).await;
            assert!(
                entered.load(Ordering::Acquire),
                "the atomic teardown command must be reached"
            );
            response.into_response()
        } else if late_split {
            let (entered, release) = lifecycle::launch_hook_gate::arm(
                &id,
                if sandbox_split {
                    lifecycle::launch_hook_gate::Stage::BeforeSandboxRetirement
                } else {
                    lifecycle::launch_hook_gate::Stage::BeforeHooks
                },
            );
            let (response, split) = tokio::join!(Box::pin(request), async {
                tokio::time::timeout(std::time::Duration::from_secs(10), entered).await??;
                let admitted = storage.load()?.remove(0);
                assert!(admitted.lifecycle_reservation.is_some());
                assert_eq!(admitted.tool, "codex");
                assert_eq!(admitted.is_sandboxed(), sandbox_split);
                if concurrent_edit {
                    storage.update(|rows, _| {
                        rows[0].extra_args = "--concurrent".into();
                        Ok(())
                    })?;
                }
                let tmux = before.tmux_session()?;
                if late_exit {
                    let pane = crate::tmux::test_helpers::only_pane_id(tmux.name());
                    let output = crate::tmux::tmux_command()
                        .args(["send-keys", "-t", &pane, "C-c"])
                        .output()?;
                    anyhow::ensure!(output.status.success(), "{output:?}");
                    crate::tmux::test_helpers::wait_for_pane_dead(&pane);
                } else {
                    split_pane(tmux.name())?;
                }
                let failed_write = deferred_split.then(|| storage.fail_writes_for_test());
                release.send(()).expect("restart waits for the pane change");
                anyhow::Ok(failed_write)
            });
            if let Some(failed_write) = split? {
                let response = response.into_response();
                assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
                let still_admitted = storage.load()?.remove(0);
                assert_eq!(still_admitted.tool, "codex");
                assert!(still_admitted.lifecycle_reservation.is_some());
                drop(failed_write);
                tokio::time::timeout(
                    std::time::Duration::from_secs(8),
                    state.runtime.work.drain(),
                )
                .await?;
                response
            } else {
                response.into_response()
            }
        } else {
            Box::pin(request).await.into_response()
        };
        assert!(!response.status().is_success(), "{refusal}");
        if !late_split {
            assert!(!response
                .headers()
                .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        }
        if matches!(refusal, "missing_profile" | "empty_profile") {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(matches!(
                *state.canonical_health.read().await,
                crate::daemon::RuntimeHealth::Healthy
            ));
        }
        let mut refusal_body = None;
        if let Some(pane) = target {
            if !deferred_split {
                assert_eq!(response.status(), StatusCode::CONFLICT);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
                refusal_body = Some(String::from_utf8(bytes.to_vec())?);
            }
            let tmux = before.tmux_session()?;
            if late_exit {
                assert_eq!(
                    crate::tmux::test_helpers::only_pane_id(tmux.name()),
                    pane.split_once(':').unwrap().0
                );
                assert_eq!(
                    crate::tmux::test_helpers::pane_field(tmux.name(), "#{pane_dead}"),
                    "1"
                );
            } else {
                assert_eq!(
                    crate::tmux::test_helpers::pane_field(tmux.name(), "#{pane_id}:#{pane_pid}"),
                    pane
                );
                assert_eq!(
                    crate::tmux::test_helpers::pane_field(tmux.name(), "#{window_panes}"),
                    "2"
                );
            }
        }
        #[cfg(unix)]
        if let Some((_runtime, calls)) = runtime.as_ref() {
            assert!(!std::fs::read_to_string(calls)
                .unwrap_or_default()
                .lines()
                .any(|line| line.starts_with("rm ")));
        }
        let stored = storage.load()?;
        let live = state.instances.read().await;
        for row in [
            stored.iter().find(|row| row.id == id).unwrap(),
            live.iter().find(|row| row.id == id).unwrap(),
        ] {
            assert_eq!(row.tool, before.tool, "{refusal}");
            assert_eq!(row.command, before.command, "{refusal}");
            assert_eq!(
                row.extra_args,
                if concurrent_edit {
                    "--concurrent"
                } else {
                    &before.extra_args
                },
                "{refusal}"
            );
            assert_eq!(row.snoozed_until, before.snoozed_until, "{refusal}");
            assert_eq!(
                row.conversation_state(),
                before.conversation_state(),
                "{refusal}"
            );
            assert_eq!(
                row.lifecycle_generation,
                before.lifecycle_generation + u64::from(late_split),
                "{refusal}"
            );
            if late_split {
                assert!(row.lifecycle_reservation.is_none(), "{refusal}");
            }
            assert_eq!(row.status, Status::Running, "{refusal}");
        }
        if let Some(body) = refusal_body {
            let cause = if late_exit {
                "ownership_unproven"
            } else {
                "non_exclusive_pane"
            };
            assert!(body.contains(cause), "{refusal}: {body}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn terminal_stop_fences_the_target_and_keeps_the_existing_noop() -> anyhow::Result<()> {
    use crate::daemon::{ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER};
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir()?;
    let mut row = Instance::new("stopped Terminal", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.view = crate::session::View::Terminal;
    row.status = Status::Stopped;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state_with_policy(
        vec![row.clone()],
        vec!["localhost".into()],
        Vec::new(),
        None,
    );
    let storage = Storage::new("default", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let epoch = state
        .runtime
        .publish(&state)
        .await?
        .value
        .cursor
        .epoch
        .clone();
    let app = crate::server::test_support::build_router_for_test(state);
    let request = |route: &str, epoch: Option<&str>, profile: &str| {
        let mut builder = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{id}/{route}"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ));
        if let Some(epoch) = epoch {
            builder = builder.header(RUNTIME_EPOCH_HEADER, epoch);
        }
        builder
            .body(if route == "stop" {
                axum::body::Body::empty()
            } else {
                axum::body::Body::from(serde_json::json!({"expected_profile": profile}).to_string())
            })
            .unwrap()
    };
    for (request_epoch, profile, code) in [
        (None, "default", "runtime_epoch_mismatch"),
        (
            Some("previous-daemon-lifetime"),
            "default",
            "runtime_epoch_mismatch",
        ),
        (Some(epoch.as_str()), "different-profile", "stale_target"),
    ] {
        let before = std::fs::read(storage.sessions_path())?;
        let response = app
            .clone()
            .oneshot(request("stop-terminal", request_epoch, profile))
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[ERROR_CODE_HEADER], code);
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
    }

    storage.update(|rows, _| {
        rows[0].view = crate::session::View::Structured;
        Ok(())
    })?;
    let before = std::fs::read(storage.sessions_path())?;
    let refusal = app
        .clone()
        .oneshot(request("stop-terminal", Some(&epoch), "default"))
        .await?;
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert_eq!(refusal.headers()[ERROR_CODE_HEADER], "stale_target");
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    storage.update(|rows, _| {
        rows[0].view = crate::session::View::Terminal;
        Ok(())
    })?;

    for (route, outcome) in [("stop", None), ("stop-terminal", Some("already_stopped"))] {
        let response = app
            .clone()
            .oneshot(request(route, Some(&epoch), "default"))
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[RUNTIME_EPOCH_HEADER], epoch);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["id"], id);
        assert_eq!(
            body.get("outcome").and_then(serde_json::Value::as_str),
            outcome
        );
        let saved = storage.load()?;
        assert_eq!(saved[0].status, Status::Stopped);
        assert!(saved[0].lifecycle_reservation.is_none());
    }
    Ok(())
}

async fn terminal_start_fixture(
    row: Instance,
) -> anyhow::Result<(std::sync::Arc<crate::server::state::AppState>, Storage)> {
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let state = crate::server::test_support::build_test_app_state_with_policy(
        vec![row.clone()],
        vec!["localhost".into()],
        Vec::new(),
        None,
    );
    let storage = Storage::new(&row.source_profile, state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    Ok((state, storage))
}

async fn start_response_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
#[serial_test::serial]
async fn guarded_start_only_shares_launch_failure_details_with_the_local_owner(
) -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let home = crate::session::test_support::isolate_app_dir();
    let missing = home.path().join("private-missing-workdir");
    let mut row = Instance::new("known start failure", missing.to_str().unwrap());
    row.source_profile = "receipt".into();
    row.command = "sleep 60".into();
    row.status = Status::Stopped;
    let id = row.id.clone();
    let (state, storage) = terminal_start_fixture(row).await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        crate::daemon::RUNTIME_EPOCH_HEADER,
        state
            .runtime
            .snapshot(&state)
            .await?
            .value
            .cursor
            .epoch
            .parse()?,
    );
    use crate::server::principal::Principal;
    for (principal, local) in [
        (Principal::LocalPeer { uid: 1000 }, true),
        (Principal::TokenHolder, false),
    ] {
        let response = assert_response_status(
            start_session(
                State(state.clone()),
                Path(id.clone()),
                headers.clone(),
                Some(axum::Extension(principal)),
                Ok(Some(Json(crate::daemon::StartSessionRequest {
                    expected_terminal_profile: Some("receipt".into()),
                    ..Default::default()
                }))),
            )
            .await
            .into_response(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "launch without its working directory",
        )
        .await;
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "start_failed"
        );
        let body = start_response_json(response).await;
        let message = body["message"].as_str().unwrap();
        assert_eq!(
            message.contains("private-missing-workdir"),
            local,
            "{message}"
        );
        assert!(crate::tmux::unique_agent_session_name(&id)?.is_none());
        assert!(storage.load()?[0].lifecycle_reservation.is_none());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn guarded_start_refuses_another_profile_view_or_epoch_without_effect() -> anyhow::Result<()>
{
    use crate::daemon::{ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER};
    use tower::ServiceExt;

    let home = crate::session::test_support::isolate_app_dir();
    for (view, expected, request_epoch, code) in [
        (
            crate::session::View::Terminal,
            "previous-profile",
            Some("current"),
            "stale_target",
        ),
        (
            crate::session::View::Structured,
            "receipt",
            Some("current"),
            "stale_target",
        ),
        (
            crate::session::View::Terminal,
            "receipt",
            Some("old-epoch"),
            "runtime_epoch_mismatch",
        ),
        (
            crate::session::View::Terminal,
            "receipt",
            None,
            "runtime_epoch_mismatch",
        ),
    ] {
        let mut row = Instance::new("selected before change", home.path().to_str().unwrap());
        row.source_profile = "receipt".into();
        row.status = Status::Stopped;
        row.view = view;
        let id = row.id.clone();
        let (state, storage) = terminal_start_fixture(row).await?;
        let epoch = state
            .runtime
            .publish(&state)
            .await?
            .value
            .cursor
            .epoch
            .clone();
        let app = crate::server::test_support::build_router_for_test(state);
        let before = std::fs::read(storage.sessions_path())?;
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{id}/start"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ));
        if let Some(value) = request_epoch {
            request = request.header(
                RUNTIME_EPOCH_HEADER,
                if value == "current" { &epoch } else { value },
            );
        }
        let response = app
            .oneshot(request.body(axum::body::Body::from(
                serde_json::json!({"expected_terminal_profile": expected}).to_string(),
            ))?)
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[ERROR_CODE_HEADER], code);
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_start_repairs_stale_running_status_and_reuses_the_pane() -> anyhow::Result<()> {
    use crate::tmux::test_helpers::{pane_field, settle_server, TmuxTestSession};

    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("repair stale start", home.path().to_str().unwrap());
    row.source_profile = "receipt".into();
    row.command = "sleep 60".into();
    row.status = Status::Running;
    let id = row.id.clone();
    let generation = row.lifecycle_generation;
    let name = crate::tmux::Session::generate_name(&id, &row.title);
    let pane = TmuxTestSession::from_name(name);
    let (state, storage) = terminal_start_fixture(row).await?;
    settle_server();
    assert!(crate::tmux::unique_agent_session_name(&id)?.is_none());

    let mut headers = HeaderMap::new();
    headers.insert(
        crate::daemon::RUNTIME_EPOCH_HEADER,
        state
            .runtime
            .snapshot(&state)
            .await?
            .value
            .cursor
            .epoch
            .parse()?,
    );
    let response = assert_response_status(
        start_session(
            State(state.clone()),
            Path(id.clone()),
            headers,
            None,
            Ok(Some(Json(crate::daemon::StartSessionRequest {
                expected_terminal_profile: Some("receipt".into()),
                ..Default::default()
            }))),
        )
        .await
        .into_response(),
        StatusCode::OK,
        "start with a stale Running row",
    )
    .await;
    assert_eq!(
        start_response_json(response).await["outcome"]["status"],
        "started"
    );
    assert_eq!(
        crate::tmux::unique_agent_session_name(&id)?.as_deref(),
        Some(pane.name()),
        "start must create a physical pane"
    );
    let identity = pane_field(pane.name(), "#{pane_id}:#{pane_pid}");
    let started = storage.load()?.remove(0);
    assert_eq!(started.lifecycle_generation, generation + 1);
    assert!(started.lifecycle_reservation.is_none());

    let no_write = storage.fail_writes_for_test();
    assert_response_status(
        start_session(State(state), Path(id), HeaderMap::new(), None, Ok(None))
            .await
            .into_response(),
        StatusCode::OK,
        "ready start must not write the store",
    )
    .await;
    drop(no_write);
    assert_eq!(pane_field(pane.name(), "#{pane_id}:#{pane_pid}"), identity);
    assert_eq!(storage.load()?[0].lifecycle_generation, generation + 1);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_start_refuses_an_unproven_agent_pane_without_effect() -> anyhow::Result<()> {
    use crate::tmux::test_helpers::{
        only_pane_id, pane_field, settle_server, wait_for_pane_command, wait_for_pane_shell,
        TmuxTestSession,
    };

    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("start leftover shell", home.path().to_str().unwrap());
    row.source_profile = "receipt".into();
    row.tool = "claude".into();
    row.command = "claude".into();
    row.status = Status::Running;
    let id = row.id.clone();
    let generation = row.lifecycle_generation;
    let name = crate::tmux::Session::generate_name(&id, &row.title);
    let pane = TmuxTestSession::from_name(name);
    settle_server();
    let mut args = [
        "new-session",
        "-d",
        "-s",
        pane.name(),
        "sh",
        "-c",
        "exec sh",
    ]
    .map(String::from)
    .to_vec();
    crate::tmux::utils::append_pane_base_index_args(&mut args, pane.name());
    assert!(crate::tmux::tmux_command().args(args).status()?.success());
    let pane_id = only_pane_id(pane.name());
    wait_for_pane_shell(&pane_id);
    let identity = pane_field(pane.name(), "#{pane_id}:#{pane_pid}");
    let (state, storage) = terminal_start_fixture(row).await?;

    let no_write = storage.fail_writes_for_test();
    let response = assert_response_status(
        start_session(
            State(state.clone()),
            Path(id.clone()),
            HeaderMap::new(),
            None,
            Ok(None),
        )
        .await
        .into_response(),
        StatusCode::CONFLICT,
        "start with a live shell but no ready agent",
    )
    .await;
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        "launch_indeterminate"
    );
    assert_eq!(pane_field(pane.name(), "#{pane_id}:#{pane_pid}"), identity);

    assert!(crate::tmux::tmux_command()
        .args([
            "set-window-option",
            "-t",
            &pane_id,
            "pane-base-index",
            "1",
            ";",
            "respawn-pane",
            "-k",
            "-t",
            &pane_id,
            "sleep",
            "60",
        ])
        .status()?
        .success());
    wait_for_pane_command(&pane_id, "sleep");
    assert_eq!(pane_field(&pane_id, "#{pane_index}"), "1");
    let identity = pane_field(&pane_id, "#{pane_id}:#{pane_pid}");
    let response = assert_response_status(
        start_session(State(state), Path(id), HeaderMap::new(), None, Ok(None))
            .await
            .into_response(),
        StatusCode::CONFLICT,
        "start with a live process outside the designated agent pane",
    )
    .await;
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        "launch_indeterminate"
    );
    assert_eq!(pane_field(&pane_id, "#{pane_id}:#{pane_pid}"), identity);
    drop(no_write);
    let saved = storage.load()?.remove(0);
    assert_eq!(saved.lifecycle_generation, generation);
    assert!(saved.lifecycle_reservation.is_none());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_start_shares_the_launch_reservation_with_start_and_restart() -> anyhow::Result<()>
{
    use crate::tmux::test_helpers::{pane_field, settle_server, TmuxTestSession};
    use lifecycle::launch_hook_gate::{arm, Stage};

    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let home = crate::session::test_support::isolate_app_dir();
    for (first_restart, second_restart) in [(false, false), (false, true), (true, false)] {
        let mut row = Instance::new("concurrent terminal start", home.path().to_str().unwrap());
        row.source_profile = format!("receipt-{first_restart}-{second_restart}");
        row.command = "sleep 60".into();
        row.status = Status::Running;
        if !first_restart && second_restart {
            row.lifecycle_generation = 1;
            row.unproven_native_birth_generation = Some(1);
        }
        let id = row.id.clone();
        let generation = row.lifecycle_generation;
        let name = crate::tmux::Session::generate_name(&id, &row.title);
        let pane = TmuxTestSession::from_name(name);
        let (state, storage) = terminal_start_fixture(row).await?;
        settle_server();
        let call = |restart: bool| {
            let state = state.clone();
            let id = id.clone();
            async move {
                if restart {
                    restart_session(State(state), Path(id), Ok(None)).await
                } else {
                    start_session(State(state), Path(id), HeaderMap::new(), None, Ok(None))
                        .await
                        .into_response()
                }
            }
        };
        let (entered, release) = arm(&id, Stage::BeforeHooks);
        let (first, competitor) = tokio::join!(Box::pin(call(first_restart)), async {
            tokio::time::timeout(std::time::Duration::from_secs(10), entered).await??;
            let reserved = storage.load()?.remove(0);
            assert!(reserved.lifecycle_reservation_is_owned(
                crate::session::LifecycleOperation::Launch,
                generation + 1
            ));
            assert!(crate::tmux::unique_agent_session_name(&id)?.is_none());
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                Box::pin(call(second_restart)),
            )
            .await?;
            assert_eq!(storage.load()?[0].lifecycle_generation, generation + 1);
            assert!(crate::tmux::unique_agent_session_name(&id)?.is_none());
            release.send(()).expect("first launch is held at its hook");
            anyhow::Ok(response)
        });
        assert_response_status(first, StatusCode::OK, "reservation owner starts").await;
        assert_response_status(competitor?, StatusCode::CONFLICT, "competing launch").await;
        assert!(!pane_field(pane.name(), "#{pane_pid}").is_empty());
        let saved = storage.load()?.remove(0);
        assert_eq!(saved.lifecycle_generation, generation + 1);
        assert!(saved.lifecycle_reservation.is_none());
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn running_restart_respawns_while_start_remains_idempotent() -> anyhow::Result<()> {
    use crate::tmux::test_helpers::{pane_field, TmuxTestSession};
    use std::time::Duration;
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let project = tempfile::tempdir()?;
    let mut row = Instance::new("running restart", project.path().to_str().unwrap());
    row.source_profile = "receipt".into();
    row.command = "sleep 60".into();
    row.status = Status::Running;
    let id = row.id.clone();
    let generation = row.lifecycle_generation;
    let name = crate::tmux::Session::generate_name(&id, &row.title);
    let _pane = TmuxTestSession::from_name(name.clone());
    row.tmux_session()?.create(
        project.path().to_str().unwrap(),
        Some("sleep 60"),
        "receipt",
    )?;
    let original_pid = pane_field(&name, "#{pane_pid}");
    assert!(!original_pid.is_empty(), "created pane owns a live process");
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let started = start_session(
        State(state.clone()),
        Path(id.clone()),
        HeaderMap::new(),
        None,
        Ok(None),
    )
    .await
    .into_response();
    assert_eq!(started.status(), StatusCode::OK);
    assert!(start_response_json(started).await.get("outcome").is_none());
    assert_eq!(pane_field(&name, "#{pane_pid}"), original_pid);
    assert_eq!(
        storage
            .load()?
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .lifecycle_generation,
        generation
    );

    let restarted = restart_session(
        State(state.clone()),
        Path(id.clone()),
        Ok(Some(Json(crate::daemon::RestartSessionBody::default()))),
    )
    .await
    .into_response();
    assert_eq!(restarted.status(), StatusCode::OK);
    let revision = restarted.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
        .to_str()?
        .parse::<u64>()?;
    let bytes = axum::body::to_bytes(restarted.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    let outcome: crate::daemon::RestartOutcome = serde_json::from_value(body["outcome"].clone())?;
    assert!(outcome.lifecycle_generation > generation);
    assert_eq!(outcome.target.as_ref().unwrap().tmux_session, name);
    let respawn_deadline = std::time::Instant::now() + Duration::from_secs(10);
    let respawned_pid = loop {
        let pid = pane_field(&name, "#{pane_pid}");
        if !pid.is_empty() && pid != original_pid {
            break pid;
        }
        assert!(
            std::time::Instant::now() < respawn_deadline,
            "pane never respawned after restart"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(!respawned_pid.is_empty());
    let snapshot = state.runtime.snapshot(&state).await?;
    assert_eq!(snapshot.value.cursor.revision, revision);
    let mut headers = HeaderMap::new();
    headers.insert(
        crate::daemon::RUNTIME_EPOCH_HEADER,
        snapshot.value.cursor.epoch.parse()?,
    );
    let guarded = start_session(
        State(state.clone()),
        Path(id.clone()),
        headers,
        None,
        Ok(Some(Json(crate::daemon::StartSessionRequest {
            expected_terminal_profile: Some("receipt".into()),
            ..Default::default()
        }))),
    )
    .await
    .into_response();
    assert_eq!(guarded.status(), StatusCode::OK);
    assert_eq!(
        start_response_json(guarded).await["outcome"]["status"],
        "already_ready"
    );
    assert_eq!(pane_field(&name, "#{pane_pid}"), respawned_pid);
    let published = state.runtime.snapshot(&state).await?;
    let published = published
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(published.lifecycle_generation, outcome.lifecycle_generation);
    assert_eq!(
        storage
            .load()?
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .lifecycle_generation,
        outcome.lifecycle_generation
    );
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn archived_session_cannot_be_started_or_ensured() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("archived launch", "/tmp/archived-launch");
    row.source_profile = "archive-guard".into();
    row.status = Status::Stopped;
    row.archived_at = Some(crate::time::Timestamp::now());
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("archive-guard", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let start = start_session(
        State(state.clone()),
        Path(id.clone()),
        HeaderMap::new(),
        None,
        Ok(None),
    )
    .await
    .into_response();
    let ensure = ensure_session(State(state.clone()), Path(id.clone()), Ok(None))
        .await
        .into_response();
    assert_eq!(start.status(), StatusCode::CONFLICT);
    assert_eq!(ensure.status(), StatusCode::CONFLICT);
    let saved = storage.load()?;
    let saved = saved.iter().find(|row| row.id == id).unwrap();
    assert!(saved.is_archived());
    assert_eq!(saved.status, Status::Stopped);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn structured_stop_start_receipts_include_the_committed_peer_bundle() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("lifecycle receipt", "/tmp/lifecycle-receipt");
    row.source_profile = "receipt".into();
    row.view = crate::session::View::Structured;
    row.status = Status::Idle;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);

    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let mut revision = state.runtime.publish(&state).await?.value.cursor.revision;
    let mut peer = Instance::new("peer", "/tmp/lifecycle-peer");
    peer.source_profile = "receipt".into();
    let peer_id = peer.id.clone();
    storage.update(|rows, _| {
        rows.push(peer);
        Ok(())
    })?;
    for stopped in [true, true, false, false] {
        let response = if stopped {
            stop_session(
                State(state.clone()),
                Path(id.clone()),
                axum::body::Bytes::new(),
            )
            .await
            .into_response()
        } else {
            start_session(
                State(state.clone()),
                Path(id.clone()),
                HeaderMap::new(),
                None,
                Ok(None),
            )
            .await
            .into_response()
        };
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = response
            .headers()
            .get(crate::daemon::RUNTIME_REVISION_HEADER)
            .expect("lifecycle response must carry its reflection cursor")
            .to_str()?
            .parse::<u64>()?;
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(receipt, snapshot.value.cursor.revision);
        assert!(receipt >= revision);
        revision = receipt;
        assert!(snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == peer_id));
        let row = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(
            row.status,
            if stopped {
                Status::Stopped
            } else {
                Status::Idle
            }
            .wire_str()
        );
        let stored = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(stored.status == Status::Stopped, stopped);
        assert_eq!(stored.idle_dormant_since.is_some(), stopped);
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn archive_receipts_publish_committed_status_and_peer_rows() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("archive receipt", "/tmp/archive-receipt");
    row.source_profile = "receipt".into();
    row.status = Status::Waiting;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let peer = Instance::new("peer", "/tmp/archive-peer");
    let peer_id = peer.id.clone();
    storage.update(|rows, _| {
        rows.push(peer);
        Ok(())
    })?;
    for (archived, kill_pane, expected_status) in [
        (true, false, Status::Idle),
        (false, false, Status::Idle),
        (true, true, Status::Stopped),
        (false, false, Status::Stopped),
    ] {
        let response = update_session_archive(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(UpdateArchiveBody {
                archived,
                kill_pane,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = response
            .headers()
            .get(crate::daemon::RUNTIME_REVISION_HEADER)
            .expect("archive must acknowledge its published commit")
            .to_str()?
            .parse::<u64>()?;
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(receipt, snapshot.value.cursor.revision);
        assert!(snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == peer_id));
        let row = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(row.archived_at.is_some(), archived);
        assert_eq!(row.status, expected_status.wire_str());
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn engagement_unsinks_archived_and_snoozed_row_in_one_canonical_commit() -> anyhow::Result<()>
{
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("engagement", "/tmp/engagement");
    row.source_profile = "receipt".into();
    row.archive();
    row.snooze(30);
    row.last_accessed_at = Some(crate::time::Timestamp::now() - crate::time::Duration::days(1));
    let previous_access = row.last_accessed_at;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let response = touch_session_access(State(state.clone()), Path(id.clone()))
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let snapshot = state.runtime.snapshot(&state).await?;
    assert_eq!(
        response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
            .to_str()?
            .parse::<u64>()?,
        snapshot.value.cursor.revision
    );
    let disk = storage.load()?;
    let stored = disk.iter().find(|row| row.id == id).unwrap();
    assert!(!stored.is_archived());
    assert!(stored.snoozed_until.is_none());
    assert!(stored.last_accessed_at > previous_access);
    let published = snapshot
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(published.archived_at.is_none());
    assert!(published.snoozed_until.is_none());
    Ok(())
}

/// Ignoring a managed row keeps it live and present. The response and the
/// persisted row carry the ignore marker and the manager link, and neither
/// archive nor trash is set by the mutation.
#[tokio::test]
#[serial_test::serial]
async fn ignore_session_keeps_the_row_live_and_reports_its_manager() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("managed ignore", "/tmp/managed-ignore");
    row.source_profile = "receipt".into();
    row.parent_session_id = Some("manager".into());
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let response = update_session_ignored(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(UpdateIgnoredBody { ignored: true })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(json["ignored_at"].is_string(), "{json}");
    assert_eq!(json["parent_session_id"], "manager");
    assert!(
        json["archived_at"].is_null(),
        "ignore is not archive: {json}"
    );
    assert!(json["trashed_at"].is_null(), "ignore is not trash: {json}");

    let stored = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .expect("row persisted");
    assert!(stored.is_ignored());
    assert!(!stored.is_archived());
    assert!(!stored.is_trashed());
    assert_eq!(stored.parent_session_id.as_deref(), Some("manager"));
    Ok(())
}

/// Archive and trash outrank ignore, so the endpoint refuses instead of
/// persisting a contradictory sink state.
#[tokio::test]
#[serial_test::serial]
async fn ignore_refuses_an_archived_or_trashed_session() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut archived = Instance::new("archived ignore", "/tmp/archived-ignore");
    archived.source_profile = "receipt".into();
    archived.parent_session_id = Some("manager".into());
    archived.archive();
    let mut trashed = Instance::new("trashed ignore", "/tmp/trashed-ignore");
    trashed.source_profile = "receipt".into();
    trashed.parent_session_id = Some("manager".into());
    trashed.trash();
    let mut raced = Instance::new("raced ignore", "/tmp/raced-ignore");
    raced.source_profile = "receipt".into();
    raced.parent_session_id = Some("manager".into());
    let archived_id = archived.id.clone();
    let trashed_id = trashed.id.clone();
    let raced_id = raced.id.clone();
    let rows = vec![archived, trashed, raced];
    let state = crate::server::test_support::build_test_app_state(rows.clone());
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|stored, _| {
        stored.extend(rows);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    for (id, expected, message) in [
        (
            archived_id.clone(),
            "session_archived",
            "An archived session cannot be ignored; unarchive it first",
        ),
        (
            trashed_id.clone(),
            "session_trashed",
            "A session in trash cannot be ignored; restore it first",
        ),
    ] {
        let response = update_session_ignored(
            State(state.clone()),
            Path(id),
            Ok(Json(UpdateIgnoredBody { ignored: true })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{expected}");
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        let json: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(json["error"], expected);
        assert_eq!(json["message"], message, "{expected}");
    }

    let stored = storage.load()?;
    for id in [&archived_id, &trashed_id] {
        let row = stored
            .iter()
            .find(|row| row.id == *id)
            .expect("row persisted");
        assert!(!row.is_ignored(), "{id}");
    }

    // The snapshot can go stale between the handler's read and the commit: a
    // local CLI archives the stored row while the dashboard still sees it live.
    storage.update(|stored, _| {
        let row = stored
            .iter_mut()
            .find(|row| row.id == raced_id)
            .expect("raced row persisted");
        row.archive();
        Ok(())
    })?;
    let response = update_session_ignored(
        State(state.clone()),
        Path(raced_id.clone()),
        Ok(Json(UpdateIgnoredBody { ignored: true })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT, "stale snapshot");
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["error"], "session_archived", "{json}");
    let stored = storage.load()?;
    let row = stored
        .iter()
        .find(|row| row.id == raced_id)
        .expect("raced row persisted");
    assert!(
        !row.is_ignored(),
        "stale snapshot must not mark the row ignored"
    );
    Ok(())
}

/// Ignore needs a manager to own the row; without one the endpoint refuses it,
/// while clearing a leftover marker stays allowed.
#[tokio::test]
#[serial_test::serial]
async fn ignore_refuses_a_session_without_a_manager() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("unmanaged ignore", "/tmp/unmanaged-ignore");
    row.source_profile = "receipt".into();
    row.ignore();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let response = update_session_ignored(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(UpdateIgnoredBody { ignored: true })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["error"], "session_not_managed");

    let response = update_session_ignored(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(UpdateIgnoredBody { ignored: false })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let stored = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .expect("row persisted");
    assert!(!stored.is_ignored());
    Ok(())
}

/// Taking ownership back clears the manager link and the ignore marker in one
/// commit, while the row identity, conversation binding, and unrelated triage
/// timestamps survive.
#[tokio::test]
#[serial_test::serial]
async fn reclaim_ownership_clears_manager_and_ignore_in_one_commit() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("managed reclaim", "/tmp/managed-reclaim");
    row.source_profile = "receipt".into();
    row.parent_session_id = Some("manager".into());
    row.agent_session_id = Some("native-conversation".into());
    row.ignore();
    row.pinned_at = Some(crate::time::Timestamp::now());
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let response = reclaim_session_ownership(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(ReclaimOwnershipBody { reclaim: true })),
    )
    .await;
    let response =
        assert_response_status(response.into_response(), StatusCode::OK, "reclaim").await;
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(json["ignored_at"].is_null(), "{json}");
    assert!(json["parent_session_id"].is_null(), "{json}");

    let stored = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .expect("row persisted");
    assert!(!stored.is_ignored());
    assert!(stored.parent_session_id.is_none());
    assert_eq!(stored.id, id);
    assert_eq!(
        stored.agent_session_id.as_deref(),
        Some("native-conversation")
    );
    assert!(stored.is_pinned(), "unrelated triage survives reclaim");
    assert!(!stored.is_archived());
    assert!(!stored.is_trashed());
    Ok(())
}

/// A trashed row is shelved, not mid-lifecycle: `/access` used to answer a
/// generic `lifecycle_busy`, which the dashboard cannot act on, while every
/// other entry point returned the row's own code.
#[tokio::test]
#[serial_test::serial]
async fn access_refuses_a_trashed_row_with_its_own_code() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = make_test_instance();
    row.trash();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("access-refusal", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let response = touch_session_access(State(state.clone()), Path(id.clone()))
        .await
        .into_response();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    let json: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(json["error"], "session_trashed");
    let stored = storage.load()?;
    assert!(
        stored.iter().find(|row| row.id == id).unwrap().is_trashed(),
        "a refused access must leave the row shelved"
    );
    Ok(())
}
#[tokio::test]
#[serial_test::serial]
async fn archive_and_trash_receipts_discard_killed_auxiliary_observations() -> anyhow::Result<()> {
    use crate::session::{AuxiliaryTarget, PanePresence};
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    for archive in [true, false] {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
        let project = tempfile::tempdir()?;
        let mut row = Instance::new("auxiliary receipt", project.path().to_str().unwrap());
        row.source_profile = "receipt".into();
        row.status = Status::Stopped;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let mut panes = Vec::new();
        for index in [0, 1] {
            let name =
                crate::server::pane::respawn_paired_if_dead(&state, &id, &row, index).await?;
            panes.push(crate::tmux::test_helpers::TmuxTestSession::from_name(name));
        }
        let response = if archive {
            update_session_archive(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(UpdateArchiveBody {
                    archived: true,
                    kill_pane: true,
                })),
            )
            .await
            .into_response()
        } else {
            trash_session(
                State(state.clone()),
                Path(id.clone()),
                Some(Json(TrashSessionBody {
                    kill_pane: true,
                    ..Default::default()
                })),
            )
            .await
            .into_response()
        };
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = response
            .headers()
            .get(crate::daemon::RUNTIME_REVISION_HEADER)
            .unwrap()
            .to_str()?
            .parse::<u64>()?;
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(snapshot.value.cursor.revision, receipt);
        let published = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|item| item.id == id)
            .unwrap();
        assert_eq!(
            published
                .auxiliary
                .iter()
                .find(|item| item.target == AuxiliaryTarget::Host { index: 0 })
                .map(|item| item.pane.state),
            Some(PanePresence::Absent),
            "archive={archive}"
        );
        assert!(
            !published
                .auxiliary
                .iter()
                .any(|item| item.target == AuxiliaryTarget::Host { index: 1 }
                    && item.pane.state == PanePresence::Alive),
            "archive={archive}: {:?}",
            published.auxiliary
        );
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn trash_restore_receipts_publish_complete_peer_bundles() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let root = tempfile::tempdir()?;
    let main_repo = root.path().join("main");
    let worktree = root.path().join("worktree");
    let repo = git2::Repository::init(&main_repo)?;
    let signature = git2::Signature::now("Test", "test@example.com")?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    crate::git::GitWorktree::new(main_repo.clone())?.create_worktree(
        "receipt-branch",
        &worktree,
        true,
        None,
    )?;
    std::fs::write(worktree.join("payload"), b"retained")?;
    let mut row = Instance::new("trash receipt", worktree.to_str().unwrap());
    row.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "receipt-branch".into(),
        main_repo_path: main_repo.to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    row.source_profile = "receipt".into();
    row.status = Status::Stopped;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    for trashed in [true, false] {
        let peer = Instance::new("peer", "/tmp/trash-peer");
        let peer_id = peer.id.clone();
        storage.update(|rows, _| {
            rows.push(peer);
            Ok(())
        })?;
        let before_path = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
            .project_path;
        let identity = crate::session::acquire_session_identity_lock()?;
        let worker_state = state.clone();
        let worker_id = id.clone();
        let mut worker = tokio::spawn(async move {
            if trashed {
                trash_session(
                    State(worker_state),
                    Path(worker_id),
                    Some(Json(TrashSessionBody {
                        kill_pane: false,
                        ..Default::default()
                    })),
                )
                .await
                .into_response()
            } else {
                restore_session(State(worker_state), Path(worker_id))
                    .await
                    .into_response()
            }
        });
        let premature = tokio::time::timeout(std::time::Duration::from_secs(2), &mut worker)
            .await
            .ok();
        let visible = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        let path_present = std::path::Path::new(&before_path).is_dir();
        drop(identity);
        let response = match premature {
            Some(response) => response?,
            None => worker.await?,
        };
        assert_eq!(
            visible.project_path, before_path,
            "resource references changed during cleanup exclusion"
        );
        assert!(path_present, "worktree moved during cleanup exclusion");
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = response
            .headers()
            .get(crate::daemon::RUNTIME_REVISION_HEADER)
            .expect("trash and restore must acknowledge their published commit")
            .to_str()?
            .parse::<u64>()?;
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(receipt, snapshot.value.cursor.revision);
        assert!(snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == peer_id));
        let row = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(row.trashed_at.is_some(), trashed);
        assert_eq!(row.status, Status::Stopped.wire_str());
        let stored = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(stored.lifecycle_reservation.is_none());
        let expected = if trashed {
            crate::session::trash::trash_holding_path(&worktree, &id).unwrap()
        } else {
            worktree.clone()
        };
        assert_eq!(std::path::Path::new(&stored.project_path), expected);
        assert_eq!(std::fs::read(expected.join("payload"))?, b"retained");
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn purge_receipt_publishes_removal_and_committed_peer_rows() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("purge receipt", "/tmp/purge-receipt");
    row.source_profile = "receipt".into();
    row.status = Status::Stopped;
    row.trash();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let peer = Instance::new("peer", "/tmp/purge-peer");
    let peer_id = peer.id.clone();
    storage.update(|rows, _| {
        rows.push(peer);
        Ok(())
    })?;
    let response = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let receipt = response
        .headers()
        .get(crate::daemon::RUNTIME_REVISION_HEADER)
        .expect("purge must acknowledge its published removal")
        .to_str()?
        .parse::<u64>()?;
    let snapshot = state.runtime.snapshot(&state).await?;
    assert_eq!(receipt, snapshot.value.cursor.revision);
    assert!(!snapshot
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == id));
    assert!(snapshot
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == peer_id));
    Ok(())
}

/// A pane Session has no worker of its own, but a plugin may have recorded its turns, so a
/// permanent purge must drop those rows too.
#[tokio::test]
#[serial_test::serial]
async fn permanent_purge_removes_a_pane_sessions_provided_turn() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("pane transcript", "/tmp/pane-transcript-purge");
    row.source_profile = "pane-transcript".into();
    row.status = Status::Stopped;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("pane-transcript", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let turn = [
        crate::acp::state::Event::AgentMessageChunk {
            text: "reading the file".into(),
            message_id: Some("turn-1#0".into()),
        },
        crate::acp::state::Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        },
    ];
    assert!(
        matches!(
            state.acp_event_store.append_provider_turn(
                &id,
                "turn-1",
                state.acp_event_store.highest_seq(&id) + 1,
                &turn
            )?,
            crate::acp::event_store::TurnAppend::Appended { .. }
        ),
        "the pane turn must be recorded before the purge"
    );
    assert!(state.acp_event_store.highest_seq(&id) > 0);

    let response = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        state.acp_event_store.highest_seq(&id),
        0,
        "a permanent purge must drop a pane session's provided turns"
    );
    assert!(state.acp_event_store.replay_from(&id, 0).is_empty());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn a_failed_pane_purge_keeps_the_provided_turn_of_the_surviving_session() -> anyhow::Result<()>
{
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("pane transcript kept", "/tmp/pane-transcript-kept");
    row.source_profile = "pane-transcript-kept".into();
    row.status = Status::Stopped;
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("pane-transcript-kept", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let turn = [
        crate::acp::state::Event::AgentMessageChunk {
            text: "reading the file".into(),
            message_id: Some("turn-1#0".into()),
        },
        crate::acp::state::Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        },
    ];
    assert!(
        matches!(
            state.acp_event_store.append_provider_turn(
                &id,
                "turn-1",
                state.acp_event_store.highest_seq(&id) + 1,
                &turn
            )?,
            crate::acp::event_store::TurnAppend::Appended { .. }
        ),
        "the pane turn must be recorded before the purge"
    );
    // The row survives, so its turns must too: the purge never removed the Session.
    let failed_writes = storage.fail_writes_for_test();
    let response = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert!(!response.status().is_success());
    drop(failed_writes);
    assert!(
        !state.acp_event_store.replay_from(&id, 0).is_empty(),
        "a purge that kept the session row must keep its provided turns"
    );
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn only_a_removed_row_authorizes_dropping_a_panes_provided_turns() -> anyhow::Result<()> {
    use crate::session::deletion::DeletionDisposition;
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("pane row decision", "/tmp/pane-row-decision");
    row.source_profile = "default".into();
    row.status = Status::Stopped;
    let id = row.id.clone();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row]);

    assert!(
        super::delete::pane_session_row_removed(
            &state,
            &id,
            "default",
            DeletionDisposition::Removed
        )
        .await,
        "a purge that removed the row drops its turns"
    );
    assert!(
        !super::delete::pane_session_row_removed(
            &state,
            &id,
            "default",
            DeletionDisposition::Failed
        )
        .await,
        "a failed purge whose row survived keeps its provided turns"
    );

    let mut other = Instance::new("pane row remainer", "/tmp/pane-row-remainer");
    other.source_profile = "default".into();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![other]);
    assert!(
        super::delete::pane_session_row_removed(
            &state,
            &id,
            "default",
            DeletionDisposition::Failed
        )
        .await,
        "a failed purge that did remove the row orphans its provided turns"
    );

    // The directory sync that failed also marks the profile degraded, after the row was
    // replaced; an unreadable health state must not turn that into a kept transcript.
    *state.canonical_health.write().await = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec!["default".into()],
    };
    assert!(
        super::delete::pane_session_row_removed(
            &state,
            &id,
            "default",
            DeletionDisposition::Failed
        )
        .await,
        "a degraded profile still answers whether the row is gone"
    );
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn purge_of_a_busy_session_names_the_holder_and_retries_after_release() -> anyhow::Result<()>
{
    use axum::body::to_bytes;
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("busy purge", "/tmp/busy-purge");
    row.source_profile = "busy".into();
    row.status = Status::Stopped;
    row.trash();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("busy", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let generation = storage.update(|rows, _| {
        Ok(rows[0]
            .try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Restore,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )
            .unwrap())
    })?;

    let single = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert_eq!(single.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(single.into_body(), usize::MAX).await?)?;
    assert_eq!(body["error"], "lifecycle_busy");
    assert_eq!(body["operation"], "restore");

    let batch = delete_workspace(
        State(state.clone()),
        Some(Json(DeleteWorkspaceBody {
            session_ids: vec![id.clone()],
            ..Default::default()
        })),
    )
    .await
    .into_response();
    assert_eq!(batch.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(batch.into_body(), usize::MAX).await?)?;
    assert_eq!(body["error"], "lifecycle_busy");
    assert_eq!(body["busy"][0]["id"], id.as_str());
    assert_eq!(storage.load()?.len(), 1);

    let restore = restore_session(State(state.clone()), Path(id.clone()))
        .await
        .into_response();
    assert_eq!(restore.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(restore.into_body(), usize::MAX).await?)?;
    assert_eq!(body["error"], "lifecycle_busy");
    assert_eq!(body["operation"], "restore");

    storage.update(|rows, _| {
        rows[0].release_lifecycle_reservation_if_owned(
            crate::session::LifecycleOperation::Restore,
            generation,
        );
        Ok(())
    })?;
    let retried = delete_session(State(state.clone()), Path(id), None)
        .await
        .into_response();
    assert_eq!(retried.status(), StatusCode::OK);
    assert!(storage.load()?.is_empty());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn purge_of_a_retained_handoff_reports_busy_launch_over_http() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("owed handoff", "/tmp/owed-handoff");
    row.source_profile = "owed".into();
    row.status = Status::Stopped;
    row.terminal_handoff = Some(Box::new(crate::session::test_support::launch_owed_handoff(
        &row,
    )));
    row.trash();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("owed", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let single = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert_eq!(single.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(single.into_body(), usize::MAX).await?)?;
    assert_eq!(body["error"], "lifecycle_busy");
    assert_eq!(body["operation"], "launch");

    let batch = delete_workspace(
        State(state.clone()),
        Some(Json(DeleteWorkspaceBody {
            session_ids: vec![id.clone()],
            ..Default::default()
        })),
    )
    .await
    .into_response();
    assert_eq!(batch.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(batch.into_body(), usize::MAX).await?)?;
    assert_eq!(body["busy"][0]["id"], id.as_str());
    assert_eq!(storage.load()?.len(), 1);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn workspace_purge_retains_shared_files_when_structured_shutdown_is_unproven(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut owner = Instance::new("owner", "");
    let root = crate::session::scratch::provision_scratch_dir(&owner.id)?;
    owner.project_path = root.to_string_lossy().into_owned();
    owner.source_profile = "shutdown-proof".into();
    owner.status = Status::Stopped;
    owner.scratch = true;
    let mut sibling = Instance::new("sibling", &owner.project_path);
    sibling.source_profile = owner.source_profile.clone();
    sibling.status = Status::Stopped;
    sibling.view = crate::session::View::Structured;
    let owner_id = owner.id.clone();
    let sibling_id = sibling.id.clone();
    std::fs::write(root.join("payload"), b"live workspace")?;
    let state =
        crate::server::test_support::build_test_app_state(vec![owner.clone(), sibling.clone()]);
    let storage = Storage::new("shutdown-proof", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.extend([owner, sibling]);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    std::fs::create_dir_all(crate::process::worker_registry::record_path(&sibling_id)?)?;
    let plan = vec![
        (sibling_id.clone(), DeleteSessionBody::default()),
        (owner_id.clone(), DeleteSessionBody::default()),
    ];
    let (deleted, _, failed, _, _) =
        purge_workspace_artifacts(&state, owner_id.clone(), plan.clone(), false).await;
    assert_eq!(std::fs::read(root.join("payload"))?, b"live workspace");
    assert!(deleted.is_empty());
    assert!(failed.iter().any(|failure| failure.id == sibling_id));
    let rows = storage.load()?;
    assert!(rows.iter().any(|row| row.id == owner_id));
    assert!(rows.iter().any(|row| row.id == sibling_id));
    drop(state);
    std::fs::remove_dir(crate::process::worker_registry::record_path(&sibling_id)?)?;
    let mut recovered = storage.load()?;
    for row in &mut recovered {
        row.source_profile = "shutdown-proof".into();
    }
    let state = crate::server::test_support::build_test_app_state(recovered);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let (deleted, _, failed, _, _) =
        purge_workspace_artifacts(&state, owner_id.clone(), plan, false).await;
    assert!(failed.is_empty(), "{}", serde_json::to_string(&failed)?);
    assert!(deleted.contains(&sibling_id));
    assert!(deleted.contains(&owner_id));
    assert!(storage.load()?.is_empty());
    assert!(!root.exists());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn workspace_purge_keeps_owner_when_a_sibling_was_restored() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut owner = Instance::new("owner", "/tmp/workspace-purge");
    owner.source_profile = "workspace-purge".into();
    owner.status = Status::Stopped;
    let mut sibling = Instance::new("sibling", "/tmp/workspace-purge");
    sibling.source_profile = owner.source_profile.clone();
    sibling.status = Status::Stopped;
    sibling.trash();
    let owner_id = owner.id.clone();
    let sibling_id = sibling.id.clone();
    let state =
        crate::server::test_support::build_test_app_state(vec![owner.clone(), sibling.clone()]);
    let storage = Storage::new("workspace-purge", state.file_watch.clone())?;
    sibling.untrash();
    storage.update(|rows, _| {
        rows.extend([owner, sibling]);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let response = delete_workspace(
        State(state.clone()),
        Some(Json(DeleteWorkspaceBody {
            session_ids: vec![owner_id.clone(), sibling_id.clone()],
            ..Default::default()
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let snapshot = state.runtime.snapshot(&state).await?;
    assert!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| row.id == owner_id),
        "a restored sibling still needs its workspace owner"
    );
    assert!(snapshot
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == sibling_id && row.trashed_at.is_none()));
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn overlapping_workspace_purges_complete_without_lock_inversion() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut rows = vec![
        Instance::new("left", "/tmp/purge-overlap"),
        Instance::new("right", "/tmp/purge-overlap"),
    ];
    for row in &mut rows {
        row.source_profile = "purge-overlap".into();
        row.status = Status::Stopped;
    }
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    let state = crate::server::test_support::build_test_app_state(rows.clone());
    let storage = Storage::new("purge-overlap", state.file_watch.clone())?;
    storage.update(|stored, _| {
        stored.extend(rows);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let left_gate = state.session_service.prompt_submission(&ids[0]).await;
    let right_gate = state.session_service.prompt_submission(&ids[1]).await;
    let mut claims = state.session_service.watch_submission_claims();
    let launch = |owner: String, sibling: String| {
        let state = state.clone();
        tokio::spawn(async move {
            let plan = vec![
                (sibling, DeleteSessionBody::default()),
                (owner.clone(), DeleteSessionBody::default()),
            ];
            purge_workspace_artifacts(&state, owner, plan, false).await
        })
    };
    let mut left = launch(ids[0].clone(), ids[1].clone());
    let mut right = launch(ids[1].clone(), ids[0].clone());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        claims.recv().await.unwrap();
        claims.recv().await.unwrap();
    })
    .await?;
    drop(right_gate);
    drop(left_gate);
    let completed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(&mut left, &mut right)
    })
    .await;
    if completed.is_err() {
        left.abort();
        right.abort();
    }
    let (left, right) =
        completed.expect("overlapping purge commands must not hold each other indefinitely");
    let (mut deleted, _, left_failed, _, _) = left?;
    let (right_deleted, _, right_failed, _, _) = right?;
    assert!(left_failed.is_empty() && right_failed.is_empty());
    deleted.extend(right_deleted);
    deleted.sort();
    let mut expected = ids;
    expected.sort();
    assert_eq!(deleted, expected);
    assert!(storage.load()?.is_empty());
    assert!(state.instances.read().await.is_empty());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn pin_completion_is_reflected_in_the_canonical_snapshot() {
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "pin-reflection";
    let seed = Instance::new("pin-target", "/tmp/repo");
    let id = seed.id.clone();
    Storage::new_unwatched(profile)
        .unwrap()
        .update(|rows, _| {
            rows.push(seed);
            Ok(())
        })
        .unwrap();
    let loaded =
        crate::server::reload::load_all_profiles(&crate::file_watch::FileWatchService::noop())
            .unwrap();
    let state = crate::server::test_support::build_test_app_state_with_policy(
        loaded.instances,
        vec!["localhost".into()],
        Vec::new(),
        None,
    );

    *state.canonical_metadata.write().await = loaded.metadata;
    let before = state.runtime.publish(&state).await.unwrap();
    let mut peer = Instance::new("peer-target", "/tmp/peer");
    let peer_id = peer.id.clone();
    peer.group_path = "peer/group".into();
    Storage::new_unwatched(profile)
        .unwrap()
        .update(|rows, groups| {
            rows.push(peer);
            let mut group = crate::session::Group::new("group", "peer/group");
            group.collapsed = true;
            groups.push(group);
            Ok(())
        })
        .unwrap();
    let app = crate::server::test_support::build_router_for_test(state.clone());
    let request = |epochs: &[&str]| {
        let mut request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/api/sessions/{id}/pin"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ));
        for epoch in epochs {
            request = request.header(crate::daemon::RUNTIME_EPOCH_HEADER, *epoch);
        }
        request
            .body(axum::body::Body::from(r#"{"pinned":true}"#))
            .unwrap()
    };
    let epoch = before.value.cursor.epoch.as_str();
    for invalid in [&["previous-daemon-lifetime"][..], &[epoch, epoch][..]] {
        let response = app.clone().oneshot(request(invalid)).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "runtime_epoch_mismatch"
        );
    }
    assert_eq!(
        state.runtime.snapshot(&state).await.unwrap().value.cursor,
        before.value.cursor
    );
    let response = app.oneshot(request(&[epoch])).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let reflected = state.runtime.snapshot(&state).await.unwrap();
    let row = reflected
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(
        row.pinned_at.is_some(),
        "a completed pin must already be visible in the shared snapshot"
    );
    assert_eq!(reflected.value.cursor.epoch, before.value.cursor.epoch);
    assert!(reflected.value.cursor.revision > before.value.cursor.revision);
    assert_eq!(
        response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER],
        reflected.value.cursor.epoch.as_str()
    );
    assert_eq!(
        response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        reflected.value.cursor.revision
    );
    assert!(reflected
        .value
        .contents
        .sessions
        .iter()
        .any(|row| { row.id == peer_id && row.group_path == "peer/group" }));
    let profile = reflected
        .value
        .contents
        .profiles
        .iter()
        .find(|entry| entry.name == profile)
        .unwrap();
    assert!(profile
        .groups
        .iter()
        .any(|group| { group.path == "peer/group" && group.collapsed }));
}

#[tokio::test]
#[serial_test::serial]
async fn abandon_purge_requires_current_ownership_without_waiting_for_teardown(
) -> anyhow::Result<()> {
    use crate::session::LifecycleOperation;
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "abandon-purge";
    let mut row = Instance::new("blocked purge", "/tmp/abandon-purge");
    row.status = Status::Stopped;
    let generation = row.try_acquire_lifecycle_reservation(
        LifecycleOperation::Purge,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;
    let id = row.id.clone();
    let storage = Storage::new_unwatched(profile)?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    let loaded =
        crate::server::reload::load_all_profiles(&crate::file_watch::FileWatchService::noop())?;
    let state = crate::server::test_support::build_test_app_state_with_policy(
        loaded.instances,
        vec!["localhost".into()],
        Vec::new(),
        None,
    );
    *state.canonical_metadata.write().await = loaded.metadata;
    let before = state.runtime.publish(&state).await?;
    let lifecycle = storage.acquire_instance_lifecycle_lock(&id)?;
    let submission = state.session_service.prompt_submission(&id).await;
    let instance_guard = state.instance_lock(&id).await.lock_owned().await;
    let mut background = tokio::task::JoinSet::new();
    let mut claims = state.session_service.watch_submission_claims();
    background.spawn({
        let state = state.clone();
        let id = id.clone();
        async move {
            let _ = delete_session(State(state), Path(id), None).await;
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), claims.recv())
        .await?
        .unwrap();
    let completed = delete_session(
        State(state.clone()),
        Path("missing-purge-reader".into()),
        None,
    )
    .await
    .into_response();
    assert_eq!(completed.status(), StatusCode::NOT_FOUND);
    let (queued, waiting) = tokio::sync::oneshot::channel();
    background.spawn({
        let namespace = state.profile_namespace.clone();
        async move {
            queued.send(()).unwrap();
            let _exclusive = namespace.write().await;
        }
    });
    waiting.await?;
    let app = crate::server::test_support::build_router_for_test(state.clone());
    let request = |expected_generation| {
        axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{id}/purge/abandon"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(
                crate::daemon::RUNTIME_EPOCH_HEADER,
                before.value.cursor.epoch.as_str(),
            )
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ))
            .body(axum::body::Body::from(
                serde_json::json!({"expected_generation": expected_generation}).to_string(),
            ))
            .unwrap()
    };
    for (operation, expected, code) in [
        (
            LifecycleOperation::Purge,
            generation + 1,
            "lifecycle_superseded",
        ),
        (LifecycleOperation::Stop, generation, "lifecycle_locked"),
    ] {
        storage.update(|rows, _| {
            rows[0].lifecycle_reservation.as_mut().unwrap().op = operation;
            Ok(())
        })?;
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            app.clone().oneshot(request(expected)),
        )
        .await??;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.headers()[crate::daemon::ERROR_CODE_HEADER], code);
        assert!(!response
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        let stored = storage.load()?;
        assert!(stored
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .lifecycle_reservation_is_owned(operation, generation));
    }
    let peer = Instance::new("peer commit", "/tmp/abandon-purge-peer");
    let peer_id = peer.id.clone();
    storage.update(|rows, _| {
        rows[0].lifecycle_reservation.as_mut().unwrap().op = LifecycleOperation::Purge;
        rows.push(peer);
        Ok(())
    })?;
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        app.oneshot(request(generation)),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let reflected = state.runtime.snapshot(&state).await?;
    assert_eq!(
        response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER],
        reflected.value.cursor.epoch.as_str()
    );
    assert_eq!(
        response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
            .to_str()?
            .parse::<u64>()?,
        reflected.value.cursor.revision
    );
    assert!(reflected.value.cursor.revision > before.value.cursor.revision);
    assert!(!reflected
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == id));
    assert!(reflected
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == peer_id));
    assert!(!storage.load()?.iter().any(|row| row.id == id));
    drop(instance_guard);
    drop(submission);
    drop(lifecycle);
    state.runtime.work.shutdown.cancel();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.runtime.work.drain(),
    )
    .await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(result) = background.join_next().await {
            result.unwrap();
        }
    })
    .await?;
    assert!(!storage.load()?.iter().any(|row| row.id == id));
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn abandon_purge_preserves_read_only_and_cityhall_policy() -> anyhow::Result<()> {
    use crate::session::LifecycleOperation;
    use tower::ServiceExt;

    for (read_only, cityhall, structured, expected) in [
        (true, false, false, StatusCode::FORBIDDEN),
        (false, true, false, StatusCode::FORBIDDEN),
        (false, true, true, StatusCode::ACCEPTED),
    ] {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("policy purge", "/tmp/abandon-policy");
        row.status = Status::Stopped;
        if structured {
            row.view = crate::session::View::Structured;
        }
        let generation = row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Purge,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )?;
        let id = row.id.clone();
        let storage = Storage::new_unwatched("abandon-policy")?;
        storage.update(|rows, _| {
            rows.push(row);
            Ok(())
        })?;
        let loaded =
            crate::server::reload::load_all_profiles(&crate::file_watch::FileWatchService::noop())?;
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            loaded.instances,
            vec!["localhost".into()],
            Vec::new(),
            None,
            |state| {
                state.read_only = read_only;
                state.cityhall_mode = cityhall;
            },
        );
        *state.canonical_metadata.write().await = loaded.metadata;
        let snapshot = state.runtime.publish(&state).await?;
        let app = crate::server::test_support::build_router_for_test(state.clone());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{id}/purge/abandon"))
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header(
                        crate::daemon::RUNTIME_EPOCH_HEADER,
                        snapshot.value.cursor.epoch.as_str(),
                    )
                    .extension(axum::extract::ConnectInfo(
                        crate::server::peer::ConnectionPeer::UnixOwner {
                            uid: nix::unistd::geteuid().as_raw(),
                        },
                    ))
                    .body(axum::body::Body::from(
                        serde_json::json!({"expected_generation": generation}).to_string(),
                    ))?,
            )
            .await?;
        assert_eq!(response.status(), expected);
        assert_eq!(
            storage.load()?.iter().any(|row| row.id == id),
            expected == StatusCode::FORBIDDEN
        );
        if expected == StatusCode::FORBIDDEN {
            assert!(storage
                .load()?
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .lifecycle_reservation_is_owned(LifecycleOperation::Purge, generation));
            assert!(!response
                .headers()
                .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        }
        state.runtime.work.shutdown.cancel();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state.runtime.work.drain(),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn pin_selector_refuses_busy_namespace_and_hidden_exact_ids() -> anyhow::Result<()> {
    use crate::daemon::{ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER};
    use crate::server::test_support;
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    let mut hidden = Instance::new("Hidden terminal", "/tmp/hidden-pin");
    hidden.view = crate::session::View::Terminal;
    hidden.source_profile = "main".into();
    let mut visible = Instance::new(&hidden.id, "/tmp/visible-pin");
    visible.view = crate::session::View::Structured;
    visible.source_profile = "main".into();
    let rows = vec![hidden.clone(), visible.clone()];
    test_support::seed_instances_on_disk_for_test("main", rows.clone());
    let state = test_support::build_test_app_state_with_policy_configured(
        rows,
        vec!["localhost".into()],
        Vec::new(),
        None,
        |state| state.cityhall_mode = true,
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let baseline = state.runtime.publish(&state).await?.value.cursor.clone();
    let app = test_support::build_router_for_test(state.clone());
    let request = |id: &str, body: serde_json::Value| {
        axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/api/sessions/{id}/pin"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(RUNTIME_EPOCH_HEADER, &baseline.epoch)
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ))
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    let scoped = |selector: &str| {
        request(
            "by-selector",
            serde_json::json!({
                "profile": "main", "selector": selector, "select_pinned": true
            }),
        )
    };

    let held = state.profile_namespace.read().await;
    let busy = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        app.clone().oneshot(scoped(&visible.id)),
    )
    .await??;
    let busy = assert_response_status(busy, StatusCode::CONFLICT, "namespace held").await;
    assert_eq!(busy.headers()[ERROR_CODE_HEADER], "pin_namespace_busy");
    drop(held);

    let absent = serde_json::to_vec(&crate::daemon::SessionLookupError::NotFound)?;
    for selector in [hidden.id.as_str(), "not-found"] {
        let response = app.clone().oneshot(scoped(selector)).await?;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response.headers()[ERROR_CODE_HEADER],
            "pin_selection_refused"
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await?
                .as_ref(),
            absent
        );
    }
    let storage = Storage::open_unwatched("main")?;
    assert!(storage.load()?.iter().all(|row| !row.is_pinned()));
    assert_eq!(state.runtime.publish(&state).await?.value.cursor, baseline);
    let accepted = app.clone().oneshot(scoped(&visible.id)).await?;
    assert_eq!(accepted.status(), StatusCode::OK);
    let is_pinned = || -> anyhow::Result<bool> {
        Ok(storage
            .load()?
            .iter()
            .find(|row| row.id == visible.id)
            .unwrap()
            .is_pinned())
    };
    assert!(is_pinned()?);

    let legacy = app
        .oneshot(request(
            &visible.id,
            serde_json::json!({
                "pinned": false, "client_tag": "batch"
            }),
        ))
        .await?;
    assert_eq!(legacy.status(), StatusCode::OK);
    assert!(!is_pinned()?);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn by_id_field_updates_persist_and_return_a_runtime_receipt() -> anyhow::Result<()> {
    use crate::daemon::{RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER};
    use crate::server::test_support;
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::set_unread_enabled(true);
    let mut row = Instance::new("Field updates", "/tmp/field-updates");
    row.view = crate::session::View::Structured;
    row.source_profile = "main".into();
    let id = row.id.clone();
    test_support::seed_instances_on_disk_for_test("main", vec![row.clone()]);
    let state = test_support::build_test_app_state_with_policy_configured(
        vec![row],
        vec!["localhost".into()],
        Vec::new(),
        None,
        |_| {},
    );
    test_support::refresh_canonical_metadata_for_test(&state).await;
    let epoch = state
        .runtime
        .publish(&state)
        .await?
        .value
        .cursor
        .epoch
        .clone();
    let app = test_support::build_router_for_test(state.clone());
    let storage = Storage::open_unwatched("main")?;
    let persisted = || -> anyhow::Result<Instance> {
        Ok(storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap())
    };

    type Case = (
        &'static str,
        serde_json::Value,
        fn(&Instance) -> bool,
        fn(&crate::daemon::SessionResponse) -> bool,
    );
    let cases: [Case; 3] = [
        (
            "pin",
            serde_json::to_value(crate::daemon::UpdatePinBody::Unscoped { pinned: true })?,
            Instance::is_pinned,
            |row| row.pinned_at.is_some(),
        ),
        (
            "unread",
            serde_json::json!({ "unread": true }),
            Instance::is_unread,
            |row| row.unread,
        ),
        (
            "snooze",
            serde_json::json!({ "minutes": 30 }),
            Instance::is_snoozed,
            |row| row.snoozed_until.is_some(),
        ),
    ];
    let mut last_revision = 0;
    for (route, body, field_set, published_set) in cases {
        assert!(!field_set(&persisted()?), "{route}: starts unset");
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/sessions/{id}/{route}"))
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header(RUNTIME_EPOCH_HEADER, &epoch)
                    .extension(axum::extract::ConnectInfo(
                        crate::server::peer::ConnectionPeer::UnixOwner {
                            uid: nix::unistd::geteuid().as_raw(),
                        },
                    ))
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        assert_eq!(response.headers()[RUNTIME_EPOCH_HEADER], epoch, "{route}");
        let revision: u64 = response.headers()[RUNTIME_REVISION_HEADER]
            .to_str()?
            .parse()?;
        assert!(revision > last_revision, "{route}: receipt advances");
        last_revision = revision;
        assert!(field_set(&persisted()?), "{route}: persisted");
        let snapshot = state.runtime.snapshot(&state).await?;
        assert!(
            snapshot.value.cursor.revision >= revision,
            "{route}: snapshot covers the receipt"
        );
        let published = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(
            published_set(published),
            "{route}: receipt snapshot carries the update"
        );
    }
    Ok(())
}

#[tokio::test]
async fn abandon_purge_inherits_a_namespace_lease_published_after_it_started() -> anyhow::Result<()>
{
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let held = state.profile_namespace.write().await;
    let mut purge = Box::pin(
        state
            .runtime
            .purge_namespace_lease(&state.profile_namespace),
    );
    assert!(futures_util::poll!(purge.as_mut()).is_pending());
    let mut writer = Box::pin(state.profile_namespace.write());
    assert!(futures_util::poll!(writer.as_mut()).is_pending());
    let mut abandon = Box::pin(
        state
            .runtime
            .abandon_namespace_lease(&state.profile_namespace),
    );
    assert!(futures_util::poll!(abandon.as_mut()).is_pending());
    drop(held);
    let purge = purge.await;
    let abandon = tokio::time::timeout(std::time::Duration::from_secs(5), abandon).await?;
    drop(purge);
    assert!(
        futures_util::poll!(writer.as_mut()).is_pending(),
        "abandon cleanup must retain namespace exclusion after the original purge ends"
    );
    drop(abandon);
    drop(tokio::time::timeout(std::time::Duration::from_secs(5), writer).await?);
    Ok(())
}

#[test]
fn notification_patch_distinguishes_omitted_from_null() {
    let patch: UpdateNotificationsBody =
        serde_json::from_str(r#"{"notify_on_idle":null,"notify_on_error":false}"#).unwrap();
    assert!(matches!(patch.notify_on_waiting, Tristate::Unset));
    assert!(matches!(patch.notify_on_idle, Tristate::Clear));
    assert!(matches!(patch.notify_on_error, Tristate::Set(false)));
    assert_eq!(
        serde_json::to_value(patch).unwrap(),
        serde_json::json!({"notify_on_idle": null, "notify_on_error": false}),
    );
}

fn build_rename_test_state(
    persisted: Vec<Instance>,
    mut cached: Vec<Instance>,
) -> (Storage, std::sync::Arc<crate::server::AppState>) {
    for row in &mut cached {
        if row.source_profile.is_empty() {
            row.source_profile = "default".into();
        }
    }
    let storage = Storage::new_unwatched("default").unwrap();
    storage
        .update(|instances, _groups| {
            *instances = persisted;
            Ok(())
        })
        .unwrap();
    let state = crate::server::test_support::build_test_app_state(cached);
    (storage, state)
}

/// #3411: a rename to a duplicate title, or a tied rename whose derived path
/// collides with another session's worktree, is refused.
#[tokio::test]
#[serial_test::serial]
async fn rename_session_rejects_duplicates_and_preserves_newer_cache() {
    {
        use axum::body::to_bytes;

        let _guard = crate::session::test_support::isolate_app_dir();
        let mut existing = Instance::new("main branch", "/tmp/repo/");
        existing.source_profile = "default".to_string();
        let mut target = Instance::new("throwaway", "/tmp/repo");
        target.source_profile = "default".to_string();
        let target_id = target.id.clone();
        let mut stale_existing = existing.clone();
        stale_existing.title = "previous title".to_string();
        let mut stale_target = target.clone();
        stale_target.project_path = "/tmp/stale".to_string();
        let (storage, state) =
            build_rename_test_state(vec![existing, target], vec![stale_existing, stale_target]);

        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let response = rename_session(
            State(state.clone()),
            Path(target_id.clone()),
            Ok(Json(RenameSessionBody {
                title: Some("main branch".to_string()),
                group: None,
                profile: None,
                rename_branch: false,
            })),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = to_bytes(response.into_body(), 2048).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("duplicate_session"));
        assert_eq!(
            state
                .instances
                .read()
                .await
                .iter()
                .find(|instance| instance.id == target_id)
                .unwrap()
                .title,
            "throwaway"
        );

        storage
            .update(|instances, _groups| {
                instances
                    .iter_mut()
                    .find(|instance| instance.id != target_id)
                    .unwrap()
                    .title = "other".to_string();
                Ok(())
            })
            .unwrap();
        // An unrelated durable user action must survive the complete canonical
        // publication; the cache is not a second session metadata authority.
        storage
            .update(|rows, _| {
                rows.iter_mut()
                    .find(|row| row.id == target_id)
                    .unwrap()
                    .pin();
                Ok(())
            })
            .unwrap();
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|instance| instance.id == target_id)
            .unwrap()
            .pin();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let response = rename_session(
            State(state.clone()),
            Path(target_id.clone()),
            Ok(Json(RenameSessionBody {
                title: Some("main branch".to_string()),
                group: None,
                profile: None,
                rename_branch: false,
            })),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let instances = state.instances.read().await;
        let target = instances
            .iter()
            .find(|instance| instance.id == target_id)
            .unwrap();
        assert_eq!(target.title, "main branch");
        assert_eq!(target.project_path, "/tmp/repo");
        assert_eq!(target.source_profile, "default");
        assert!(
            target.is_pinned(),
            "newer cached user action must survive rename publication"
        );
    }
    {
        let _guard = crate::session::test_support::isolate_app_dir();
        let _tie_guard = crate::session::test_support::TieWorkdirToNameGuard::set(true);
        let mut existing = Instance::new("main branch", "/tmp/worktrees/main-branch");
        existing.source_profile = "default".to_string();
        let mut drifted = Instance::new("main branch", "/tmp/worktrees/drifted");
        drifted.source_profile = "default".to_string();
        drifted.worktree_info = Some(worktree("main-branch", "/tmp/repo".to_string(), None));
        let drifted_id = drifted.id.clone();
        let (_storage, state) = build_rename_test_state(
            vec![existing.clone(), drifted.clone()],
            vec![existing, drifted],
        );

        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let response = rename_session(
            State(state),
            Path(drifted_id),
            Ok(Json(RenameSessionBody {
                title: Some("main branch".to_string()),
                group: None,
                profile: None,
                rename_branch: false,
            })),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn concurrent_renames_commit_only_one_same_identity_pair() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut first = Instance::new("first", "/tmp/shared");
    first.source_profile = "default".to_string();
    let mut second = Instance::new("second", "/tmp/shared/");
    second.source_profile = "default".to_string();
    let first_id = first.id.clone();
    let second_id = second.id.clone();
    let storage = Storage::new_unwatched("default").unwrap();
    storage
        .update(|instances, _groups| {
            *instances = vec![first.clone(), second.clone()];
            Ok(())
        })
        .unwrap();
    let state = crate::server::test_support::build_test_app_state(vec![first, second]);

    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let first_rename = rename_session(
        State(state.clone()),
        Path(first_id),
        Ok(Json(RenameSessionBody {
            title: Some("shared title".to_string()),
            group: None,
            profile: None,
            rename_branch: false,
        })),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let second_rename = rename_session(
        State(state.clone()),
        Path(second_id),
        Ok(Json(RenameSessionBody {
            title: Some("shared title".to_string()),
            group: None,
            profile: None,
            rename_branch: false,
        })),
    );
    let (first_response, second_response) = tokio::join!(first_rename, second_rename);
    let statuses = [
        first_response.into_response().status(),
        second_response.into_response().status(),
    ];
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == StatusCode::CONFLICT)
            .count(),
        1
    );
    assert_eq!(
        storage
            .load()
            .unwrap()
            .iter()
            .filter(|instance| {
                instance.title == "shared title"
                    && instance.project_path.trim_end_matches('/') == "/tmp/shared"
            })
            .count(),
        1
    );
}

// #2536: the workspace-delete order must tear down record-only siblings
// first and the shared-worktree owner last, so a sibling failure can never
// orphan a session against an already-removed worktree.
mod workspace_deletion {
    use super::*;

    fn body() -> DeleteWorkspaceBody {
        DeleteWorkspaceBody {
            session_ids: vec![],
            delete_worktree: true,
            delete_branch: true,
            delete_sandbox: true,
            force_delete: false,
            keep_scratch: false,
            ..Default::default()
        }
    }

    #[test]
    fn owner_is_last_and_siblings_are_record_only() {
        let plan = order_workspace_deletion(
            &["owner".to_string(), "sib1".to_string(), "sib2".to_string()],
            &body(),
        );
        let order: Vec<&str> = plan.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            order,
            vec!["sib1", "sib2", "owner"],
            "siblings must precede the owner so the worktree owner is torn down last"
        );
        for (id, b) in &plan[..2] {
            assert!(
                !b.delete_worktree,
                "sibling {id} must not remove the worktree"
            );
            assert!(!b.delete_branch, "sibling {id} must not delete the branch");
            assert!(
                b.delete_sandbox,
                "sibling {id} still tears down its own sandbox"
            );
        }
        let (_, owner_body) = plan.last().unwrap();
        assert!(owner_body.delete_worktree && owner_body.delete_branch);

        let mut off = body();
        off.delete_worktree = false;
        off.delete_branch = false;
        let plan = order_workspace_deletion(&["owner".to_string(), "sib".to_string()], &off);
        let (_, owner_body) = plan.last().unwrap();
        assert!(!owner_body.delete_worktree && !owner_body.delete_branch);

        assert!(order_workspace_deletion(&[], &body()).is_empty());
        let ids = ["a", "b", "a", "c", "b"].map(String::from);
        assert_eq!(dedupe_session_ids(&ids), vec!["a", "b", "c"]);

        // #2536 review: a deduped lone owner (also the single-session case)
        // keeps the real worktree flags rather than the record-only ones.
        let ids = dedupe_session_ids(&["owner".to_string(), "owner".to_string()]);
        let plan = order_workspace_deletion(&ids, &body());
        assert_eq!(plan.len(), 1);
        let (id, b) = &plan[0];
        assert_eq!(id, "owner");
        assert!(
            b.delete_worktree && b.delete_branch,
            "the deduped owner must still own the worktree cleanup"
        );
    }
}

// CityHall create-time capability gate (#7): create_session rejects a
// non-ACP agent up front instead of downgrading to a hidden terminal view.
mod cityhall_capability {
    use super::*;
    use crate::session::test_support::isolate_app_dir;
    use serial_test::serial;

    /// `acp_enable` gates on this predicate, not `pick_agent_for_tool`: the
    /// default-agent fallback always names a registry entry, so a post-fallback
    /// lookup would report every tool capable (#3583).
    #[test]
    #[serial]
    fn acp_capability_follows_agent_name_not_the_default_fallback() {
        {
            // An explicit `agent_name` can point at a different `agent_acp_cmd`
            // entry than `tool`, so keying the lookup off `tool` reported
            // not-capable for an agent that spawns fine.
            let _tmp = isolate_app_dir();
            crate::session::config::update_config(|c| {
                c.session
                    .agent_acp_cmd
                    .insert("acp-helper".into(), "acp-helper --acp".into());
            })
            .unwrap();
            let path = std::path::Path::new("/nonexistent");
            assert!(agent_is_acp_capable(
                "default",
                path,
                "plain-tool",
                Some("acp-helper"),
            ));
            // Without the override there is nothing to resolve to, so the same
            // tool stays not-capable.
            assert!(!agent_is_acp_capable("default", path, "plain-tool", None));
        }
        {
            let _tmp = isolate_app_dir();
            let fallback = crate::session::config::DEFAULT_ACP_AGENT;
            assert!(
                crate::acp::AgentRegistry::with_defaults()
                    .get(fallback)
                    .is_some(),
                "the fallback must be spawnable, which is what makes it useless as a gate"
            );
            assert!(!agent_is_acp_capable(
                "default",
                std::path::Path::new("/nonexistent"),
                "plain-tool",
                None,
            ));
            // Built-in agents resolve via the registry without reading config.
            assert!(agent_is_acp_capable(
                "default",
                std::path::Path::new("/nonexistent"),
                "claude",
                None,
            ));
        }
    }
}

// #2587: the artifact route serves only canonicalized files confined to
// the session's artifact dir, sets nosniff, and never serves HTML inline.
mod artifact_route {
    use super::*;
    use crate::session::test_support::isolate_app_dir;
    use axum::body::to_bytes;
    use axum::extract::Path as AxumPath;
    use axum::http::header;
    use serial_test::serial;

    /// #2587: a type that can execute script as a top-level document must
    /// download rather than render inline, because the frontend opens artifacts
    /// via a same-origin blob URL. Passive types stay inline with `nosniff`.
    #[tokio::test]
    #[serial]
    async fn serves_passive_types_inline_and_scriptable_ones_as_attachments() {
        let _tmp = isolate_app_dir();
        let id = format!("art-{}", uuid::Uuid::new_v4());
        let dir = crate::session::artifacts::session_artifact_dir(&id).unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());

        // (file name, bytes, content type, expected Content-Disposition)
        let cases: [(&str, &[u8], &str, Option<&str>); 3] = [
            ("shot.png", b"\x89PNG\r\n", "image/png", None),
            (
                "d.svg",
                b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
                "application/octet-stream",
                Some("attachment"),
            ),
            (
                "status.html",
                b"<h1>hi</h1>",
                "application/octet-stream",
                Some("attachment"),
            ),
        ];

        for (name, bytes, content_type, disposition) in cases {
            std::fs::write(dir.join(name), bytes).unwrap();
            let resp = serve_session_artifact(
                State(std::sync::Arc::clone(&state)),
                AxumPath((id.clone(), name.to_string())),
            )
            .await
            .into_response();
            assert_eq!(resp.status(), StatusCode::OK, "{name}");
            assert_eq!(
                resp.headers().get(header::CONTENT_TYPE).unwrap(),
                content_type,
                "{name}"
            );
            assert_eq!(
                resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
                "nosniff",
                "{name}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_DISPOSITION)
                    .map(|v| v.to_str().unwrap()),
                disposition,
                "{name}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn rejects_traversal_with_empty_body() {
        let _tmp = isolate_app_dir();
        let id = format!("art-{}", uuid::Uuid::new_v4());
        crate::session::artifacts::session_artifact_dir(&id).unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let resp = serve_session_artifact(
            State(state),
            AxumPath((id, "../../../../etc/hosts".to_string())),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty(), "unexpected body: {body:?}");
    }

    #[tokio::test]
    #[serial]
    async fn serves_javascript_as_attachment() {
        // A `.js` artifact is a scriptable top-level document: the frontend
        // opens artifacts through a same-origin blob URL, so it must download
        // with an opaque type rather than render (or worse, execute) there.
        let _tmp = isolate_app_dir();
        let id = format!("art-{}", uuid::Uuid::new_v4());
        let dir = crate::session::artifacts::session_artifact_dir(&id).unwrap();
        std::fs::write(dir.join("app.js"), b"alert(1)").unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let resp = serve_session_artifact(State(state), AxumPath((id, "app.js".to_string())))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment"
        );
    }

    #[tokio::test]
    #[serial]
    async fn serves_a_non_inline_type_as_an_attachment() {
        // Same rule the diff route's "Open file" applies: only a type a browser
        // renders in a tab stays inline, so a blob URL can never become a
        // document the dashboard origin interprets for us.
        let _tmp = isolate_app_dir();
        let id = format!("art-{}", uuid::Uuid::new_v4());
        let dir = crate::session::artifacts::session_artifact_dir(&id).unwrap();
        std::fs::write(dir.join("data.json"), b"{}").unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let resp = serve_session_artifact(State(state), AxumPath((id, "data.json".to_string())))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment"
        );
    }

    #[tokio::test]
    #[serial]
    async fn refuses_a_file_over_the_raw_byte_cap() {
        // The read goes through the shared bounded confined reader, so an
        // oversized artifact is a 413 rather than an unbounded allocation.
        // `set_len` makes the file sparse, so the assertion costs no disk.
        let _tmp = isolate_app_dir();
        let id = format!("art-{}", uuid::Uuid::new_v4());
        let dir = crate::session::artifacts::session_artifact_dir(&id).unwrap();
        let file = std::fs::File::create(dir.join("huge.bin")).unwrap();
        file.set_len(artifacts::MAX_RAW_FILE_BYTES + 1).unwrap();
        drop(file);
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let resp = serve_session_artifact(State(state), AxumPath((id, "huge.bin".to_string())))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn the_scriptable_set_covers_the_javascript_family() {
        for essence in [
            "text/html",
            "image/svg+xml",
            "application/atom+xml",
            "text/javascript",
            "application/javascript",
            "application/x-javascript",
            "text/ecmascript",
            "application/ecmascript",
            "application/x-ecmascript",
        ] {
            assert!(artifacts::is_scriptable(essence), "{essence}");
        }
        for essence in ["text/plain", "image/png", "application/json", "text/css"] {
            assert!(!artifacts::is_scriptable(essence), "{essence}");
        }
    }
}

fn make_test_instance() -> Instance {
    let mut inst = Instance::new("test-session", "/tmp/test-project");
    inst.tool = "claude".to_string();
    inst.status = Status::Running;
    inst.group_path = "work/projects".to_string();
    inst
}

fn worktree(
    branch: &str,
    main_repo_path: impl Into<String>,
    base_branch: Option<&str>,
) -> crate::session::WorktreeInfo {
    crate::session::WorktreeInfo {
        branch: branch.to_string(),
        main_repo_path: main_repo_path.into(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: base_branch.map(str::to_string),
    }
}

#[tokio::test]
#[serial_test::serial]
async fn force_smart_rename_preflight_skips_name_gate_and_sees_only_user_override() {
    use axum::body::to_bytes;

    async fn rejection_code(repo: &std::path::Path) -> String {
        let mut inst = Instance::new("Vikings", repo.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.source_profile = "default".to_string();
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let resp = force_smart_rename(axum::extract::State(state), axum::extract::Path(id))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        body["error"].as_str().unwrap().to_owned()
    }

    {
        let tmp_home = tempfile::tempdir().expect("tempdir HOME");
        let repo = tempfile::tempdir().expect("tempdir repo");
        let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());

        // A repo declaring the override changes nothing: command-bearing
        // session fields are not repo-overridable (#3154).
        let cfg_dir = repo.path().join(".agent-of-empires");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(
            cfg_dir.join("config.toml"),
            "[session.agent_command_override]\nclaude = \"wrapper-3058\"\n",
        )
        .unwrap();
        assert_eq!(
            rejection_code(repo.path()).await,
            "no_prompt",
            "a repo must not be able to declare the agent command override"
        );

        // The user's own override is still seen through the repo-aware
        // resolution the preflight routes through (#3058).
        let app_dir = crate::session::get_app_dir().expect("isolated app dir");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("config.toml"),
            "[session.agent_command_override]\nclaude = \"wrapper-3058\"\n",
        )
        .unwrap();
        assert_eq!(
            rejection_code(repo.path()).await,
            "command_overridden",
            "preflight must see the user's override via repo-aware resolution"
        );
    }
    {
        let tmp_home = tempfile::tempdir().expect("tempdir HOME");
        let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());

        // "Auto-name now" regenerates over a custom title, so the preflight
        // falls through to the next gate instead of `NameNotDefault`.
        let mut inst = Instance::new("Vikings", "/tmp/custom-name-regen");
        inst.title = "Fix login bug".to_string();
        inst.tool = "claude".to_string();
        inst.source_profile = "default".to_string();
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();

        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let resp = force_smart_rename(axum::extract::State(state), axum::extract::Path(id))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        let msg = String::from_utf8_lossy(&body);
        assert!(
            !msg.contains("custom name"),
            "manual regenerate must not refuse a custom-named session; got: {msg}"
        );
        assert!(
            msg.contains("No prompt to name this session from yet"),
            "must fall through to the next gate instead; got: {msg}"
        );
    }
}

// #5784: the TUI decodes the 202 body as the session row.
#[tokio::test]
#[serial_test::serial]
async fn force_smart_rename_answers_a_terminal_session_with_its_row() {
    use axum::body::to_bytes;

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let project = tempfile::tempdir().expect("tempdir project");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let mut inst = Instance::new("Vikings", project.path().to_str().unwrap());
    inst.tool = "claude".to_string();
    inst.source_profile = "default".to_string();
    let id = inst.id.clone();

    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let resp = force_smart_rename(
        axum::extract::State(state.clone()),
        axum::extract::Path(id.clone()),
    )
    .await
    .into_response();
    state.runtime.work.drain().await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert!(resp
        .headers()
        .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
    assert!(resp
        .headers()
        .contains_key(crate::daemon::RUNTIME_EPOCH_HEADER));
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let row: crate::daemon::SessionResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(row.id, id);
}

// Regression witness for #2603: the ACP-capability and smart-rename overlays
// share ONE per-request `SessionConfig` cache keyed by (profile, project_path),
// so three instances covering two unique pairs must trigger exactly two
// resolver calls. A non-built-in tool is used so the ACP overlay does not
// short-circuit on the built-in registry and hide a regression.
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_shares_config_resolution_across_overlays() {
    use std::sync::atomic::Ordering;

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());

    let mk = |profile: &str, project_path: &str| {
        let mut inst = Instance::new("test-session", project_path);
        inst.tool = "custom-tool-2603".to_string();
        inst.source_profile = profile.to_string();
        inst
    };
    let a = mk("default", "/tmp/repo-a-2603");
    let a2 = mk("default", "/tmp/repo-a-2603");
    let b = mk("default", "/tmp/repo-b-2603");

    // The counter lives on this state, so no concurrent test can bump it.
    let state = crate::server::test_support::build_test_app_state(vec![a, a2, b]);

    let _envelope = list_sessions(
        axum::extract::State(state.clone()),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await;
    let misses = state.list_sessions_resolver_misses.load(Ordering::Relaxed);

    assert_eq!(
        misses, 2,
        "shared cache must resolve once per unique (profile, project_path) across both overlays; got {misses}",
    );
}

fn run_git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

// Source discovery can open the repo through libgit2, so a main checkout shared by many
// sessions must be discovered once per request, not on every cache hit.
#[test]
#[serial_test::serial]
fn session_cfg_cache_discovers_a_repeated_main_checkout_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let repo = tempfile::tempdir().expect("tempdir repo");
    run_git(repo.path(), &["init", "-q"]);
    let path = repo.path().to_str().unwrap();

    let misses = AtomicUsize::new(0);
    let mut store = super::SessionCfgStore::default();
    let mut cache = super::model::SessionCfgCache::new(&mut store, &misses);
    for _ in 0..3 {
        cache.resolve("default", path);
        cache.structured_view("default", path);
    }

    assert_eq!(cache.discoveries, 1);
    assert_eq!(misses.load(Ordering::Relaxed), 1);
}

// Regression witness for #5665: the store outlives a request, so an unchanged
// config is neither rediscovered nor re-resolved, while any input edit, even one
// that keeps the file's size, resolves again on the next request.
#[test]
#[serial_test::serial]
fn session_cfg_store_reresolves_only_after_an_input_edit() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let global = crate::session::get_app_dir()
        .expect("app dir")
        .join("config.toml");
    let repo = tempfile::tempdir().expect("tempdir repo");
    run_git(repo.path(), &["init", "-q"]);
    let repo_config = repo.path().join(".agent-of-empires/config.toml");
    std::fs::create_dir_all(repo_config.parent().unwrap()).unwrap();
    let legacy_config = repo.path().join(".aoe/config.toml");
    std::fs::create_dir_all(legacy_config.parent().unwrap()).unwrap();
    let path = repo.path().to_str().unwrap();

    let mut store = super::SessionCfgStore::default();
    use crate::session::config::StructuredView::{Auto, Off};
    let detect = |name: &str| format!("[session.agent_detect_as]\n{name} = \"claude\"\n");
    // Misses, discoveries, then the resolved values, so a stale entry fails too.
    let mut request_at = |at: &str, edit: &dyn Fn()| {
        edit();
        let misses = AtomicUsize::new(0);
        let mut cache = super::model::SessionCfgCache::new(&mut store, &misses);
        let mut aliases: Vec<String> = cache
            .resolve("default", at)
            .agent_detect_as
            .keys()
            .cloned()
            .collect();
        aliases.sort();
        let view = cache.structured_view("default", at);
        (
            misses.load(Ordering::Relaxed),
            cache.discoveries,
            aliases.join(","),
            view,
        )
    };

    assert_eq!(
        request_at(path, &|| {}),
        (1, 1, String::new(), Auto),
        "first request"
    );
    assert_eq!(
        request_at(path, &|| {}),
        (0, 0, String::new(), Auto),
        "unchanged inputs"
    );
    let repo_dir = repo_config.parent().unwrap();
    let app_dir = global.parent().unwrap();
    let copy_dir = tempfile::tempdir().expect("tempdir config copy");
    let cases: [(&str, &dyn Fn(), &str, _); 8] = [
        (
            "legacy repo config created",
            &|| std::fs::write(&legacy_config, detect("ll")).unwrap(),
            "ll",
            Auto,
        ),
        // The loader picks a dangling primary over the legacy file, and the legacy file again once it goes.
        (
            "dangling primary link created",
            &|| std::os::unix::fs::symlink("/nonexistent", &repo_config).unwrap(),
            "",
            Auto,
        ),
        (
            "dangling primary link removed",
            &|| std::fs::remove_file(&repo_config).unwrap(),
            "ll",
            Auto,
        ),
        (
            "repo config created",
            &|| std::fs::write(&repo_config, detect("aa")).unwrap(),
            "aa",
            Auto,
        ),
        (
            "same-size repo config edit",
            &|| std::fs::write(&repo_config, detect("bb")).unwrap(),
            "bb",
            Auto,
        ),
        (
            "global config edit",
            &|| std::fs::write(&global, "[acp]\nstructured_view = \"off\"\n").unwrap(),
            "bb",
            Off,
        ),
        // A repo config directory linked to the app dir is the global config, so it is skipped.
        (
            "repo config dir linked to the app dir",
            &|| {
                std::fs::remove_dir_all(repo_dir).unwrap();
                std::os::unix::fs::symlink(app_dir, repo_dir).unwrap();
            },
            "",
            Off,
        ),
        (
            "link retargeted to an identical copy",
            &|| {
                std::fs::copy(&global, copy_dir.path().join("config.toml")).unwrap();
                std::fs::remove_file(repo_dir).unwrap();
                std::os::unix::fs::symlink(copy_dir.path(), repo_dir).unwrap();
            },
            "",
            Off,
        ),
    ];
    for (case, edit, aliases, view) in cases {
        assert_eq!(
            request_at(path, edit),
            (1, 0, aliases.to_string(), view),
            "{case}"
        );
    }
    run_git(
        repo.path(),
        &["config", "core.worktree", copy_dir.path().to_str().unwrap()],
    );
    assert_eq!(
        request_at(path, &|| {}),
        (1, 1, String::new(), Off),
        "core.worktree edit"
    );

    // A linked worktree's main repo follows a retargeted link in its gitdir path.
    let layout = tempfile::tempdir().expect("tempdir worktree layout");
    for (repo, alias) in [("a", "aa"), ("b", "bb")] {
        let root = layout.path().join(repo);
        std::fs::create_dir_all(root.join(".git/worktrees/w")).unwrap();
        std::fs::create_dir_all(root.join(".agent-of-empires")).unwrap();
        std::fs::write(root.join(".agent-of-empires/config.toml"), detect(alias)).unwrap();
    }
    let current = layout.path().join("current");
    let worktree = layout.path().join("w");
    std::fs::create_dir(&worktree).unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}/.git/worktrees/w\n", current.display()),
    )
    .unwrap();
    // Git records the worktree in each admin dir; a link is only real if it does.
    for repo in ["a", "b"] {
        std::fs::write(
            layout.path().join(repo).join(".git/worktrees/w/gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
    }
    let worktree = worktree.to_str().unwrap();
    let link = |repo: &str| {
        let _ = std::fs::remove_file(&current);
        std::os::unix::fs::symlink(layout.path().join(repo), &current).unwrap();
    };
    for (repo, alias) in [("a", "aa"), ("b", "bb")] {
        let (misses, _, aliases, _) = request_at(worktree, &|| link(repo));
        assert_eq!((misses, aliases.as_str()), (1, alias), "worktree of {repo}");
    }

    // An empty profile shares the entry of the default profile it names.
    let misses = AtomicUsize::new(0);
    let mut cache = super::model::SessionCfgCache::new(&mut store, &misses);
    cache.resolve("", path);
    cache.resolve(&crate::session::config::effective_profile(""), path);
    assert_eq!(misses.load(Ordering::Relaxed), 1, "empty profile");

    // A `.git` file pointing nowhere skips discovery; a failed discovery is retried, not cached.
    let broken_cases: [(&str, fn(&std::path::Path), usize); 2] = [
        (
            "gitfile pointing nowhere",
            |dir| std::fs::write(dir.join(".git"), "gitdir: /nonexistent\n").unwrap(),
            0,
        ),
        (
            "unopenable .git dir",
            |dir| std::fs::create_dir(dir.join(".git")).unwrap(),
            1,
        ),
    ];
    for (case, setup, discoveries) in broken_cases {
        let broken = tempfile::tempdir().expect("tempdir broken repo");
        setup(broken.path());
        let broken = broken.path().to_str().unwrap();
        for _ in 0..2 {
            let misses = AtomicUsize::new(0);
            let mut cache = super::model::SessionCfgCache::new(&mut store, &misses);
            cache.resolve("default", broken);
            assert_eq!(cache.discoveries, discoveries, "{case}");
        }
    }
}

// Repo roots that differ only in non-UTF-8 bytes must not share a config. APFS rejects such names.
#[cfg(target_os = "linux")]
#[test]
#[serial_test::serial]
fn session_cfg_cache_keeps_non_utf8_repo_roots_apart() {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let tmp = tempfile::tempdir().expect("tempdir repos");
    let paths: Vec<String> = [b"r\xff".as_slice(), b"r\xfe".as_slice()]
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let main = tmp.path().join(std::ffi::OsStr::from_bytes(name));
            std::fs::create_dir(&main).unwrap();
            run_git(&main, &["init", "-q"]);
            run_git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
            let worktree = tmp.path().join(format!("wt{i}"));
            run_git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "b",
                    worktree.to_str().unwrap(),
                ],
            );
            worktree.to_str().unwrap().to_owned()
        })
        .collect();

    let misses = AtomicUsize::new(0);
    let mut store = super::SessionCfgStore::default();
    let mut cache = super::model::SessionCfgCache::new(&mut store, &misses);
    for path in &paths {
        cache.resolve("default", path);
    }

    assert_eq!(misses.load(Ordering::Relaxed), 2);
}

// Regression witness for #5610: sessions in linked worktrees of one repo read the
// same repo config, so they must share one resolution instead of one per worktree.
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_resolves_config_once_per_repo_across_linked_worktrees() {
    use std::sync::atomic::Ordering;

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let repo = tempfile::tempdir().expect("tempdir repo");
    let main = repo.path().join("main");
    std::fs::create_dir(&main).unwrap();
    run_git(&main, &["init", "-q"]);
    run_git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let sessions: Vec<Instance> = (0..3)
        .map(|i| {
            let worktree = repo.path().join(format!("wt{i}"));
            run_git(
                &main,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("b{i}"),
                    worktree.to_str().unwrap(),
                ],
            );
            let mut inst = Instance::new("test-session", worktree.to_str().unwrap());
            inst.tool = "custom-tool-5610".to_string();
            inst.source_profile = "default".to_string();
            inst
        })
        .collect();

    let state = crate::server::test_support::build_test_app_state(sessions);
    let _envelope = list_sessions(
        axum::extract::State(state.clone()),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await;
    let misses = state.list_sessions_resolver_misses.load(Ordering::Relaxed);

    assert_eq!(
        misses, 1,
        "linked worktrees of one repo must share one resolution; got {misses}",
    );
}

// Sessions of one custom claude wrapper in one repo derive `keeps_context` from the shared
// cached config, so the whole list costs one resolution, not one per row.
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_derives_keeps_context_from_the_cached_config() {
    use std::sync::atomic::Ordering;

    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let project = tempfile::tempdir().expect("tempdir project");
    const PROFILE: &str = "keeps-context-list-test";
    let path = crate::session::config::profile_config::get_profile_config_path(PROFILE).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = tmp_home.path().join(".claude");
    std::fs::write(
        &path,
        format!(
            "[session.agent_execution_as]\ncorp-claude = \"claude\"\n\
             [session.agent_config_dir]\ncorp-claude = {store:?}\n\
             [session.agent_detect_as]\ncorp-claude = \"claude\"\n"
        ),
    )
    .unwrap();

    let sessions: Vec<Instance> = (0..3)
        .map(|_| {
            let mut inst = Instance::new("test-session", project.path().to_str().unwrap());
            inst.tool = "corp-claude".to_string();
            inst.command = "corp-wrapper --serve".to_string();
            inst.source_profile = PROFILE.to_string();
            inst
        })
        .collect();
    // The row constructor reads no config; only the list overlay can know this wrapper's identity.
    let bare = super::model::session_response_from_instance_with_plan(
        &crate::acp::AgentRegistry::with_defaults(),
        &sessions[0],
        &crate::json_probe::Memo::default(),
        None,
        crate::daemon::AcpWorkerState::Absent,
        (None, None),
        None,
    );
    assert!(!bare.keeps_context);
    let state = crate::server::test_support::build_test_app_state(sessions);

    let response = list_sessions(
        axum::extract::State(state.clone()),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body).unwrap();

    assert_eq!(envelope.sessions.len(), 3);
    assert!(envelope.sessions.iter().all(|s| s.keeps_context));
    let misses = state.list_sessions_resolver_misses.load(Ordering::Relaxed);
    assert_eq!(
        misses, 1,
        "rows sharing a profile and repo must share one resolution; got {misses}",
    );
}

#[tokio::test]
#[serial_test::serial]
async fn list_sessions_flags_only_terminal_sessions_when_structured_view_is_off() {
    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let app_dir = crate::session::get_app_dir().expect("app dir");
    std::fs::write(
        app_dir.join("config.toml"),
        "[acp]\nstructured_view = \"off\"\n",
    )
    .expect("global config");

    let mk = |id: &str, view: crate::session::View| {
        let mut inst = Instance::new("test-session", &format!("/tmp/{id}"));
        inst.id = id.to_string();
        inst.tool = "claude".to_string();
        inst.source_profile = "default".to_string();
        inst.view = view;
        inst
    };
    let state = crate::server::test_support::build_test_app_state(vec![
        mk("svo-terminal", crate::session::View::Terminal),
        mk("svo-structured", crate::session::View::Structured),
    ]);

    let response = list_sessions(
        axum::extract::State(state),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body).unwrap();
    let off: Vec<_> = envelope
        .sessions
        .iter()
        .map(|s| (s.id.as_str(), s.structured_view_off))
        .collect();
    assert_eq!(off, [("svo-terminal", true), ("svo-structured", false)]);
}

/// A structured `fork_from` runs the agent of the row that recorded the
/// conversation, since the TUI and web forks send only the parent's tool.
#[test]
fn a_structured_fork_runs_the_parents_agent() {
    let row = |tool: &str, agent_name: Option<&str>, acp: &str| {
        let mut inst = make_test_instance();
        inst.tool = tool.into();
        inst.agent_name = agent_name.map(Into::into);
        inst.acp_session_id = Some(acp.into());
        inst.source_profile = "work".into();
        inst
    };
    let rows = [
        row("claude-acct", None, "tool-only"),
        row("claude", Some("claude-acct"), "named"),
        row("claude", None, "builtin"),
        row("claude", None, "ambiguous"),
        row("claude", Some("claude-acct"), "ambiguous"),
        row("claude", Some("claude-acct"), "ambiguous-reversed"),
        row("claude", None, "ambiguous-reversed"),
        row("claude-acct", None, "tool-first"),
        row("claude", Some("claude-acct"), "tool-first"),
        row("claude", Some("claude-acct"), "named-first"),
        row("claude-acct", None, "named-first"),
    ];
    let ok = |agent: Option<&str>| Ok(agent.map(str::to_string));
    for (parent, tool, agent_name, want) in [
        ("tool-only", "claude-acct", None, ok(None)),
        ("named", "claude", None, ok(Some("claude-acct"))),
        (
            "named",
            "claude",
            Some("claude-acct"),
            ok(Some("claude-acct")),
        ),
        ("named", "claude", Some("claude"), Err(())),
        // Naming the parent's agent as the tool runs that same agent.
        ("named", "claude-acct", None, ok(None)),
        ("builtin", "claude", None, ok(None)),
        ("builtin", "claude-acct", None, Err(())),
        ("ambiguous", "claude", None, Err(())),
        ("ambiguous-reversed", "claude", None, Err(())),
        // Rows agreeing on the agent resolve the same in either order.
        ("tool-first", "claude", None, ok(Some("claude-acct"))),
        ("named-first", "claude", None, ok(Some("claude-acct"))),
        ("tool-first", "claude-acct", None, ok(None)),
        ("named-first", "claude-acct", None, ok(None)),
        ("unrecorded", "claude", Some("x"), ok(Some("x"))),
    ] {
        assert_eq!(
            create::structured_fork_agent_name(&rows, parent, "work", tool, agent_name)
                .map_err(|_| ()),
            want,
            "{parent} / {tool} / {agent_name:?}"
        );
    }
    // Two profiles can share a custom alias with different commands and stores,
    // so only a built-in parent forks into another profile.
    for (parent, tool) in [("tool-only", "claude-acct"), ("named", "claude")] {
        let refused = create::structured_fork_agent_name(&rows, parent, "home", tool, None);
        assert!(
            refused.is_err_and(|message| message.contains("profile")),
            "{parent}"
        );
    }
    assert_eq!(
        create::structured_fork_agent_name(&rows, "builtin", "home", "claude", None),
        Ok(None)
    );
}

/// Both fork routes hold a custom parent to its own agent and profile: two
/// profiles can share an alias that launches different commands and stores.
#[tokio::test]
#[serial_test::serial]
async fn create_holds_a_structured_fork_to_the_parents_agent_and_profile() {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| {
        c.session
            .agent_acp_cmd
            .insert("claude-acct".into(), "/state/acct-acp.sh".into());
        c.session
            .agent_execution_as
            .insert("claude-acct".into(), "claude".into());
        c.session
            .agent_config_dir
            .insert("claude-acct".into(), "~/.claude-acct".into());
    })
    .unwrap();
    let project = tempfile::tempdir().unwrap();
    let acp_id = "11111111-1111-4111-8111-111111111111";
    let mut parent = make_test_instance();
    parent.source_profile = "work".into();
    parent.tool = "claude".into();
    parent.agent_name = Some("claude-acct".into());
    parent.view = crate::session::View::Structured;
    parent.acp_session_id = Some(acp_id.into());
    let parent_id = parent.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![parent]);

    // `fork_from`, from the served "test" profile.
    for (agent_name, refusal) in [
        ("claude", "the agent of the session it forks"),
        ("claude-acct", "the profile of the session it forks"),
    ] {
        let response = create::create_session(
            State(state.clone()),
            axum::extract::Query(create::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(create_body_from_json(serde_json::json!({
                "path": project.path(), "tool": "claude", "agent_name": agent_name,
                "view": "structured", "fork_from": acp_id,
            })))),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{agent_name}");
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains(refusal), "{agent_name}: {body}");
    }

    // `fork_session_id`.
    let body = |profile: &str| {
        create_body_from_json(serde_json::json!({
            "path": project.path(), "profile": profile, "tool": "claude",
            "agent_name": "claude-acct", "view": "structured",
        }))
    };
    let refusal = create::resolve_canonical_fork_seed(&state, &body("test"), &parent_id)
        .await
        .unwrap_err();
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert_refusal_body(refusal, "fork_unsupported").await;
    let seed = create::resolve_canonical_fork_seed(&state, &body("work"), &parent_id)
        .await
        .unwrap();
    assert_eq!(
        seed,
        crate::session::ForkSeed::Structured {
            parent_acp_session_id: acp_id.into(),
        }
    );
}

#[tokio::test]
#[serial_test::serial]
async fn list_sessions_judges_custom_agent_capability_by_the_agent_name() {
    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    crate::session::config::update_config(|c| {
        c.session
            .agent_acp_cmd
            .insert("acp-helper".into(), "acp-helper --acp".into());
        c.session
            .agent_acp_cmd
            .insert("claude-acct".into(), "/state/acct-acp.sh".into());
        c.session
            .agent_execution_as
            .insert("claude-acct".into(), "claude".into());
        c.session
            .agent_config_dir
            .insert("claude-acct".into(), "~/.claude-acct".into());
    })
    .unwrap();

    let mk = |id: &str, agent_name: Option<&str>| {
        let mut inst = Instance::new("test-session", &format!("/tmp/{id}"));
        inst.id = id.to_string();
        inst.tool = "plain-tool".to_string();
        inst.agent_name = agent_name.map(str::to_string);
        inst.source_profile = "default".to_string();
        inst.view = crate::session::View::Structured;
        inst
    };
    let mut terminal_wrapper = mk("claude-wrapper-terminal", Some("claude-acct"));
    terminal_wrapper.view = crate::session::View::Terminal;
    let state = crate::server::test_support::build_test_app_state(vec![
        mk("named-agent", Some("acp-helper")),
        mk("tool-only", None),
        mk("claude-wrapper", Some("claude-acct")),
        terminal_wrapper,
    ]);

    let response = list_sessions(
        axum::extract::State(state),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body).unwrap();
    let capable: Vec<_> = envelope
        .sessions
        .iter()
        .map(|s| (s.id.as_str(), s.acp_capable, s.acp_can_fork))
        .collect();
    assert_eq!(
        capable,
        [
            ("named-agent", true, false),
            ("tool-only", false, false),
            ("claude-wrapper", true, true),
            ("claude-wrapper-terminal", true, false),
        ]
    );
}

#[tokio::test]
#[serial_test::serial]
async fn list_sessions_resolves_builtin_plugin_and_inherited_rows_from_one_registry() {
    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    crate::session::test_support::install_zeta_acp_plugin("");
    crate::session::config::update_config(|c| {
        c.session
            .agent_detect_as
            .insert("zeta-wrapper".into(), "zeta".into());
    })
    .unwrap();

    let mk = |id: &str, tool: &str| {
        let mut inst = Instance::new(id, &format!("/tmp/{id}"));
        inst.id = id.to_string();
        inst.tool = tool.to_string();
        inst.source_profile = "default".to_string();
        inst
    };
    let state = crate::server::test_support::build_test_app_state(vec![
        mk("builtin", "claude"),
        mk("plugin", "zeta"),
        mk("wrapper", "zeta-wrapper"),
        mk("unknown", "plain-tool"),
    ]);
    let response = list_sessions(
        axum::extract::State(state),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body).unwrap();
    let capable: Vec<_> = envelope
        .sessions
        .iter()
        .map(|s| (s.id.as_str(), s.acp_capable))
        .collect();
    assert_eq!(
        capable,
        [
            ("builtin", true),
            ("plugin", true),
            ("wrapper", true),
            ("unknown", false),
        ]
    );
}

/// The list advertises the solo commands of the agent that classifies the session's prompts:
/// its worker's agent, else the one its next spawn picks.
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_advertises_the_running_agents_reset_command() {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| {
        c.session
            .agent_acp_cmd
            .insert("bridge".into(), "bridge acp".into());
        c.session
            .agent_clear_alias
            .insert("bridge".into(), "/new".into());
        c.acp.default_agent = Some("bridge".into());
        c.session
            .agent_acp_cmd
            .insert("cursor".into(), "cursor-bridge acp".into());
        c.session
            .agent_clear_alias
            .insert("cursor".into(), "/clear".into());
    })
    .unwrap();
    let mk = |id: &str, tool: &str, structured: bool| {
        let mut inst = Instance::new(id, &format!("/tmp/{id}"));
        inst.id = id.to_string();
        inst.tool = tool.to_string();
        if structured {
            inst.view = crate::session::View::Structured;
        }
        inst
    };
    let state = crate::server::test_support::build_test_app_state(vec![
        mk("next-bridge", "bridge", true),
        mk("default-bridge", "unknown", true),
        mk("runs-bridge", "claude", true),
        mk("dead-bridge", "claude", true),
        mk("claude", "claude", true),
        mk("cursor", "cursor", true),
        mk("terminal-bridge", "bridge", false),
    ]);
    let _live =
        crate::acp::supervisor::test_support::save_agent_record("runs-bridge", "bridge", true);
    crate::acp::supervisor::test_support::save_agent_record("dead-bridge", "bridge", false);

    let advertised: Vec<_> = project_current(&state)
        .await
        .into_iter()
        .map(|s| {
            (
                s.id,
                s.agent_profile.clear_aliases,
                s.agent_profile.compact_aliases,
            )
        })
        .collect();
    let row = |id: &str, clear: &[&str], compact: &[&str]| {
        (
            id.to_string(),
            clear.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            compact.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        advertised,
        [
            row("next-bridge", &["/new"], &[]),
            row("default-bridge", &["/new"], &[]),
            row("runs-bridge", &["/new"], &[]),
            row("dead-bridge", &["/clear"], &["/compact"]),
            row("claude", &["/clear"], &["/compact"]),
            row("cursor", &[], &[]),
            row("terminal-bridge", &[], &[]),
        ]
    );
    for id in ["runs-bridge", "dead-bridge"] {
        crate::process::worker_registry::delete(id).ok();
    }
}

#[tokio::test]
#[serial_test::serial]
async fn list_sessions_state_filter() {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut live = Instance::new("live", "/tmp/scope-live");
    live.id = "scope-live".to_string();
    let mut trashed = Instance::new("trashed", "/tmp/scope-trashed");
    trashed.id = "scope-trashed".to_string();
    trashed.trash();
    let mut archived = Instance::new("archived", "/tmp/scope-archived");
    archived.id = "scope-archived".to_string();
    archived.archived_at = Some(crate::time::Timestamp::now());

    let state = crate::server::test_support::build_test_app_state(vec![
        live.clone(),
        trashed.clone(),
        archived.clone(),
    ]);

    async fn ids(response: impl IntoResponse) -> Vec<String> {
        let response = response.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let envelope: crate::daemon::SessionsEnvelope = serde_json::from_slice(&body).unwrap();
        envelope.sessions.into_iter().map(|s| s.id).collect()
    }

    let all = list_sessions(
        axum::extract::State(state.clone()),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await;
    assert_eq!(
        ids(all).await,
        ["scope-live", "scope-trashed", "scope-archived"]
    );

    let live_only = list_sessions(
        axum::extract::State(state.clone()),
        axum::extract::Query(ListSessionsQuery {
            state: Some(crate::session::SessionScope::Live),
        }),
        axum::http::HeaderMap::new(),
    )
    .await;
    assert_eq!(ids(live_only).await, ["scope-live"]);

    let trashed_only = list_sessions(
        axum::extract::State(state.clone()),
        axum::extract::Query(ListSessionsQuery {
            state: Some(crate::session::SessionScope::Trashed),
        }),
        axum::http::HeaderMap::new(),
    )
    .await;
    assert_eq!(ids(trashed_only).await, ["scope-trashed"]);

    let explicit_all = list_sessions(
        axum::extract::State(state),
        axum::extract::Query(ListSessionsQuery {
            state: Some(crate::session::SessionScope::All),
        }),
        axum::http::HeaderMap::new(),
    )
    .await;
    assert_eq!(
        ids(explicit_all).await,
        ["scope-live", "scope-trashed", "scope-archived"]
    );
}

#[tokio::test(start_paused = true)]
async fn wait_until_left_starting_resolves_on_broadcast() {
    let mut inst = Instance::new("starting", "/tmp/wait-b");
    inst.id = "wait-resolves".to_string();
    inst.status = Status::Starting;
    let state = crate::server::test_support::build_test_app_state(vec![inst]);

    let waiter =
        wait_until_left_starting(&state, "wait-resolves", std::time::Duration::from_secs(5));
    tokio::pin!(waiter);
    assert!(futures_util::poll!(waiter.as_mut()).is_pending());
    {
        let mut instances = state.instances.write().await;
        instances
            .iter_mut()
            .find(|i| i.id == "wait-resolves")
            .unwrap()
            .status = Status::Waiting;
    }
    state
        .status_tx
        .send(crate::server::push::StatusChange {
            instance_id: "wait-resolves".to_string(),
            instance_title: "starting".to_string(),
            effective_profile: "default".to_string(),
            old: Status::Starting,
            new: Status::Waiting,
            at: crate::time::Timestamp::now(),
            restores_prior: false,
            boot_seed: false,
        })
        .expect("the waiter must be subscribed before the transition");

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .expect("the broadcast must resolve before the fallback timeout");
    assert_eq!(result.map(|i| i.status), Some(Status::Waiting));
}

#[tokio::test(start_paused = true)]
async fn wait_until_left_starting_returns_now_or_with_current_status_at_timeout() {
    let mut inst = Instance::new("already-running", "/tmp/wait-a");
    inst.id = "wait-already-left".to_string();
    inst.status = Status::Running;
    let state = crate::server::test_support::build_test_app_state(vec![inst]);

    let result = wait_until_left_starting(
        &state,
        "wait-already-left",
        std::time::Duration::from_secs(5),
    );
    tokio::pin!(result);
    let result = futures_util::poll!(&mut result).map(|value| value.map(|i| i.status));
    assert_eq!(result, std::task::Poll::Ready(Some(Status::Running)));

    let vanished =
        wait_until_left_starting(&state, "never-existed", std::time::Duration::from_secs(5));
    tokio::pin!(vanished);
    assert!(matches!(
        futures_util::poll!(&mut vanished),
        std::task::Poll::Ready(None)
    ));

    let mut inst = Instance::new("stuck", "/tmp/wait-c");
    inst.id = "wait-timeout".to_string();
    inst.status = Status::Starting;
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let timeout = std::time::Duration::from_millis(150);
    let waiter = wait_until_left_starting(&state, "wait-timeout", timeout);
    tokio::pin!(waiter);
    assert!(futures_util::poll!(waiter.as_mut()).is_pending());
    state.instances.write().await[0].status = Status::Waiting;
    assert!(futures_util::poll!(waiter.as_mut()).is_pending());
    tokio::time::advance(timeout).await;
    assert_eq!(waiter.await.map(|i| i.status), Some(Status::Waiting));
}

#[test]
fn find_by_idempotency_key_matches_trashed_but_not_missing() {
    let mut with_key = Instance::new("has-key", "/tmp/idem-a");
    with_key.id = "idem-has-key".to_string();
    with_key.idempotency_key = Some("retry-token-1".to_string());
    with_key.trash(); // soft-deleted; a retry must still find it.

    let mut without_key = Instance::new("no-key", "/tmp/idem-b");
    without_key.id = "idem-no-key".to_string();

    let instances = vec![with_key, without_key];

    let found = find_by_idempotency_key(&instances, "retry-token-1");
    assert_eq!(found.map(|i| i.id.as_str()), Some("idem-has-key"));

    assert!(find_by_idempotency_key(&instances, "never-seen").is_none());
}

/// A parent whose conversation is qualified, as a capture leaves it.
fn qualified_parent_binding() -> crate::session::ConversationBinding {
    crate::session::ConversationBinding {
        session_id: "parent-uuid".into(),
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec!["/tmp/claude-store".into()],
            configuration: Vec::new(),
            exported_default_store: None,
            cwd: "/tmp".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        }),
        provenance: crate::session::ConversationProvenance::Observed,
        transcript_path: None,
    }
}

/// A parent binding that records the id without qualifying it: no execution
/// stands behind it, so `is_known()` is false whatever the provenance claims.
fn unqualified_parent_binding(
    provenance: crate::session::ConversationProvenance,
) -> crate::session::ConversationBinding {
    crate::session::ConversationBinding {
        execution: None,
        provenance,
        ..qualified_parent_binding()
    }
}

/// A parent row labelled `label`, recording `parent-uuid` and still carrying
/// `binding` when the row has one left.
fn parent_row(
    label: &str,
    binding: Option<crate::session::ConversationBinding>,
) -> crate::session::Instance {
    let mut row = crate::session::Instance::new(label, "/tmp");
    row.agent_session_id = Some("parent-uuid".into());
    row.agent_session_binding = binding;
    row
}

/// A parent row whose `id` the tie-break compares, so a test decides which
/// row a refusal names instead of inheriting a generated one.
fn parent_row_with_id(
    id: &str,
    label: &str,
    binding: Option<crate::session::ConversationBinding>,
) -> crate::session::Instance {
    let mut row = parent_row(label, binding);
    row.id = id.to_string();
    row
}

#[test]
fn a_fork_takes_toggles_and_workspace_from_the_elected_parent() {
    use crate::acp::mcp_rewrite::test_support::workspace_info;
    let toggles = |key: &str| -> crate::session::mcp::mcp_toggle::McpToggles {
        [(key.to_string(), false)].into()
    };
    let workspace = |dir: &str| {
        workspace_info(
            std::path::Path::new(dir),
            &[("api", std::path::Path::new("/main/api"))],
        )
    };
    let binding = qualified_parent_binding();
    let mut terminal = crate::session::Instance::new("terminal parent", "/tmp");
    terminal.agent_session_id = Some(binding.session_id.clone());
    terminal.agent_session_binding = Some(binding);
    terminal.mcp_toggles = toggles("docs");
    terminal.workspace_info = Some(workspace("/ws/terminal"));
    let mut structured = vec![
        crate::session::Instance::new("other", "/tmp"),
        crate::session::Instance::new("structured parent", "/tmp"),
    ];
    structured[0].acp_session_id = Some("other-acp".into());
    structured[0].mcp_toggles = toggles("other");
    structured[0].workspace_info = Some(workspace("/ws/other"));
    structured[1].acp_session_id = Some("parent-acp".into());
    structured[1].mcp_toggles = toggles("git");
    structured[1].workspace_info = Some(workspace("/ws/structured"));
    let terminal = [terminal];

    for (label, elected, expected) in [
        (
            "terminal",
            create::fork_parent("parent-uuid", false, &terminal),
            Some(("docs", "/ws/terminal")),
        ),
        (
            "structured",
            create::fork_parent("parent-acp", true, &structured),
            Some(("git", "/ws/structured")),
        ),
        (
            "missing",
            create::fork_parent("missing", true, &structured),
            None,
        ),
    ] {
        match (elected, expected) {
            (Some(row), Some((key, dir))) => {
                assert_eq!(row.mcp_toggles, toggles(key), "{label}");
                assert_eq!(
                    row.workspace_info
                        .as_ref()
                        .map(|info| info.workspace_dir.as_str()),
                    Some(dir),
                    "{label}"
                );
            }
            (None, None) => {}
            (row, expected) => panic!(
                "{label}: elected {:?}, expected {expected:?}",
                row.map(|row| &row.title)
            ),
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_forked_session_copies_its_parents_mcp_toggles() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let _adapters = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let project = tempfile::tempdir()?;
    let mut parent = Instance::new("toggled parent", project.path().to_str().unwrap());
    parent.source_profile = "fork-toggles".into();
    parent.tool = "claude".into();
    parent.view = crate::session::View::Structured;
    parent.status = Status::Stopped;
    parent.acp_session_id = Some("11111111-1111-4111-8111-111111111111".into());
    parent.mcp_toggles = [("docs".to_string(), false)].into();
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let state = crate::server::test_support::build_test_app_state_with_launcher(
        vec![parent.clone()],
        launcher,
    );
    let storage = Storage::new("fork-toggles", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(parent.clone());
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let mut panes = Vec::new();
    let mut guarded = std::collections::HashSet::from([parent.id.clone()]);
    for (title, fork) in [
        ("forked child", Some(parent.id.clone())),
        ("plain child", None),
    ] {
        let response = create_session(
            State(state.clone()),
            axum::extract::Query(create::CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(create_body_from_json(serde_json::json!({
                "title": title, "path": project.path(), "profile": "fork-toggles",
                "tool": "claude", "view": "structured", "fork_session_id": fork,
            })))),
        )
        .await
        .into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        for instance in storage.load()? {
            if guarded.insert(instance.id.clone()) {
                panes.push(crate::tmux::test_helpers::TmuxTestSession::from_name(
                    crate::tmux::Session::generate_name(&instance.id, &instance.title),
                ));
            }
        }
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{title}: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
    let rows = storage.load()?;
    let stored = |title: &str| {
        rows.iter()
            .find(|row| row.title == title)
            .map(|row| row.mcp_toggles.clone())
            .expect("created row is stored")
    };
    assert_eq!(stored("forked child"), parent.mcp_toggles);
    assert!(stored("plain child").is_empty());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn a_fork_at_its_parents_workspace_folder_keeps_the_workspace() -> anyhow::Result<()> {
    use crate::acp::mcp_rewrite::test_support::workspace_info;
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let _config_dir = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
    let home = dirs::home_dir().unwrap();
    let _claude = crate::session::test_support::install_login_shell_path_command(
        &home,
        "claude",
        "#!/bin/sh\ncase \" $* \" in *\" --session-id \"*) exec sleep 300 ;; esac\nexit 1\n",
    );
    let _adapters = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let claude_store = home.join(".claude");
    std::fs::create_dir_all(&claude_store)?;
    let claude_store = claude_store.canonicalize()?;
    let workspace_root = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(workspace_root.path())?;
    let elsewhere = tempfile::tempdir()?;
    let structured_acp_id = "11111111-1111-4111-8111-111111111111";
    let terminal_id = "22222222-2222-4222-8222-222222222222";
    let loose_acp_id = "33333333-3333-4333-8333-333333333333";
    let parent = |title: &str, branch: Option<&str>| {
        let mut row = Instance::new(title, workspace.to_str().unwrap());
        row.source_profile = "fork-workspace".into();
        row.tool = "claude".into();
        row.status = Status::Stopped;
        row.workspace_info = branch.map(|branch| {
            let mut info = workspace_info(
                &workspace,
                &[
                    ("api", std::path::Path::new("/fake/api")),
                    ("web", std::path::Path::new("/fake/web")),
                ],
            );
            info.branch = branch.into();
            info
        });
        row
    };
    let mut structured = parent("structured parent", Some("ws-structured"));
    structured.view = crate::session::View::Structured;
    structured.acp_session_id = Some(structured_acp_id.into());
    let mut terminal = parent("terminal parent", Some("ws-terminal"));
    terminal.agent_session_id = Some(terminal_id.into());
    terminal.agent_session_binding = Some(crate::session::ConversationBinding {
        session_id: terminal_id.into(),
        execution: Some(crate::session::ExecutionBinding {
            stores: vec![claude_store.clone()],
            cwd: workspace.clone(),
            ..qualified_parent_binding().execution.unwrap()
        }),
        ..qualified_parent_binding()
    });
    let mut loose = parent("loose parent", None);
    loose.view = crate::session::View::Structured;
    loose.acp_session_id = Some(loose_acp_id.into());

    let (launched_tx, mut launched) = tokio::sync::mpsc::unbounded_channel();
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _id| {
        let _ = launched_tx.send(config);
        Box::pin(async {
            Err::<crate::acp::acp_client::AcpClient, _>(crate::acp::acp_client::AcpError::Spawn(
                "test launcher".into(),
            ))
        })
    });
    let state = crate::server::test_support::build_test_app_state_with_launcher(
        vec![structured.clone(), terminal.clone(), loose.clone()],
        launcher,
    );
    let storage = Storage::new("fork-workspace", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.extend([structured.clone(), terminal.clone(), loose.clone()]);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let mut panes = Vec::new();
    let mut mismatches = Vec::new();
    let mut guarded: std::collections::HashSet<String> = [&structured, &terminal, &loose]
        .iter()
        .map(|row| row.id.clone())
        .collect();
    let workspace_json = |row: &Instance| serde_json::to_value(&row.workspace_info).unwrap();
    for (title, path, route, inherits, launches) in [
        (
            "by row id",
            workspace.as_path(),
            serde_json::json!({"view": "structured", "fork_session_id": structured.id}),
            Some(&structured),
            true,
        ),
        (
            "structured fork_from",
            workspace.as_path(),
            serde_json::json!({"view": "structured", "fork_from": structured_acp_id}),
            Some(&structured),
            true,
        ),
        (
            "terminal fork_from",
            workspace.as_path(),
            serde_json::json!({"fork_from": terminal_id}),
            Some(&terminal),
            false,
        ),
        (
            "at another path",
            elsewhere.path(),
            serde_json::json!({"view": "structured", "fork_session_id": structured.id}),
            None,
            true,
        ),
        (
            "parent without a workspace",
            workspace.as_path(),
            serde_json::json!({"view": "structured", "fork_session_id": loose.id}),
            None,
            true,
        ),
    ] {
        let mut body = serde_json::json!({
            "title": title, "path": path, "profile": "fork-workspace", "tool": "claude",
        });
        body.as_object_mut()
            .unwrap()
            .extend(route.as_object().unwrap().clone());
        let (status, response) = post_create(&state, body).await;
        for instance in storage.load()? {
            if guarded.insert(instance.id.clone()) {
                panes.push(crate::tmux::test_helpers::TmuxTestSession::from_name(
                    crate::tmux::Session::generate_name(&instance.id, &instance.title),
                ));
            }
        }
        assert_eq!(status, StatusCode::CREATED, "{title}: {response}");
        let fork = storage
            .load()?
            .into_iter()
            .find(|row| row.title == title)
            .expect("created row is stored");
        let stored = workspace_json(&fork);
        let diff_names: Vec<_> = diff_repos_of(&fork)
            .into_iter()
            .map(|repo| repo.name)
            .collect();
        match inherits {
            Some(parent) => {
                if stored != workspace_json(parent) {
                    mismatches.push(format!("{title}: stored workspace {stored}"));
                }
                if diff_names != [Some("api".to_string()), Some("web".to_string())] {
                    mismatches.push(format!("{title}: diff repos {diff_names:?}"));
                }
            }
            None => {
                if !stored.is_null() {
                    mismatches.push(format!("{title}: stored workspace {stored}"));
                }
            }
        }
        if launches {
            let launch = tokio::time::timeout(std::time::Duration::from_secs(30), launched.recv())
                .await?
                .expect("structured creation launches the agent");
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while state.session_service.has_profile_creation("fork-workspace") {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the detached create settles before the app dir goes away");
            if let Some(parent) = inherits {
                let checkout = &parent.workspace_info.as_ref().unwrap().repos[0].worktree_path;
                if launch.config_path != std::path::Path::new(checkout) {
                    mismatches.push(format!(
                        "{title}: launch reads config from {}",
                        launch.config_path.display()
                    ));
                }
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn a_failed_fork_at_its_parents_workspace_folder_leaves_the_workspace_in_place(
) -> anyhow::Result<()> {
    use crate::acp::mcp_rewrite::test_support::workspace_info;
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir()?;
    crate::session::purge_owners::initialize(&app)?;
    crate::tmux::tool_retirement::initialize(&app)?;
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let _adapters = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_config(|config| {
        config.host_hooks.before_session = vec!["exit 7".into()];
    })?;
    let acp_id = "11111111-1111-4111-8111-111111111111";
    let sandbox = tempfile::tempdir()?;
    let workspace = std::fs::canonicalize(sandbox.path())?.join("workspace");
    std::fs::create_dir(&workspace)?;
    let mut members = Vec::new();
    for name in ["api", "web"] {
        let (main, _repo) = crate::git::test_support::init_repo();
        crate::git::test_support::run_git(
            main.path(),
            &[
                "worktree",
                "add",
                "-b",
                "feature",
                workspace.join(name).to_str().unwrap(),
            ],
        );
        members.push((name, main));
    }
    let member_refs: Vec<_> = members
        .iter()
        .map(|(name, main)| (*name, main.path()))
        .collect();
    let mut parent = Instance::new("workspace parent", workspace.to_str().unwrap());
    parent.source_profile = "fork-rollback".into();
    parent.tool = "claude".into();
    parent.view = crate::session::View::Structured;
    parent.status = Status::Stopped;
    parent.acp_session_id = Some(acp_id.into());
    parent.workspace_info = Some(workspace_info(&workspace, &member_refs));
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(vec![parent], launcher);
    let _storage = Storage::new("fork-rollback", state.file_watch.clone())?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let (status, body) = post_create(
        &state,
        serde_json::json!({
            "title": "failing fork", "path": workspace, "profile": "fork-rollback",
            "tool": "claude", "view": "structured", "fork_from": acp_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "create_failed", "{body}");
    assert_eq!(body["stage"], "starting", "{body}");
    for (name, _) in &members {
        assert!(
            workspace.join(name).is_dir(),
            "{name} worktree survives the rollback"
        );
    }
    assert!(workspace.is_dir());
    Ok(())
}

#[test]
fn fork_seed_and_structured_fork_guard_agree_per_agent() {
    {
        let parent_binding = qualified_parent_binding();
        let mut parent = crate::session::Instance::new("parent", "/tmp");
        parent.agent_session_id = Some(parent_binding.session_id.clone());
        parent.agent_session_binding = Some(parent_binding.clone());

        let seed = resolve_create_fork_seed("parent-uuid", false, &[parent])
            .expect("claude terminal fork allowed");
        match seed {
            crate::session::ForkSeed::Terminal {
                parent,
                child_session_id,
                ..
            } => {
                assert_eq!(*parent, parent_binding);
                assert!(crate::session::capture::is_valid_session_id(
                    &child_session_id
                ));
            }
            _ => panic!("expected Terminal seed"),
        }

        let seed = resolve_create_fork_seed("parent-acp-id", true, &[])
            .expect("structured fork seed is always allowed at create time");
        assert_eq!(
            seed,
            crate::session::ForkSeed::Structured {
                parent_acp_session_id: "parent-acp-id".into(),
            }
        );
    }
    {
        // The create-time guard and the web `acp_can_fork` projection share
        // `structured_fork_capable`, so they must agree per agent.
        // claude is ACP-capable with a real fork strategy: forkable.
        assert!(crate::session::fork::structured_fork_capable(
            "claude", None
        ));
        // aoe-agent is ACP-capable but resume-only (no fork strategy), so the
        // create guard must reject a structured fork for it just as the web
        // suppresses the Fork affordance; gating on ACP-capability alone would
        // accept a create that can only fail later at the `session/fork`
        // handshake.
        assert!(!crate::session::fork::structured_fork_capable(
            "aoe-agent",
            None
        ));
        // codex and opencode are ACP-registered AND declare a real terminal
        // ForkStrategy (used by the CLI `--fork-from` path), but neither ACP
        // adapter is verified to implement `session/fork`. Gating on
        // "fork_strategy != Unsupported" alone would report them forkable and
        // reproduce the same dead-end-handshake failure this function exists
        // to prevent for aoe-agent.
        assert!(!crate::session::fork::structured_fork_capable(
            "codex", None
        ));
        assert!(!crate::session::fork::structured_fork_capable(
            "opencode", None
        ));
        // A non-ACP tool is neither ACP-capable nor fork-capable.
        assert!(!crate::session::fork::structured_fork_capable(
            "definitely-not-an-acp-agent",
            None
        ));

        // The two surfaces must report the same capability for each agent.
        for tool in [
            "claude",
            "aoe-agent",
            "codex",
            "opencode",
            "definitely-not-an-acp-agent",
        ] {
            let mut inst = make_test_instance();
            inst.tool = tool.to_string();
            // A terminal row never carries the flag, whatever the agent.
            assert!(!session_response_from_instance(&inst).acp_can_fork);
            inst.view = crate::session::View::Structured;
            assert_eq!(
                session_response_from_instance(&inst).acp_can_fork,
                crate::session::fork::structured_fork_capable(tool, None),
                "acp_can_fork and the create guard disagree for '{tool}'"
            );
        }
    }
}

#[test]
fn session_response_carries_the_agents_solo_commands() {
    let cases: [(&str, &[&str], &[&str]); 2] = [
        ("claude", &["/clear"], &["/compact"]),
        ("definitely-not-an-acp-agent", &[], &[]),
    ];
    for (tool, clear, compact) in cases {
        let mut inst = make_test_instance();
        inst.tool = tool.to_string();
        let response = session_response_from_instance(&inst);
        assert_eq!(
            (
                response.agent_profile.clear_aliases,
                response.agent_profile.compact_aliases
            ),
            (
                clear.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                compact.iter().map(|s| s.to_string()).collect::<Vec<_>>()
            ),
            "{tool}"
        );
    }
}

/// A binding migration left unattributed is enough to fork, because the row's
/// own agent decides the capability, while a row with no binding at all names
/// no agent and stays refused.
#[test]
fn fork_from_a_bindingless_parent_is_refused_as_unqualified() {
    let mut unattributed = crate::session::Instance::new("parent", "/tmp");
    unattributed.agent_session_id = Some("parent-uuid".into());
    unattributed.agent_session_binding =
        Some(crate::session::ConversationBinding::unknown("parent-uuid"));
    assert!(matches!(
        resolve_create_fork_seed("parent-uuid", false, &[unattributed]),
        Ok(crate::session::ForkSeed::Terminal { .. })
    ));

    let mut bare = crate::session::Instance::new("parent", "/tmp");
    bare.agent_session_id = Some("parent-uuid".into());
    assert_eq!(
        resolve_create_fork_seed("parent-uuid", false, &[bare]),
        Err((
            crate::session::ForkDenied::UnqualifiedParent {
                preallocated: false,
                recorded: "parent-uuid".into(),
            },
            Some(0),
        ))
    );
}

/// A pinned row carries the id it was pinned to, so the fork resolves on the
/// conversation the row names, not the one `agent_session_id` still holds.
#[test]
fn fork_from_resolves_the_conversation_the_parent_carries() {
    let carried = qualified_parent_binding();
    let mut parent = crate::session::Instance::new("parent", "/tmp");
    parent.agent_session_id = Some("pre-pin-uuid".into());
    parent.resume_intent = crate::session::ResumeIntent::Use("parent-uuid".into());
    parent.resume_binding = Some(carried.clone());

    match resolve_create_fork_seed("parent-uuid", false, &[parent.clone()])
        .expect("the pinned conversation is the one to fork")
    {
        crate::session::ForkSeed::Terminal { parent: seeded, .. } => assert_eq!(*seeded, carried),
        crate::session::ForkSeed::Structured { .. } => panic!("expected Terminal seed"),
    }
    // The superseded id names no conversation the row carries, so it resolves
    // nothing rather than a fork of the pinned one.
    assert_eq!(
        resolve_create_fork_seed("pre-pin-uuid", false, &[parent]),
        Err((crate::session::ForkDenied::NoParentSession, None))
    );
}

/// When every row carrying the id is one no fork can be dispatched from, the
/// refusal names the same state whichever order the load returned them in, and
/// the row it points at is the one holding the lowest `id`, not the one that
/// arrived first.
#[test]
fn fork_from_bare_and_degraded_rows_is_refused_the_same_way_in_either_order() {
    use crate::session::ConversationProvenance;
    let bare = parent_row_with_id("a-bare", "bare", None);
    let stale = parent_row_with_id(
        "b-stale",
        "stale",
        Some(unqualified_parent_binding(
            ConversationProvenance::Preallocated,
        )),
    );
    for (parents, elected) in [
        (vec![bare.clone(), stale.clone()], 0),
        (vec![stale, bare], 1),
    ] {
        assert_eq!(
            resolve_create_fork_seed("parent-uuid", false, &parents),
            Err((
                crate::session::ForkDenied::UnqualifiedParent {
                    preallocated: false,
                    recorded: "parent-uuid".into(),
                },
                Some(elected),
            ))
        );
    }
}

/// A row a migration left unattributed is forkable on its own agent, so it
/// outranks a bare id that carries no evidence: a bare row holding the lower
/// `id` must not decide the fork and refuse a seed that would have worked,
/// whichever order the two arrive in.
#[test]
fn fork_from_an_unattributed_row_wins_over_a_bare_row_in_either_order() {
    use crate::session::ConversationProvenance;
    let bare = parent_row_with_id("a-bare", "bare", None);
    let unattributed = parent_row_with_id(
        "z-unattributed",
        "unattributed",
        Some(unqualified_parent_binding(ConversationProvenance::Unknown)),
    );
    for parents in [
        vec![bare.clone(), unattributed.clone()],
        vec![unattributed, bare],
    ] {
        assert!(
            resolve_create_fork_seed("parent-uuid", false, &parents).is_ok(),
            "an unattributed row is a forkable parent whatever the bare row's id"
        );
    }
}

/// Resolution reads a qualified row first whatever the load order, so the one
/// unqualified row sharing its id cannot steal the seed.
/// A row whose native identity cannot be resolved names no conversation a fork
/// could name, so the election drops it: the id is present and its binding
/// names the conversation, yet nothing can be forked from that row.
#[test]
fn fork_from_a_parent_whose_agent_cannot_be_resolved_is_dropped() {
    use crate::session::ConversationProvenance;
    let row = parent_row_with_id(
        "wrapper",
        "wrapper",
        Some(unqualified_parent_binding(ConversationProvenance::Unknown)),
    );
    let mut row = row;
    row.tool = "claude".into();
    row.command = "ssh -t host claude".into();
    assert!(
        row.fork_parent_ref().is_err(),
        "a wrapper with no execution contract resolves to no agent"
    );
    assert_eq!(
        resolve_create_fork_seed("parent-uuid", false, &[row]),
        Err((crate::session::ForkDenied::NoParentSession, None))
    );
}

#[test]
fn fork_from_rows_carrying_one_id_resolves_the_qualified_row_in_either_order() {
    let qualified = qualified_parent_binding();
    let unqualified = parent_row(
        "stale",
        Some(unqualified_parent_binding(
            crate::session::ConversationProvenance::Unknown,
        )),
    );
    for parents in [
        vec![
            unqualified.clone(),
            parent_row("qualified", Some(qualified.clone())),
        ],
        vec![
            parent_row("qualified", Some(qualified.clone())),
            unqualified,
        ],
    ] {
        match resolve_create_fork_seed("parent-uuid", false, &parents)
            .expect("the qualified row is the one to fork")
        {
            crate::session::ForkSeed::Terminal { parent, .. } => assert_eq!(*parent, qualified),
            crate::session::ForkSeed::Structured { .. } => panic!("expected Terminal seed"),
        }
    }
}

/// A row a migration left unattributed outranks one a degraded launch left
/// unqualified, so the fork is decided on the row that can carry a
/// conversation and cannot fall to whichever id is lower.
#[test]
fn fork_from_an_unattributed_row_outranks_a_preallocated_one() {
    use crate::session::ConversationProvenance;
    let preallocated = parent_row_with_id(
        "a-pre",
        "pre",
        Some(unqualified_parent_binding(
            ConversationProvenance::Preallocated,
        )),
    );
    let unattributed = parent_row_with_id(
        "b-unattributed",
        "unattributed",
        Some(unqualified_parent_binding(ConversationProvenance::Unknown)),
    );
    for parents in [
        vec![preallocated.clone(), unattributed.clone()],
        vec![unattributed, preallocated],
    ] {
        assert!(
            resolve_create_fork_seed("parent-uuid", false, &parents).is_ok(),
            "the preallocated row carries no conversation, so it cannot outrank an \
             unattributed one however low its id"
        );
    }
}

/// The disagreement scan is a qualified-row question, and it reads the rows
/// before the tie-break elects between them: two qualified rows naming
/// different conversations refuse whichever row the tie-break elects, even
/// when the elected one only takes the seat after arriving.
#[test]
fn fork_from_contradictory_qualified_rows_refuses_whichever_row_wins_the_tie_break() {
    let mut other_agent = qualified_parent_binding();
    other_agent.execution.as_mut().unwrap().agent = "codex".into();
    let low = parent_row_with_id("a-low", "claude", Some(qualified_parent_binding()));
    let high = parent_row_with_id("z-high", "codex", Some(other_agent));
    for (parents, elected) in [(vec![high.clone(), low.clone()], 1), (vec![low, high], 0)] {
        assert_eq!(
            resolve_create_fork_seed("parent-uuid", false, &parents),
            Err((crate::session::ForkDenied::NoParentSession, Some(elected))),
            "a row that only takes the seat by its id is still compared"
        );
    }
}

/// Two qualified rows naming the same conversation agree however they differ
/// in provenance, and a row recording the same id with no binding to compare
/// never makes them ambiguous.
#[test]
fn fork_from_qualified_rows_naming_one_conversation_is_allowed() {
    use crate::session::ConversationProvenance;
    let mut asserted = qualified_parent_binding();
    asserted.provenance = ConversationProvenance::Asserted;
    let observed = qualified_parent_binding();
    for parents in [
        vec![
            parent_row("observed", Some(observed.clone())),
            parent_row("asserted", Some(asserted.clone())),
        ],
        vec![
            parent_row("asserted", Some(asserted)),
            parent_row("observed", Some(observed.clone())),
        ],
    ] {
        assert!(
            resolve_create_fork_seed("parent-uuid", false, &parents).is_ok(),
            "the same key under two provenances is one conversation"
        );
    }
    assert!(
        resolve_create_fork_seed(
            "parent-uuid",
            false,
            &[
                parent_row("first", Some(qualified_parent_binding())),
                parent_row("second", Some(qualified_parent_binding())),
                parent_row("bare", None),
            ]
        )
        .is_ok(),
        "a row with no binding records the same id and must not make the scan ambiguous"
    );
}

#[test]
fn create_body_flags_resolve_worktree_scratch_and_seed_conflicts() {
    // (body extras, uses worktree, scratch+worktree conflict, import+fork conflict)
    let cases = [
        (
            serde_json::json!({ "worktree_enabled": true }),
            true,
            false,
            false,
        ),
        // A legacy branch field opts in, even when empty.
        (
            serde_json::json!({ "worktree_branch": "feat/api" }),
            true,
            false,
            false,
        ),
        (
            serde_json::json!({ "worktree_branch": "" }),
            true,
            false,
            false,
        ),
        (serde_json::json!({}), false, false, false),
        (
            serde_json::json!({ "scratch": true, "worktree_enabled": true }),
            true,
            true,
            false,
        ),
        (
            serde_json::json!({ "import_acp_session_id": "i", "fork_from": "p" }),
            false,
            false,
            true,
        ),
        (
            serde_json::json!({ "import_acp_session_id": "i" }),
            false,
            false,
            false,
        ),
        (serde_json::json!({ "fork_from": "p" }), false, false, false),
        // Whitespace counts as unset.
        (
            serde_json::json!({ "import_acp_session_id": "i", "fork_from": "   " }),
            false,
            false,
            false,
        ),
    ];
    for (extra, worktree, scratch_conflict, seed_conflict) in cases {
        let mut value = serde_json::json!({ "path": "/tmp/p", "tool": "claude" });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let body: CreateSessionBody = serde_json::from_value(value).expect("valid body");
        assert_eq!(create_body_uses_worktree(&body), worktree, "{extra}");
        assert_eq!(
            create_body_combines_scratch_and_worktree(&body),
            scratch_conflict,
            "{extra}"
        );
        assert_eq!(
            create_body_has_conflicting_sources(&body),
            seed_conflict,
            "{extra}"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn create_rejects_a_workspace_without_a_worktree() {
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let (status, json) = post_create(
        &state,
        serde_json::json!({
            "path": project.path().to_string_lossy(),
            "tool": "claude",
            "title": "ws",
            "workspace": true,
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(json["message"], "Workspace mode requires worktree mode");
    assert!(state.instances.read().await.is_empty());
}

/// The bundled agent is no `agents` entry but a Structured create names it; a Terminal one can't run it.
#[tokio::test]
#[serial_test::serial]
async fn create_takes_the_bundled_agent_only_in_structured_view() {
    let _home = crate::session::test_support::isolate_app_dir();
    // A default that would pick Terminal proves the bundled agent keeps Structured for an
    // omitted view instead of taking the configured default.
    crate::session::config::update_config(|config| {
        config.acp.structured_view = crate::session::config::StructuredView::Terminal;
        // Off, so a missing install refuses the create instead of being left to the start.
        config.acp.auto_install_adapters = false;
    })
    .unwrap();
    let project = tempfile::tempdir().unwrap();
    // An installed `aoe-agent` would answer the adapter probe, so hide both PATH and the
    // fixed directories the resolver scans past it.
    let _path = crate::session::test_support::EnvGuard::set(&[("PATH", project.path())]);
    let _fixed_dirs = crate::acp::acp_client::skip_fixed_search_dirs();
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let request = |extra: serde_json::Value| {
        let mut body = serde_json::json!({
            "path": project.path().to_string_lossy(),
            "tool": "aoe-agent",
            "title": "bundled",
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    // No adapter is installed here, so a Structured create gets past the identity check and
    // the view and stops at the adapter refusal; that code is what proves both.
    for extra in [
        serde_json::json!({ "view": "structured" }),
        serde_json::json!({}),
    ] {
        let (status, json) = post_create(&state, request(extra.clone())).await;
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "{extra}: {json}"
        );
        assert_eq!(json["error"], "acp_adapter_missing", "{extra}: {json}");
    }
    let (status, json) =
        post_create(&state, request(serde_json::json!({ "view": "terminal" }))).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{json}");
    assert_eq!(
        json["message"], "aoe-agent runs only in Structured view",
        "{json}"
    );
    assert!(state.instances.read().await.is_empty());
}

/// A configured agent that happens to be named like the bundled one keeps its own commands.
#[tokio::test]
#[serial_test::serial]
async fn create_treats_a_configured_aoe_agent_as_a_tool() {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|config| {
        config
            .session
            .custom_agents
            .insert("aoe-agent".into(), "/bin/true".into());
    })
    .unwrap();
    crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let (status, json) = post_create(
        &state,
        serde_json::json!({
            "path": "", "scratch": true, "tool": "aoe-agent", "view": "terminal",
            "profile": "test", "cli": {},
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{json}");
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == json["id"].as_str().unwrap())
        .cloned()
        .unwrap();
    assert_eq!(row.tool, "aoe-agent");
    assert_eq!(row.command, "/bin/true");
    assert_eq!(row.view, crate::session::View::Terminal);
}

#[test]
fn fork_from_rejects_ambiguous_parent_session_id() {
    let binding = |store: &str| crate::session::ConversationBinding {
        session_id: "shared-parent-id".into(),
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            // The store is half of what a conversation names, so two rows
            // recording this id against different stores record two different
            // conversations: which one a fork would open cannot come from the
            // order the store happened to return them in.
            stores: vec![store.into()],
            configuration: Vec::new(),
            // Nothing was attested by a launch; the field is optional so a
            // legacy row can say so instead of claiming `false`.
            exported_default_store: None,
            cwd: "/tmp/claude-project".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        }),
        provenance: crate::session::ConversationProvenance::Observed,
        transcript_path: None,
    };
    let instance = |binding: crate::session::ConversationBinding| {
        let mut instance = crate::session::Instance::new("parent", "/tmp");
        instance.agent_session_id = Some(binding.session_id.clone());
        instance.agent_session_binding = Some(binding);
        instance
    };

    assert!(matches!(
        resolve_create_fork_seed(
            "shared-parent-id",
            false,
            &[
                instance(binding("/tmp/one-store")),
                instance(binding("/tmp/two-store"))
            ],
        ),
        Err((crate::session::ForkDenied::NoParentSession, Some(_)))
    ));
}

fn create_body_from_json(value: serde_json::Value) -> CreateSessionBody {
    serde_json::from_value(value).expect("valid CreateSessionBody")
}

/// An omitted `view` asks the Daemon for the Agent's configured default; an explicit one is
/// taken as the user's choice.
#[test]
fn a_create_body_without_a_view_leaves_it_to_the_daemon() {
    let implicit = create_body_from_json(serde_json::json!({"path": "/tmp", "tool": "claude"}));
    assert_eq!(implicit.view, None);
    let explicit = create_body_from_json(
        serde_json::json!({"path": "/tmp", "tool": "claude", "view": "structured"}),
    );
    assert_eq!(explicit.view, Some(crate::session::View::Structured));
}

/// The default view is the Agent's own opt-in, then the profile-wide setting, and terminal for
/// an Agent that cannot start Structured view whatever the config says.
#[tokio::test]
#[serial_test::serial]
async fn a_create_that_names_no_view_takes_the_agents_configured_view() -> anyhow::Result<()> {
    use crate::session::config::StructuredView;
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|config| {
        config.acp.structured_view = StructuredView::Terminal;
        config.acp.structured_view_agents = vec!["claude".into(), "not-an-agent".into()];
    })?;
    let project = tempfile::tempdir()?;
    let profile = crate::session::config::effective_profile("");
    let path = project.path();
    assert_eq!(
        default_view_for(&profile, path, "claude", None).await,
        crate::session::View::Structured,
        "the Agent's own opt-in"
    );
    assert_eq!(
        default_view_for(&profile, path, "codex", None).await,
        crate::session::View::Terminal,
        "an Agent left to the profile setting"
    );
    assert_eq!(
        default_view_for(&profile, path, "not-an-agent", None).await,
        crate::session::View::Terminal,
        "an Agent that cannot run Structured view"
    );
    assert_eq!(
        default_view_for(&profile, path, "not-an-agent", Some("claude")).await,
        crate::session::View::Structured,
        "the explicit ACP Agent the Session runs instead of the tool"
    );
    Ok(())
}

/// A defaulted view is a preference, not a request: an Agent whose adapter is not installed
/// still creates a terminal Session, while an explicit Structured choice is refused.
#[tokio::test]
#[serial_test::serial]
async fn a_defaulted_view_opens_terminal_without_an_adapter() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    crate::session::purge_owners::initialize(&app).unwrap();
    crate::tmux::tool_retirement::initialize(&app).unwrap();
    crate::session::config::update_config(|config| {
        config.session.default_tool = Some("fake".into());
        config
            .session
            .custom_agents
            .insert("fake".into(), "/bin/true".into());
        config
            .session
            .agent_acp_cmd
            .insert("fake".into(), "./adapter".into());
        config.acp.structured_view_agents = vec!["fake".into()];
    })
    .unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    state.acp_supervisor.test_insert_worker("occupant").await;
    support::refresh_canonical_metadata_for_test(&state).await;
    let (status, created) = post_create(
        &state,
        serde_json::json!({
            "path": "", "scratch": true, "tool": "fake", "profile": "test", "cli": {},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    // The warning proves the default resolved Structured and fell back, not that the config
    // never named this Agent.
    let warnings = created["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .unwrap_or_default()
            .contains("using terminal view")),
        "{created}"
    );
    let id = created["id"].as_str().unwrap();
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .unwrap();
    assert_eq!(row.view, crate::session::View::Terminal);
    assert_eq!(row.status, crate::session::Status::Stopped);
}

/// A fork names its own view. An omitted view on one stays terminal rather than taking the
/// Agent's configured default, so the fork checks judge the same request as before.
#[tokio::test]
#[serial_test::serial]
async fn a_fork_that_names_no_view_stays_terminal() {
    use crate::session::config::StructuredView;
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|config| {
        config.acp.structured_view = StructuredView::Structured;
    })
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let fork = create_body_from_json(serde_json::json!({
        "path": "/tmp/p", "tool": "claude", "fork_from": "parent-id",
    }));
    assert_eq!(
        resolve_omitted_view(&fork, &profile).await,
        crate::session::View::Terminal
    );
    let plain = create_body_from_json(serde_json::json!({"path": "/tmp/p", "tool": "claude"}));
    assert_eq!(
        resolve_omitted_view(&plain, &profile).await,
        crate::session::View::Structured,
        "a plain create still takes the profile's default"
    );
}

#[test]
fn create_sources_are_mutually_exclusive() {
    for (import, raw_fork, row_fork, conflicts) in [
        (Some("import"), Some("parent"), None, true),
        (Some("import"), None, Some("row"), true),
        (None, Some("parent"), Some("row"), true),
        (None, None, Some("row"), false),
        (Some("import"), Some(" "), Some(" "), false),
    ] {
        let body = create_body_from_json(serde_json::json!({
            "path": "/tmp/p", "tool": "claude", "import_acp_session_id": import,
            "fork_from": raw_fork, "fork_session_id": row_fork,
        }));
        assert_eq!(create_body_has_conflicting_sources(&body), conflicts);
    }
}

#[test]
fn trash_body_default_keeps_kill_pane_true() {
    // #2523: a no-body trash request resolves through `unwrap_or_default()`,
    // and the derived `Default` would leave the pane running, so the hand impl
    // must match the serde field default.
    assert!(TrashSessionBody::default().kill_pane);

    // An empty JSON object goes through serde, which honors the field
    // default helper.
    let from_empty: TrashSessionBody = serde_json::from_str("{}").unwrap();
    assert!(from_empty.kill_pane);

    // An explicit `false` is still respected.
    let explicit: TrashSessionBody = serde_json::from_str(r#"{"kill_pane": false}"#).unwrap();
    assert!(!explicit.kill_pane);
}

// Regression for #2363: a multi-repo workspace session carries
// `workspace_info` and no `worktree_info`, so the DTO must report
// `has_cleanable_worktree: true` for the delete dialog's checkbox while keeping
// `has_managed_worktree: false` so worktree-only actions stay hidden.
#[test]
fn session_response_from_instance_reports_managed_worktree_for_workspace_session() {
    let mut inst = make_test_instance();
    inst.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "feature/abc".to_string(),
        workspace_dir: "/tmp/ws".to_string(),
        repos: vec![crate::session::WorkspaceRepo {
            name: "repo-a".to_string(),
            source_path: "/tmp/src/repo-a".to_string(),
            branch: "feature/abc".to_string(),
            worktree_path: "/tmp/ws/repo-a".to_string(),
            main_repo_path: "/tmp/src/repo-a".to_string(),
            managed_by_aoe: true,
            branch_preexisting: false,
            base_branch: None,
            base_branch_override: None,
            diff_base_generation: 0,
        }],
        created_at: crate::time::Timestamp::now(),
        cleanup_on_delete: true,
    });

    let resp = session_response_from_instance(&inst);
    assert!(
        resp.has_cleanable_worktree,
        "workspace session must report a cleanable worktree so the delete checkbox shows"
    );
    assert!(
        !resp.has_managed_worktree,
        "workspace session must NOT report a single-repo managed worktree (keeps Edit-workdir hidden)"
    );
}

// The agent picker hides host-only agents wherever the Daemon refuses them:
// any worktree or workspace, managed or not.
#[test]
fn session_response_from_instance_reports_has_worktree_for_unmanaged_worktree_and_workspace() {
    let plain = make_test_instance();
    assert!(!session_response_from_instance(&plain).has_worktree);

    let mut unmanaged = make_test_instance();
    unmanaged.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature/abc".to_string(),
        main_repo_path: "/tmp/src/repo".to_string(),
        managed_by_aoe: false,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    let resp = session_response_from_instance(&unmanaged);
    assert!(resp.has_worktree);
    assert!(!resp.has_managed_worktree);

    let mut workspace = make_test_instance();
    workspace.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "feature/abc".to_string(),
        workspace_dir: "/tmp/ws".to_string(),
        repos: vec![],
        created_at: crate::time::Timestamp::now(),
        cleanup_on_delete: true,
    });
    assert!(session_response_from_instance(&workspace).has_worktree);
}

#[test]
#[serial_test::serial(hook_base)]
fn session_response_from_instance_surfaces_hook_urgent_flag() {
    // #1640: the web needs-you count reads `Instance::is_urgent()` from the wire.
    // Write the hook-side attention.json the agent would emit and confirm it
    // round-trips, then that a session with no hook file reports urgent: false.
    let (_g, _, _tmp_base) = crate::hooks::test_support::BaseGuard::ready();
    let inst = make_test_instance();
    let dir = crate::hooks::ensure_instance_dir_path(&inst.id)
        .expect("guard must create instance subdir");
    std::fs::write(
        dir.join("attention.json"),
        r#"{"urgent":true,"urgent_reason":"needs input"}"#,
    )
    .unwrap();

    let urgent_resp = session_response_from_instance(&inst);
    assert!(urgent_resp.urgent, "hook-flagged session must be urgent");

    crate::hooks::cleanup_hook_status_dir(&inst.id);
    let plain_resp = session_response_from_instance(&inst);
    assert!(
        !plain_resp.urgent,
        "session with no hook file must not be urgent"
    );
}

#[tokio::test]
async fn create_hook_failure_details_are_local_owner_only() {
    let error = anyhow::Error::new(CreateHookFailed::new(
        anyhow::anyhow!("command exited with status 1"),
        Some("Defined in /tmp/project/.agent-of-empires.yml"),
        true,
    ));
    assert!(local_create_hook_error_response(&error, false).is_none());

    let response = local_create_hook_error_response(&error, true).expect("local response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers().get(crate::daemon::ERROR_CODE_HEADER),
        Some(&axum::http::HeaderValue::from_static("create_hook_failed"))
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        body,
        "on_create hook failed: command exited with status 1\nDefined in /tmp/project/.agent-of-empires.yml"
    );
}

#[test]
#[serial_test::serial]
fn public_create_session_error_forwards_typed_causes_as_fixed_templates() {
    use crate::containers::error::DockerError;
    use crate::session::builder::BuildRefusal;
    const SECRET: &str = "ghp_sekrit";
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| {
        c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Podman
    })
    .unwrap();
    // A real hook failure whose output carries a secret and a path.
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("out.txt"),
        format!("token {SECRET} in /home/alice/.ssh"),
    )
    .unwrap();
    let hook = |cmd: &str| {
        crate::session::config::repo_config::execute_hooks(&[cmd.to_string()], project.path(), &[])
            .unwrap_err()
    };
    let generic = ("create_failed", "Failed to create session".to_string());
    let rows: Vec<(&str, anyhow::Error, (&str, String))> = vec![
        (
            "repo hook exit code",
            anyhow::Error::new(CreateHookFailed::new(
                hook("cat out.txt; cat out.txt >&2; exit 3"),
                Some("Defined in .agent-of-empires.yml"),
                true,
            )),
            (
                "hook_failed",
                "The Repo hook `cat out.txt; cat out.txt >&2; exit 3` exited with code 3.".into(),
            ),
        ),
        (
            "repo hook under context",
            anyhow::Error::new(CreateHookFailed::new(hook("exit 7"), None, true))
                .context("create failed"),
            (
                "hook_failed",
                "The Repo hook `exit 7` exited with code 7.".into(),
            ),
        ),
        (
            "global or profile hook",
            anyhow::Error::new(CreateHookFailed::new(
                hook(&format!("echo {SECRET}; exit 5")),
                Some("Defined in config.toml"),
                false,
            )),
            (
                "hook_failed",
                "An on_create hook exited with code 5.".into(),
            ),
        ),
        (
            "hook outside the create path",
            hook(&format!("echo {SECRET}; exit 6")),
            (
                "hook_failed",
                "An on_create hook exited with code 6.".into(),
            ),
        ),
        (
            "runtime not installed",
            BuildRefusal::RuntimeNotInstalled.into(),
            (
                "sandbox_unavailable",
                "Podman isn't installed where the Daemon runs, so the Sandbox can't start.".into(),
            ),
        ),
        (
            "runtime down at the pre-check",
            BuildRefusal::RuntimeNotRunning.into(),
            (
                "sandbox_unavailable",
                "Podman isn't running, so the Sandbox can't start. Start Podman, then try again."
                    .into(),
            ),
        ),
        (
            "runtime down while starting the container",
            anyhow::Error::from(DockerError::DaemonNotRunning).context("ensure container"),
            (
                "sandbox_unavailable",
                "Podman isn't running, so the Sandbox can't start. Start Podman, then try again."
                    .into(),
            ),
        ),
        (
            "runtime missing while starting the container",
            DockerError::NotInstalled.into(),
            (
                "sandbox_unavailable",
                "Podman isn't installed where the Daemon runs, so the Sandbox can't start.".into(),
            ),
        ),
        (
            "runtime permission",
            DockerError::PermissionDenied.into(),
            (
                "sandbox_unavailable",
                "The Daemon's user isn't allowed to use Podman, so the Sandbox can't start.".into(),
            ),
        ),
        (
            "image pull",
            anyhow::Error::from(DockerError::ImagePullFailed {
                runtime: "Podman",
                image: "ghcr.io/acme/sandbox:1".into(),
                detail: format!("denied: token {SECRET} at /root/.docker/config.json"),
                reason: crate::containers::image_pull::PullFailureReason::Other,
            })
            .context("ensure image"),
            (
                "sandbox_image_pull_failed",
                "Couldn't pull the Sandbox image ghcr.io/acme/sandbox:1.".into(),
            ),
        ),
        // Both automatic tags failed: both are named, the runtime's output still is not.
        (
            "both automatic tags",
            crate::containers::sandbox_image::AutomaticImagesUnavailable {
                exact: "ghcr.io/acme/sandbox:1.19.0".into(),
                minor: "ghcr.io/acme/sandbox:1.19".into(),
                source: DockerError::ImagePullFailed {
                    runtime: "Podman",
                    image: "ghcr.io/acme/sandbox:1.19.0".into(),
                    detail: format!("denied: token {SECRET} at /root/.docker/config.json"),
                    reason: crate::containers::image_pull::PullFailureReason::Other,
                },
            }
            .into(),
            (
                "sandbox_image_pull_failed",
                "Couldn't pull the Sandbox image ghcr.io/acme/sandbox:1.19.0 or its minor tag \
                 ghcr.io/acme/sandbox:1.19."
                    .into(),
            ),
        ),
        (
            "both automatic tags, not found",
            crate::containers::sandbox_image::AutomaticImagesUnavailable {
                exact: "ghcr.io/acme/sandbox:1.19.0".into(),
                minor: "ghcr.io/acme/sandbox:1.19".into(),
                source: DockerError::ImageNotFound(format!("img {SECRET}")),
            }
            .into(),
            (
                "sandbox_image_pull_failed",
                "Couldn't pull the Sandbox image ghcr.io/acme/sandbox:1.19.0 or its minor tag \
                 ghcr.io/acme/sandbox:1.19."
                    .into(),
            ),
        ),
        (
            "latest image pull",
            anyhow::Error::new(crate::server::session_spawn::ImageUpdateFailed {
                image: "ghcr.io/acme/sandbox:1".into(),
                detail: format!("denied: token {SECRET} at /root/.docker/config.json"),
                failure: crate::server::session_spawn::UpdateFailure::Pull(
                    crate::containers::image_pull::PullFailureReason::Auth,
                ),
            }),
            (
                "sandbox_image_update_failed",
                "Couldn't download the sandbox image: the registry needs you to sign in.".into(),
            ),
        ),
        (
            "latest image pull cancelled for everyone",
            anyhow::Error::new(crate::server::session_spawn::ImageUpdateFailed {
                image: "ghcr.io/acme/sandbox:1".into(),
                detail: String::new(),
                failure: crate::server::session_spawn::UpdateFailure::Cancelled,
            }),
            (
                "sandbox_image_update_failed",
                "Couldn't pull the latest Sandbox image ghcr.io/acme/sandbox:1: the update was cancelled."
                    .into(),
            ),
        ),
        (
            "missing image pull cancelled for everyone",
            anyhow::Error::from(DockerError::PullCancelled("ghcr.io/acme/sandbox:1".into()))
                .context("ensure image"),
            (
                "sandbox_image_pull_failed",
                "Couldn't pull the Sandbox image ghcr.io/acme/sandbox:1: the pull was cancelled."
                    .into(),
            ),
        ),
        (
            "working dir missing",
            BuildRefusal::WorkingDirMissing("/home/alice/secret-project".into()).into(),
            (
                "working_dir_missing",
                "The Working directory doesn't exist where the Daemon runs.".into(),
            ),
        ),
        // The git whitelist is unchanged.
        (
            "git: worktree exists",
            GitError::WorktreeAlreadyExists(std::path::PathBuf::from("/tmp/repo-worktrees/foo"))
                .into(),
            (
                "create_failed",
                "Worktree already exists at /tmp/repo-worktrees/foo".into(),
            ),
        ),
        (
            "git: branch in use",
            GitError::BranchAlreadyCheckedOut("feature/foo".into()).into(),
            (
                "create_failed",
                "Branch 'feature/foo' is already in use by another worktree".into(),
            ),
        ),
        (
            "git: under context",
            anyhow::Error::from(GitError::BranchNotFound("nope".into()))
                .context("while creating worktree"),
            ("branch_not_found", "Branch 'nope' not found".into()),
        ),
        (
            "git: worktree path template",
            GitError::InvalidTemplate("environment variable `X` is unset or empty".into()).into(),
            (
                "create_failed",
                "Invalid worktree path template: environment variable `X` is unset or empty".into(),
            ),
        ),
        // Raw git stderr (even already-sanitized) must not reach the client.
        (
            "git: command output",
            GitError::WorktreeCommandFailed(format!(
                "fatal: unable to access 'https://{SECRET}@host'"
            ))
            .into(),
            generic.clone(),
        ),
        (
            "git: clone credentials",
            GitError::CloneFailed(format!("https://alice:{SECRET}@host/repo.git")).into(),
            generic.clone(),
        ),
        (
            "untyped",
            anyhow::anyhow!("something internal at /home/user/.config/{SECRET}"),
            generic.clone(),
        ),
        // An image inspect miss is not a pull failure.
        (
            "image not found",
            DockerError::ImageNotFound(format!("img {SECRET}")).into(),
            generic.clone(),
        ),
    ];
    for (label, error, expected) in rows {
        let got = public_create_session_error(&error);
        assert!(!got.1.contains(SECRET), "{label}: leaked into {got:?}");
        assert!(
            !got.1.contains("/home/alice"),
            "{label}: leaked a path into {got:?}"
        );
        assert!(
            !got.1.contains("Docker"),
            "{label}: named Docker, not Podman: {got:?}"
        );
        assert_eq!(got, expected, "{label}");
    }

    // Direct responses and replayed failures share the same message cap.
    for (long, code) in [
        (
            anyhow::Error::from(DockerError::ImagePullFailed {
                runtime: "Docker",
                image: "x".repeat(2000),
                detail: String::new(),
                reason: crate::containers::image_pull::PullFailureReason::Other,
            }),
            "sandbox_image_pull_failed",
        ),
        (
            anyhow::Error::from(
                crate::session::builder::structured::StructuredChoiceError::AdapterMissing(
                    "x".repeat(2000),
                ),
            ),
            "acp_adapter_missing",
        ),
    ] {
        let failure = create_failure(
            &long,
            crate::server::create_progress::CreateStage::StartingContainer,
            "ref",
        )
        .unwrap();
        assert_eq!(failure.code, code);
        assert_eq!(failure.message.chars().count(), 1024);
        let registry = crate::server::create_progress::CreateProgressRegistry::default();
        registry.record_failure("long", failure.clone());
        assert_eq!(registry.recent_failure("long").unwrap(), failure);
    }
}

#[test]

fn session_response_dormant_reflects_shown_dormant() {
    let mut inst = make_test_instance();

    // Live idle: not dormant.
    inst.status = Status::Idle;
    assert!(!session_response_from_instance(&inst).dormant);

    // Idle-reaped (marker set, status left Idle): dormant.
    inst.mark_idle_dormant();
    assert!(session_response_from_instance(&inst).dormant);

    // A deliberate stop keeps the neutral Stopped dot rather than dormant (#2250).
    inst.status = Status::Stopped;
    assert!(!session_response_from_instance(&inst).dormant);
}

#[test]

fn resolve_diff_base_prefers_override_then_worktree_then_config_then_auto() {
    let tmp = tempfile::tempdir().unwrap();
    // Override wins over everything.
    assert_eq!(
        resolve_diff_base(Some("release-1.2"), None, Some("develop"), tmp.path()),
        "release-1.2"
    );
    // Worktree base wins after override; whitespace override falls through.
    assert_eq!(
        resolve_diff_base(
            Some("   "),
            Some("worktree-base"),
            Some("develop"),
            tmp.path()
        ),
        "worktree-base"
    );
    // Config wins when no override and no worktree base.
    assert_eq!(
        resolve_diff_base(None, None, Some("develop"), tmp.path()),
        "develop"
    );
    // Auto-detect when nothing is set: the tmp dir is not a repo, so
    // `get_default_base_ref` errors and falls back to "main".
    assert_eq!(resolve_diff_base(None, None, None, tmp.path()), "main");
}

/// Each workspace member carries its own override and recorded base, and
/// the session-level `base_branch_override` does not leak into any of
/// them. That leak is what made a multi-repo diff compare every repo
/// against one ref. See #3329.
#[test]
fn diff_repos_of_scopes_bases_per_workspace_repo() {
    fn repo(name: &str, base: Option<&str>, over: Option<&str>) -> crate::session::WorkspaceRepo {
        crate::session::WorkspaceRepo {
            name: name.to_string(),
            source_path: format!("/src/{name}"),
            branch: "feature/x".to_string(),
            worktree_path: format!("/ws/{name}"),
            main_repo_path: format!("/src/{name}"),
            managed_by_aoe: true,
            branch_preexisting: false,
            base_branch: base.map(str::to_string),
            base_branch_override: over.map(str::to_string),
            diff_base_generation: 0,
        }
    }

    let mut inst = make_test_instance();
    inst.base_branch_override = Some("session-wide".to_string());
    inst.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "feature/x".to_string(),
        workspace_dir: "/ws".to_string(),
        repos: vec![
            repo("api", Some("develop"), None),
            repo("web", Some("develop"), Some("epic/checkout")),
            repo("infra", None, None),
        ],
        created_at: crate::time::Timestamp::now(),
        cleanup_on_delete: true,
    });

    let repos = diff_repos_of(&inst);
    let seen: Vec<_> = repos
        .iter()
        .map(|r| {
            (
                r.name.as_deref(),
                r.base_override.as_deref(),
                r.recorded_base.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        vec![
            (Some("api"), None, Some("develop")),
            (Some("web"), Some("epic/checkout"), Some("develop")),
            (Some("infra"), None, None),
        ],
        "workspace members must not inherit the session-level override"
    );

    // A single-repo session is the other shape: one unnamed entry whose
    // override IS the session-level field.
    let mut single = make_test_instance();
    single.base_branch_override = Some("upstream/main".to_string());
    single.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature/x".to_string(),
        main_repo_path: "/src/only".to_string(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: Some("develop".to_string()),
    });
    let repos = diff_repos_of(&single);
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].name, None);
    assert_eq!(repos[0].base_override.as_deref(), Some("upstream/main"));
    assert_eq!(repos[0].recorded_base.as_deref(), Some("develop"));
}

/// #4574: a Working directory that is not itself a Repository gets a typed
/// flag instead of a warning and a fake `main` base; every other path keeps
/// today's response.
#[tokio::test]
#[serial_test::serial]
async fn session_diff_files_flags_a_working_directory_outside_any_repository() {
    use axum::body::to_bytes;
    use axum::extract::Path as AxumPath;

    let _guard = crate::session::test_support::isolate_app_dir();
    let plain = tempfile::tempdir().unwrap();
    let (repo, _repo) = crate::git::test_support::init_repo();
    let subdir = repo.path().join("pkg");
    std::fs::create_dir(&subdir).unwrap();
    let broken_worktree = plain.path().join("broken-worktree");
    std::fs::create_dir(&broken_worktree).unwrap();
    std::fs::write(
        broken_worktree.join(".git"),
        "gitdir: /nonexistent/repo/.git/worktrees/w\n",
    )
    .unwrap();
    let (unreadable, _unreadable_repo) = crate::git::test_support::init_repo();
    let unreadable_git = unreadable.path().join(".git");
    let set_mode = |mode| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&unreadable_git, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let cases = [
        // (label, Working directory, outside a Repository)
        ("plain dir", plain.path().to_path_buf(), true),
        // The diff never searches parents, so it cannot diff a subdirectory.
        ("subdir of a repository", subdir, true),
        ("repository root", repo.path().to_path_buf(), false),
        ("missing dir", plain.path().join("gone"), false),
        // Git metadata that exists but cannot be opened is not evidence of no Repository.
        (
            "linked worktree with a missing gitdir",
            broken_worktree,
            false,
        ),
        ("unreadable .git", unreadable.path().to_path_buf(), false),
    ];
    let instances: Vec<Instance> = cases
        .iter()
        .map(|(label, path, _)| Instance::new(label, path.to_str().unwrap()))
        .collect();
    let state = crate::server::test_support::build_test_app_state(instances.clone());

    for ((label, path, outside), inst) in cases.iter().zip(&instances) {
        let resp = session_diff_files(
            State(state.clone()),
            AxumPath(inst.id.clone()),
            axum::extract::Query(DiffFilesQuery::default()),
        )
        .await
        .into_response();
        let body = to_bytes(resp.into_body(), 1 << 16).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let base = &body["per_repo_bases"][0];
        if *outside {
            assert_eq!(base["outside_repository"], true, "{label}");
            assert!(base.get("base_branch").is_none(), "{label}: no fake base");
            assert!(body.get("warning").is_none(), "{label}");
        } else {
            assert!(base.get("outside_repository").is_none(), "{label}");
            let base_branch = base["base_branch"].as_str().expect(label);
            assert_eq!(
                body["warning"].as_str().map(str::to_string),
                crate::git::diff::check_merge_base_status(path, base_branch),
                "{label}: warning unchanged"
            );
        }
    }
    set_mode(0o755);
}

/// #4574: the Web dashboard skips Diff auto-open for a Session outside any
/// Repository. Worktree and workspace Sessions are Repositories by
/// construction, and a path this host cannot see is never claimed as outside.
#[test]
fn session_response_flags_a_working_directory_outside_any_repository() {
    let plain = tempfile::tempdir().unwrap();
    let plain_path = plain.path().to_str().unwrap();
    let (repo, _repo) = crate::git::test_support::init_repo();
    let missing = plain.path().join("gone");

    let mut in_worktree = Instance::new("t", plain_path);
    in_worktree.worktree_info = Some(worktree("feature/x", "/src/only", None));
    let mut in_workspace = Instance::new("t", plain_path);
    in_workspace.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "feature/x".to_string(),
        workspace_dir: plain_path.to_string(),
        repos: Vec::new(),
        created_at: crate::time::Timestamp::now(),
        cleanup_on_delete: true,
    });

    let cases = [
        ("plain dir", Instance::new("t", plain_path), true),
        (
            "repository root",
            Instance::new("t", repo.path().to_str().unwrap()),
            false,
        ),
        (
            "missing dir",
            Instance::new("t", missing.to_str().unwrap()),
            false,
        ),
        ("worktree session", in_worktree, false),
        ("workspace session", in_workspace, false),
    ];
    for (label, inst, outside) in cases {
        assert_eq!(
            session_response_from_instance(&inst).outside_repository,
            outside,
            "{label}"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn diff_base_patch_is_conditional_on_the_generation_shared_with_post() -> anyhow::Result<()> {
    use crate::daemon::{ApiErrorCode, SetBaseRefusal, RUNTIME_EPOCH_HEADER};
    use tower::ServiceExt;

    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let mut row = Instance::new("diff base", "/tmp/diff-base");
    row.source_profile = "receipt".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state_with_policy(
        vec![row.clone()],
        vec!["localhost".into()],
        Vec::new(),
        None,
    );
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    let moved = Storage::new("moved-receipt", state.file_watch.clone())?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let snapshot = state.runtime.publish(&state).await?;
    let epoch = &snapshot.value.cursor.epoch;
    let app = crate::server::test_support::build_router_for_test(state);
    let request = |method: &str, path: String, body: serde_json::Value| {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(RUNTIME_EPOCH_HEADER, epoch)
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ))
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap() }
    };
    let patch = |id: String, base: Option<&str>, expected: Option<u64>| {
        request(
            "PATCH",
            format!("/api/sessions/{id}/diff-base"),
            serde_json::json!({"base_branch": base, "expected_generation": expected}),
        )
    };
    let post = |base: Option<&str>, expected: u64| {
        request(
            "POST",
            format!("/api/sessions/{id}/diff-base"),
            serde_json::json!({
                "profile": "receipt", "identifier": id, "selected_repo": null,
                "base_branch": base, "expected_generation": expected,
            }),
        )
    };
    let stored = || -> anyhow::Result<(Option<String>, u64)> {
        let rows = storage.load()?;
        Ok((
            rows[0].base_branch_override.clone(),
            rows[0].diff_base_generation,
        ))
    };

    let response = patch(id.clone(), Some("main"), None).await;
    let response = assert_response_status(response, StatusCode::OK, "unconditional").await;
    drop(response);
    assert_eq!(stored()?, (Some("main".into()), 1));

    let response = patch(id.clone(), Some("develop"), Some(1)).await;
    let response = assert_response_status(response, StatusCode::OK, "matching token").await;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(body["diff_base_generation"], 2);
    assert_eq!(stored()?, (Some("develop".into()), 2));

    let before = std::fs::read(storage.sessions_path())?;
    let stale_post = post(None, 1).await;
    assert_eq!(stale_post.status(), StatusCode::CONFLICT);
    assert_eq!(
        stale_post.headers()[crate::daemon::ERROR_CODE_HEADER],
        ApiErrorCode::DiffBaseSuperseded.as_str()
    );
    let refusal = axum::body::to_bytes(stale_post.into_body(), 8192).await?;
    assert_eq!(
        serde_json::from_slice::<SetBaseRefusal>(&refusal)?,
        SetBaseRefusal::GenerationMismatch {
            expected: 1,
            actual: 2
        }
    );
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(post(None, 2).await.status(), StatusCode::OK);
    let before = std::fs::read(storage.sessions_path())?;
    let response = patch(id.clone(), Some("release"), Some(2)).await;
    let response = assert_response_status(response, StatusCode::CONFLICT, "stale token").await;
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::DiffBaseSuperseded.as_str()
    );
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(stored()?, (None, 3));

    // Two writers holding the same token: exactly one wins.
    let (a, b) = tokio::join!(
        patch(id.clone(), Some("a"), Some(3)),
        patch(id.clone(), Some("b"), Some(3))
    );
    let mut statuses = [a.status(), b.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    assert_eq!(stored()?.1, 4);

    let response = patch("missing".into(), Some("x"), None).await;
    assert_response_status(response, StatusCode::NOT_FOUND, "missing session").await;

    let response = request(
        "PATCH",
        format!("/api/sessions/{id}"),
        serde_json::json!({"profile": "moved-receipt"}),
    )
    .await;
    assert_response_status(response, StatusCode::OK, "profile move").await;
    assert!(storage.load()?.is_empty());
    assert_eq!(moved.load()?[0].id, id);
    let before = std::fs::read(moved.sessions_path())?;
    for base in [None, Some("HEAD")] {
        let response = post(base, 4).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            ApiErrorCode::DiffBaseSuperseded.as_str()
        );
        let refusal = axum::body::to_bytes(response.into_body(), 8192).await?;
        assert_eq!(
            serde_json::from_slice::<SetBaseRefusal>(&refusal)?,
            SetBaseRefusal::TargetChanged
        );
    }
    assert_eq!(std::fs::read(moved.sessions_path())?, before);
    moved.update(|rows, _| {
        rows[0].trash();
        Ok(())
    })?;
    let before = std::fs::read(moved.sessions_path())?;
    let response = patch(id.clone(), Some("x"), None).await;
    let response = assert_response_status(response, StatusCode::CONFLICT, "trashed").await;
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::SessionTrashed.as_str()
    );
    assert_eq!(std::fs::read(moved.sessions_path())?, before);
    Ok(())
}

/// An expired snooze stays on disk for the next mutation to rewrite, but the
/// wire value is gated on `is_snoozed()` so the web never renders "snoozed 0m".
#[test]
fn session_response_gates_snoozed_until_on_active_snooze() {
    let mut inst = make_test_instance();

    // Not snoozed -> field omitted.
    let resp = session_response_from_instance(&inst);
    assert!(resp.snoozed_until.is_none());

    // Active snooze -> field surfaced.
    inst.snooze(30);
    let resp = session_response_from_instance(&inst);
    assert!(resp.snoozed_until.is_some());

    // Expired snooze -> stays on disk for the next mutation to rewrite,
    // but the API gates on `is_snoozed()` so the wire value is None.
    // This prevents the web from rendering "snoozed 0m" on rows that
    // have already woken on the server.
    inst.snoozed_until = Some(crate::time::Timestamp::now() - crate::time::Duration::seconds(1));
    let resp = session_response_from_instance(&inst);
    assert!(
        resp.snoozed_until.is_none(),
        "expired snooze must be filtered out on the wire even though the persisted field stays set"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn rename_session_distinguishes_cwd_stable_title_and_branch_changes() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    let paths = tempfile::tempdir().unwrap();
    let title_path = paths.path().join("my-session");
    let branch_path = paths.path().join("branch-only");
    let title_id = "rename-title-only".to_string();
    let branch_id = "rename-branch-only".to_string();

    let mut title_only = Instance::new(
        "Original title",
        title_path.to_str().expect("UTF-8 temp path"),
    );
    title_only.id = title_id.clone();
    title_only.status = Status::Running;
    title_only.view = crate::session::View::Structured;
    title_only.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "my-session".to_string(),
        main_repo_path: paths
            .path()
            .join("missing-repo")
            .to_string_lossy()
            .into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });

    let mut branch_only = Instance::new(
        "Branch Only",
        branch_path.to_str().expect("UTF-8 temp path"),
    );
    branch_only.id = branch_id.clone();
    branch_only.status = Status::Running;
    branch_only.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "existing-branch".to_string(),
        main_repo_path: paths
            .path()
            .join("missing-repo")
            .to_string_lossy()
            .into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });

    let (_storage, state) = build_rename_test_state(
        vec![title_only.clone(), branch_only.clone()],
        vec![title_only, branch_only],
    );
    state.acp_supervisor.test_insert_worker(&title_id).await;

    // The title changes, but its slug already matches both the cwd leaf
    // and branch. Even with the branch toggle armed, this is title-only.
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let title_response = rename_session(
        State(state.clone()),
        Path(title_id.clone()),
        Ok(Json(RenameSessionBody {
            title: Some("My Session!".to_string()),
            group: None,
            profile: None,
            rename_branch: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(title_response.status(), StatusCode::OK);
    let title_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(title_response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(title_json["tie_workdir_to_name"], true);
    assert!(
        state.acp_supervisor.is_running(&title_id).await,
        "a cwd-stable title-only rename must not stop the structured worker"
    );

    {
        let instances = state.instances.read().await;
        let renamed = instances.iter().find(|inst| inst.id == title_id).unwrap();
        assert_eq!(renamed.title, "My Session!");
        assert_eq!(renamed.project_path, title_path.to_str().unwrap());
        assert_eq!(
            renamed.worktree_info.as_ref().map(|wt| wt.branch.as_str()),
            Some("my-session")
        );
    }

    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let branch_response = rename_session(
        State(state.clone()),
        Path(branch_id.clone()),
        Ok(Json(RenameSessionBody {
            title: Some("Branch Only".to_string()),
            group: None,
            profile: None,
            rename_branch: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(branch_response.status(), StatusCode::CONFLICT);
    let branch_json: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(branch_response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(branch_json["error"], "session_running");

    let instances = state.instances.read().await;
    let rejected = instances.iter().find(|inst| inst.id == branch_id).unwrap();
    assert_eq!(rejected.title, "Branch Only");
    assert_eq!(rejected.project_path, branch_path.to_str().unwrap());
    assert_eq!(
        rejected.worktree_info.as_ref().map(|wt| wt.branch.as_str()),
        Some("existing-branch"),
        "the active branch-only request must be rejected before git mutation"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn set_worktree_name_refuses_busy_pane_despite_idle_cache() -> anyhow::Result<()> {
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    const PROFILE: &str = "worktree-edit-profile";
    const AGENT: &str = "worktree-edit-agent";
    let home = crate::session::test_support::isolate_app_dir();
    let _socket = crate::session::test_support::EnvGuard::unset(&["TMUX", "TMUX_PANE"])
        .and_set("AOE_TMUX_SOCKET", home.path().join("tmux.sock"));
    let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
    let config = crate::session::config::profile_config::get_profile_config_path(PROFILE)?;
    let profile_config = |tied| {
        format!(
            "[session]\ntie_workdir_to_name = {tied}\n\
             [[agents.{AGENT}.status_rules]]\nstatus = \"running\"\ncontains = \"agent-busy\"\n"
        )
    };
    std::fs::write(&config, profile_config(false))?;
    let paths = tempfile::tempdir()?;
    let source = paths.path().join("old-leaf");
    std::fs::create_dir(&source)?;
    let mut row = Instance::new("Busy", source.to_str().unwrap());
    row.tool = AGENT.into();
    row.source_profile = PROFILE.into();
    row.status = Status::Idle;
    row.worktree_info = Some(worktree(
        "old-leaf",
        paths.path().join("missing-repo").to_string_lossy(),
        None,
    ));
    let storage = Storage::new_unwatched(PROFILE)?;
    storage.update(|rows, _| {
        rows.push(row.clone());
        Ok(())
    })?;
    let id = row.id.clone();
    let name = crate::tmux::Session::generate_name(&id, &row.title);
    let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
    let mut args = [
        "new-session",
        "-d",
        "-s",
        &name,
        "printf 'agent-busy\\n'; sleep 300",
    ]
    .map(str::to_owned)
    .to_vec();
    crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
    let output = crate::tmux::tmux_command().args(args).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let captured = crate::tmux::tmux_command()
            .args(["capture-pane", "-p", "-t", &format!("={name}:^.0")])
            .output()?;
        if String::from_utf8_lossy(&captured.stdout).contains("agent-busy") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "pane never painted");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let edit = |expected_profile: &str| {
        set_worktree_name(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SetWorktreeNameBody {
                name: "new-leaf".into(),
                rename_branch: false,
                expected_profile: Some(expected_profile.into()),
            })),
        )
    };
    let before = std::fs::read(storage.sessions_path())?;
    for (profile, tied, missing, code) in [
        (
            "default",
            false,
            false,
            crate::daemon::ApiErrorCode::ProfileMismatch,
        ),
        (
            PROFILE,
            false,
            false,
            crate::daemon::ApiErrorCode::SessionRunning,
        ),
        (
            PROFILE,
            true,
            false,
            crate::daemon::ApiErrorCode::WorktreeTied,
        ),
        (
            PROFILE,
            false,
            true,
            crate::daemon::ApiErrorCode::SessionRunning,
        ),
        (
            PROFILE,
            true,
            true,
            crate::daemon::ApiErrorCode::WorktreeTied,
        ),
    ] {
        std::fs::write(&config, profile_config(tied))?;
        if missing && source.is_dir() {
            std::fs::remove_dir(&source)?;
        }
        let response = edit(profile).await.into_response();
        let status = response.status();
        let (parts, body) = response.into_parts();
        let body = axum::body::to_bytes(body, 4096).await?;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            parts.headers[crate::daemon::ERROR_CODE_HEADER],
            code.as_str()
        );
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        assert_eq!(source.is_dir(), !missing);
        assert!(!paths.path().join("new-leaf").exists());
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn worktree_edits_quiesce_structured_worker_only_when_its_cwd_moves() {
    {
        // Invariant #2260: a live structured worker is pinned to its cwd, so a
        // tied rename that MOVES the worktree must stop the worker first, while one
        // that leaves the cwd in place must not interrupt it. The quiesce runs
        // before the git edit, so the assertion holds even though the edit then
        // fails on a fixture with no real worktree to move.
        let _app_dir = crate::session::test_support::isolate_app_dir();

        struct Case {
            id: &'static str,
            leaf: &'static str,
            new_title: &'static str,
            // Whether the new title's slug relocates the worktree directory.
            moves_cwd: bool,
        }
        // The cwd-stable row's slug ("my-session") equals the existing leaf, so
        // the edit is a no-op move; the cwd-moving row's slug differs, forcing
        // a relocation.
        let cases = [
            Case {
                id: "quiesce-cwd-stable",
                leaf: "my-session",
                new_title: "My Session!",
                moves_cwd: false,
            },
            Case {
                id: "quiesce-cwd-moving",
                leaf: "old-leaf",
                new_title: "A Brand New Name",
                moves_cwd: true,
            },
        ];

        for case in cases {
            let paths = tempfile::tempdir().unwrap();
            let project_path = paths.path().join(case.leaf);
            let mut inst = Instance::new(
                "Original title",
                project_path.to_str().expect("UTF-8 temp path"),
            );
            inst.id = case.id.to_string();
            // Idle, not Running: a structured session the user "stopped" sits at
            // Idle yet still owns a live worker, the gap `blocks_worktree_edit`
            // misses and quiesce closes.
            inst.status = Status::Idle;
            inst.view = crate::session::View::Structured;
            inst.worktree_info = Some(worktree(
                case.leaf,
                paths
                    .path()
                    .join("missing-repo")
                    .to_string_lossy()
                    .into_owned(),
                None,
            ));

            let (_storage, state) = build_rename_test_state(vec![inst.clone()], vec![inst]);
            state.acp_supervisor.test_insert_worker(case.id).await;

            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let _ = rename_session(
                State(state.clone()),
                Path(case.id.to_string()),
                Ok(Json(RenameSessionBody {
                    title: Some(case.new_title.to_string()),
                    group: None,
                    profile: None,
                    rename_branch: false,
                })),
            )
            .await
            .into_response();

            assert_eq!(
                state.acp_supervisor.is_running(case.id).await,
                !case.moves_cwd,
                "{}: worker should be {} for moves_cwd={}",
                case.id,
                if case.moves_cwd {
                    "stopped"
                } else {
                    "preserved"
                },
                case.moves_cwd
            );
        }
    }
    {
        // The standalone-endpoint mirror of the rename_session gate above: both
        // stop a live structured worker only when the edit actually moves the cwd
        // (#2260). The quiesce precedes the git edit, so the assertion holds even
        // though the edit then fails on a fixture with no real worktree.
        let _app_dir = crate::session::test_support::isolate_app_dir();
        // set_worktree_name refuses a tied managed worktree (tied callers must
        // go through rename_session), so untie the profile to reach the worker
        // gate that this test exercises.
        let mut overrides = serde_json::Map::new();
        overrides.insert(
            "session".to_string(),
            serde_json::json!({ "tie_workdir_to_name": false }),
        );
        crate::session::config::profile_config::save_profile_config(
            "test",
            &crate::session::config::profile_config::ProfileConfig {
                description: None,
                overrides,
            },
        )
        .expect("write test profile override");

        struct Case {
            id: &'static str,
            leaf: &'static str,
            new_name: &'static str,
            // Whether the requested name relocates the worktree directory.
            moves_cwd: bool,
        }
        // The cwd-stable row's name equals the existing leaf (a no-op move); the
        // cwd-moving row's name differs, forcing a relocation.
        let cases = [
            Case {
                id: "sw-cwd-stable",
                leaf: "my-session",
                new_name: "my-session",
                moves_cwd: false,
            },
            Case {
                id: "sw-cwd-moving",
                leaf: "old-leaf",
                new_name: "new-leaf",
                moves_cwd: true,
            },
        ];

        for case in cases {
            let paths = tempfile::tempdir().unwrap();
            let project_path = paths.path().join(case.leaf);
            let mut inst = Instance::new(
                "Original title",
                project_path.to_str().expect("UTF-8 temp path"),
            );
            inst.id = case.id.to_string();
            inst.source_profile = "test".to_string();
            inst.status = Status::Idle;
            inst.view = crate::session::View::Structured;
            inst.worktree_info = Some(worktree(
                case.leaf,
                paths
                    .path()
                    .join("missing-repo")
                    .to_string_lossy()
                    .into_owned(),
                None,
            ));

            let storage = Storage::new_unwatched("test").unwrap();
            storage
                .update(|instances, _groups| {
                    *instances = vec![inst.clone()];
                    Ok(())
                })
                .unwrap();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            state.acp_supervisor.test_insert_worker(case.id).await;

            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let _ = set_worktree_name(
                State(state.clone()),
                Path(case.id.to_string()),
                Ok(Json(SetWorktreeNameBody {
                    name: case.new_name.to_string(),
                    rename_branch: false,
                    expected_profile: None,
                })),
            )
            .await
            .into_response();

            assert_eq!(
                state.acp_supervisor.is_running(case.id).await,
                !case.moves_cwd,
                "{}: worker should be {} for moves_cwd={}",
                case.id,
                if case.moves_cwd {
                    "stopped"
                } else {
                    "preserved"
                },
                case.moves_cwd
            );
        }
    }
}

/// A tool name must resolve to a built-in agent, or to a custom agent whose
/// configured command is non-empty.
#[test]
#[serial_test::serial]
fn session_tool_identity_accepts_builtins_and_non_empty_custom_agents() {
    // (custom_agents config body, agent, expected)
    let cases = [
        ("", "claude", true),
        (
            "remote-claude = \"ssh -t host claude\"",
            "remote-claude",
            true,
        ),
        ("", "surprise-agent", false),
        ("remote-claude = \"\"", "remote-claude", false),
        ("remote-claude = \"   \"", "remote-claude", false),
    ];

    for (custom_agents, agent, expected) in cases {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let app_dir = crate::session::get_app_dir().expect("isolated app dir");
        std::fs::create_dir_all(&app_dir).unwrap();
        if !custom_agents.is_empty() {
            std::fs::write(
                app_dir.join("config.toml"),
                format!("[session.custom_agents]\n{custom_agents}\n"),
            )
            .unwrap();
        }
        let project = tempfile::tempdir().unwrap();

        assert_eq!(
            validate_session_tool_identity(agent, "default", project.path()),
            expected,
            "agent={agent} custom_agents={custom_agents:?}"
        );
    }
}

/// A custom agent named like the bundled one is the configured agent, so the bundled
/// agent's Structured-only rule leaves its Terminal create alone.
#[test]
#[serial_test::serial]
fn a_configured_agent_wins_over_the_bundled_agent_of_the_same_name() {
    for (custom_agents, agent, expected) in [
        ("", "aoe-agent", Some(ToolIdentity::Bundled)),
        (
            "aoe-agent = \"my-agent --tui\"",
            "aoe-agent",
            Some(ToolIdentity::Configured),
        ),
        ("aoe-agent = \"\"", "aoe-agent", Some(ToolIdentity::Bundled)),
        ("", "claude", Some(ToolIdentity::Configured)),
        ("", "surprise-agent", None),
    ] {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let app_dir = crate::session::get_app_dir().expect("isolated app dir");
        std::fs::create_dir_all(&app_dir).unwrap();
        if !custom_agents.is_empty() {
            std::fs::write(
                app_dir.join("config.toml"),
                format!("[session.custom_agents]\n{custom_agents}\n"),
            )
            .unwrap();
        }
        let project = tempfile::tempdir().unwrap();

        assert_eq!(
            session_tool_identity(agent, "default", project.path()),
            expected,
            "agent={agent} custom_agents={custom_agents:?}"
        );
    }
}

/// A custom agent declared under one profile is invisible from another, and
/// one declared by a repo does not exist at all (#3154).
#[test]
#[serial_test::serial]
fn session_tool_identity_is_profile_scoped_and_ignores_repo_custom_agents() {
    {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let app_dir = crate::session::get_app_dir().expect("isolated app dir");
        let work_profile = app_dir.join("profiles").join("work");
        std::fs::create_dir_all(&work_profile).unwrap();
        std::fs::write(
            work_profile.join("config.toml"),
            r#"
            [session.custom_agents]
            work-agent = "ssh -t work claude"
        "#,
        )
        .unwrap();
        let project = tempfile::tempdir().unwrap();

        assert!(!validate_session_tool_identity(
            "work-agent",
            "default",
            project.path()
        ));
        assert!(validate_session_tool_identity(
            "work-agent",
            "work",
            project.path()
        ));
    }
    {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let app_dir = crate::session::get_app_dir().expect("isolated app dir");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("config.toml"),
            r#"
            [session.custom_agents]
            my-agent = "ssh -t lenovo claude"
        "#,
        )
        .unwrap();

        let project = tempfile::tempdir().unwrap();
        let repo_config_dir = project.path().join(".agent-of-empires");
        std::fs::create_dir_all(&repo_config_dir).unwrap();
        std::fs::write(
            repo_config_dir.join("config.toml"),
            r#"
            [session.custom_agents]
            repo-agent = "ssh -t repo claude"
        "#,
        )
        .unwrap();

        // The user's own custom agent resolves through the repo-aware path.
        assert!(validate_session_tool_identity(
            "my-agent",
            "default",
            project.path()
        ));
        // A repo-defined one does not exist as far as AoE is concerned (#3154).
        assert!(!validate_session_tool_identity(
            "repo-agent",
            "default",
            project.path()
        ));
    }
}

/// Build one structured, idle session with an empty `source_profile`, so
/// `purge_session_artifacts` refuses on its first line. The teardown that
/// follows is what a delete must not start under an in-flight submission;
/// these tests only need to observe that it waits for one.
fn delete_race_state(id: &str) -> std::sync::Arc<crate::server::AppState> {
    delete_race_state_for(&[id])
}

/// [`delete_race_state`] for a workspace: every id shares the shape, so a
/// sibling teardown can be observed the same way the owner's is.
fn delete_race_state_for(ids: &[&str]) -> std::sync::Arc<crate::server::AppState> {
    let instances = ids
        .iter()
        .map(|id| {
            let mut inst = Instance::new("delete-3650", "/tmp/aoe-3650-delete");
            inst.id = (*id).to_string();
            inst.view = crate::session::View::Structured;
            inst.status = Status::Idle;
            inst
        })
        .collect();
    crate::server::test_support::build_test_app_state(instances)
}

/// #3650: prompt submission moved off `instance_lock`, so a permanent
/// delete that takes only `instance_lock` no longer excludes a queue drain
/// that snapshotted an idle turn and is on its way to `send_turn`. The
/// delete would then stop the worker, purge the transcript and remove the
/// worktree under a delivery already in flight.
///
/// Each permanent-delete path is checked the same way: hold the session's
/// submission guard (standing in for that drain) and assert the delete
/// parks before any teardown, then completes once the guard drops.
#[tokio::test]
async fn permanent_deletion_waits_for_an_in_flight_submission() {
    let _home = crate::session::test_support::isolate_app_dir();
    use std::time::Duration;

    // Direct delete.
    let state = delete_race_state("sess-3650-direct");
    let delivering = state
        .session_service
        .prompt_submission("sess-3650-direct")
        .await;
    let mut claims = state.session_service.watch_submission_claims();
    let delete = {
        let state = std::sync::Arc::clone(&state);
        async move {
            delete_session(
                State(state),
                Path("sess-3650-direct".to_string()),
                Some(Json(DeleteSessionBody::default())),
            )
            .await
            .into_response()
        }
    };
    tokio::pin!(delete);
    assert!(
        futures_util::poll!(&mut delete).is_pending(),
        "a delete must not tear a session down under an in-flight submission"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), claims.recv())
            .await
            .expect("contender must reach submission claim")
            .expect("submission claim watcher must remain open"),
        "sess-3650-direct"
    );
    assert_eq!(
        state.instances.read().await[0].status,
        Status::Idle,
        "the session must not even be marked Deleting yet"
    );
    drop(delivering);
    tokio::time::timeout(Duration::from_secs(10), delete)
        .await
        .expect("the delete lands once the submission releases the session");

    // Workspace teardown, on the owner's own guard.
    let state = delete_race_state("sess-3650-owner");
    let delivering = state
        .session_service
        .prompt_submission("sess-3650-owner")
        .await;
    let mut claims = state.session_service.watch_submission_claims();
    let workspace = {
        let state = std::sync::Arc::clone(&state);
        async move {
            purge_workspace_artifacts(
                &state,
                "sess-3650-owner".to_string(),
                vec![("sess-3650-owner".to_string(), DeleteSessionBody::default())],
                false,
            )
            .await
        }
    };
    tokio::pin!(workspace);
    assert!(
        futures_util::poll!(&mut workspace).is_pending(),
        "a workspace teardown must wait for the owner's in-flight submission"
    );
    assert_eq!(
        claims
            .try_recv()
            .expect("contender reached submission claim"),
        "sess-3650-owner"
    );
    drop(delivering);
    tokio::time::timeout(Duration::from_secs(10), workspace)
        .await
        .expect("the workspace teardown lands once the submission releases");

    // A workspace teardown must also wait on a sibling's live submission.
    let state = delete_race_state_for(&["sess-3650-sib", "sess-3650-ws-owner"]);
    let delivering = state
        .session_service
        .prompt_submission("sess-3650-sib")
        .await;
    let mut claims = state.session_service.watch_submission_claims();
    let workspace = {
        let state = std::sync::Arc::clone(&state);
        async move {
            purge_workspace_artifacts(
                &state,
                "sess-3650-ws-owner".to_string(),
                vec![
                    ("sess-3650-sib".to_string(), DeleteSessionBody::default()),
                    (
                        "sess-3650-ws-owner".to_string(),
                        DeleteSessionBody::default(),
                    ),
                ],
                false,
            )
            .await
        }
    };
    tokio::pin!(workspace);
    assert!(
        futures_util::poll!(&mut workspace).is_pending(),
        "a workspace teardown must wait for a sibling's in-flight submission"
    );
    assert!(
        std::iter::from_fn(|| claims.try_recv().ok()).any(|id| id == "sess-3650-sib"),
        "contender reached the sibling submission claim"
    );
    assert!(
        state
            .instances
            .read()
            .await
            .iter()
            .all(|i| i.status == Status::Idle),
        "no row may be marked Deleting while the sibling's submission is in flight"
    );
    drop(delivering);
    tokio::time::timeout(Duration::from_secs(10), workspace)
        .await
        .expect("the workspace teardown lands once the sibling submission releases");
}

/// Retention waits for submissions, then rechecks restores under the instance lock.
#[tokio::test]
async fn the_retention_purge_takes_submission_before_the_instance_lock() {
    let _home = crate::session::test_support::isolate_app_dir();
    std::fs::write(
        crate::session::get_app_dir().unwrap().join("config.toml"),
        "[session]\ntrash_retention_minutes = 60\n",
    )
    .unwrap();
    let mut inst = make_test_instance();
    inst.trashed_at = Some(crate::time::Timestamp::now() - crate::time::Duration::days(2));
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let submission = state.session_service.prompt_submission(&id).await;
    let mut claims = state.session_service.watch_submission_claims();
    let purge = purge_expired_trash(&state);
    tokio::pin!(purge);
    assert!(futures_util::poll!(&mut purge).is_pending());
    assert_eq!(
        claims.try_recv().expect("purge reaches submission claim"),
        id
    );
    let lock = state.instance_lock(&id).await;
    let held = lock
        .try_lock()
        .expect("submission must precede instance lock");
    drop(submission);
    assert!(futures_util::poll!(&mut purge).is_pending());
    state.instances.write().await[0].trashed_at = None;
    drop(held);
    purge.await;
    assert_eq!(
        state.instances.read().await[0].id,
        id,
        "restore wins before purge snapshot"
    );
}

/// #3650's barrier applies to every handler that stops a worker, not just
/// the ones that delete a session. `drain_queued_prompts_once` reads the
/// status and the trashed/archived/snoozed flags once under the submission
/// guard and only then reaches `send_turn`, which respawns a worker it
/// finds gone. So a stop that lands inside that window is undone: the user
/// presses Stop and the session comes back running the queued prompt.
///
/// Before #3639 the drain held `instance_lock` across delivery and these
/// four handlers were excluded by it. They take the submission guard now
/// for the same reason `attach_project` and the tied renames do.
#[tokio::test]
async fn worker_stopping_handlers_wait_for_an_in_flight_submission() {
    let _app_dir = crate::session::test_support::isolate_app_dir();
    use std::time::Duration;

    async fn call(
        which: &str,
        state: std::sync::Arc<crate::server::AppState>,
        id: String,
    ) -> axum::response::Response {
        match which {
            "stop" => stop_session(State(state), Path(id), axum::body::Bytes::new())
                .await
                .into_response(),
            "trash" => trash_session(State(state), Path(id), None)
                .await
                .into_response(),
            "archive" => update_session_archive(
                State(state),
                Path(id),
                Ok(Json(UpdateArchiveBody {
                    archived: true,
                    kill_pane: true,
                })),
            )
            .await
            .into_response(),
            "snooze" => update_session_snooze(
                State(state),
                Path(id),
                Ok(Json(UpdateSnoozeBody {
                    minutes: Some(30),
                    use_default: false,
                })),
            )
            .await
            .into_response(),
            other => unreachable!("unknown handler {other}"),
        }
    }

    for which in ["stop", "trash", "archive", "snooze"] {
        let id = format!("sess-3650-{which}");
        let state = delete_race_state(&id);
        let delivering = state.session_service.prompt_submission(&id).await;
        let mut claims = state.session_service.watch_submission_claims();
        let handler = {
            let state = std::sync::Arc::clone(&state);
            let id = id.clone();
            async move { call(which, state, id).await }
        };
        tokio::pin!(handler);
        assert!(
            futures_util::poll!(&mut handler).is_pending(),
            "{which} must not quiesce a worker a submission is mid-delivery on"
        );
        assert_eq!(
            claims
                .try_recv()
                .expect("contender reached submission claim"),
            id
        );
        assert_eq!(
            state.instances.read().await[0].status,
            Status::Idle,
            "{which} must not have touched the session yet"
        );

        drop(delivering);
        tokio::time::timeout(Duration::from_secs(10), handler)
            .await
            .unwrap_or_else(|_| panic!("{which} must finish once the submission releases"));
    }
}

/// What an opted-in plugin worker receives: the real forwarder runs over `status_tx`, so a test
/// sees exactly what a plugin would, including transitions no producer published. Subscribe
/// before calling the handler under test.
struct PluginStatusFeed {
    rx: tokio::sync::mpsc::Receiver<String>,
    _host: std::sync::Arc<crate::plugin::host::PluginHost>,
    _dir: tempfile::TempDir,
}

impl PluginStatusFeed {
    async fn attach(state: &std::sync::Arc<crate::server::AppState>, profile: &str) -> Self {
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let mut profiles: HashMap<String, Vec<Instance>> = HashMap::new();
        for row in state.instances.write().await.iter_mut() {
            row.source_profile = row.effective_profile();
            profiles
                .entry(crate::session::config::effective_profile(
                    &row.source_profile,
                ))
                .or_default()
                .push(row.clone());
        }
        for (profile, rows) in profiles {
            crate::server::test_support::seed_instances_on_disk_for_test(&profile, rows);
        }
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)
                .unwrap()
                .metadata;
        let dir = tempfile::tempdir().unwrap();
        let host = crate::plugin::host::PluginHost::new(
            dir.path(),
            profile,
            None,
            state.runtime.work.clone(),
        )
        .unwrap();
        let rx = host.register_test_worker("acme.watcher", Some(16)).await;
        state.runtime.work.spawn(
            "plugin status test forwarder",
            crate::server::plugin_status::run_forwarder(
                state.status_tx.subscribe(),
                host.clone(),
                state.shutdown.clone(),
            ),
        );
        Self {
            rx,
            _host: host,
            _dir: dir,
        }
    }

    /// The next `(session, from, to)` the worker was notified of.
    async fn next_of_session(&mut self) -> (String, String, String) {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), self.rx.recv())
            .await
            .expect("the plugin was never notified of the transition")
            .expect("worker queue closed");
        let msg: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        (
            msg["params"]["session_id"].as_str().unwrap().to_string(),
            msg["params"]["from"].as_str().unwrap().to_string(),
            msg["params"]["to"].as_str().unwrap().to_string(),
        )
    }

    /// The next `(from, to)` the worker was notified of.
    async fn next(&mut self) -> (String, String) {
        let (_, from, to) = self.next_of_session().await;
        (from, to)
    }
}

/// `Instance::archive` settles a Running, Waiting or Starting row to Idle on the live row. With
/// `kill_pane = false` no worker or pane teardown reports it, and the next poll tick snapshots the
/// row already Idle, so unless the handler publishes the move no plugin ever hears of it.
#[tokio::test]
async fn archive_session_notifies_plugins_of_the_idle_it_settles_to() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut running = make_test_instance();
    running.source_profile = "default".to_string();
    let mut idle = make_test_instance();
    idle.source_profile = "default".to_string();
    idle.status = Status::Idle;
    let (running_id, idle_id) = (running.id.clone(), idle.id.clone());
    let state = crate::server::test_support::build_test_app_state(vec![idle, running]);
    let mut feed = PluginStatusFeed::attach(&state, "default").await;
    let archive = |id: String| {
        let state = std::sync::Arc::clone(&state);
        async move {
            update_session_archive(
                State(state),
                Path(id),
                Ok(Json(UpdateArchiveBody {
                    archived: true,
                    kill_pane: false,
                })),
            )
            .await
        }
    };

    // An already-Idle row moves nothing, so it must publish nothing. Events are handled in
    // order, so the next event seen being the running session's proves that.
    archive(idle_id).await;
    archive(running_id.clone()).await;

    assert_eq!(
        feed.next_of_session().await,
        (running_id, "Running".into(), "Idle".into())
    );
}

/// `stop_session` writes `Stopped` straight onto the live row. The next poll tick snapshots
/// the row already stopped and trailing ACP events are ignored for a stopped row, so unless
/// the handler publishes the move itself no plugin ever hears of it.
#[tokio::test]
async fn stop_session_notifies_plugins() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = make_test_instance();
    inst.view = crate::session::View::Structured;
    inst.source_profile = "default".to_string();
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let mut feed = PluginStatusFeed::attach(&state, "default").await;

    stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id),
        axum::body::Bytes::new(),
    )
    .await;

    assert_eq!(feed.next().await, ("Running".into(), "Stopped".into()));
}

/// The same gap for the explicit structured start, which flips the live row to `Idle`.
#[tokio::test]
async fn start_session_notifies_plugins() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = Instance::new("start-notify", "/tmp/aoe-start-notify");
    inst.view = crate::session::View::Structured;
    inst.source_profile = "default".to_string();
    inst.status = Status::Stopped;
    let id = inst.id.clone();
    Storage::new_unwatched("default")
        .unwrap()
        .update(|rows, _| {
            *rows = vec![inst.clone()];
            Ok(())
        })
        .unwrap();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let mut feed = PluginStatusFeed::attach(&state, "default").await;

    start_session(
        State(std::sync::Arc::clone(&state)),
        Path(id),
        HeaderMap::new(),
        None,
        Ok(None),
    )
    .await;

    assert_eq!(feed.next().await, ("Stopped".into(), "Idle".into()));
}

/// A canonical purge reservation publishes its transition before removal.
#[tokio::test]
async fn delete_session_notifies_plugins_that_the_session_is_deleting() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = delete_race_state("sess-delete-notify");
    let mut feed =
        PluginStatusFeed::attach(&state, &crate::session::config::effective_profile("")).await;
    let mut status_rx = state.status_tx.subscribe();

    let response = delete_session(
        State(std::sync::Arc::clone(&state)),
        Path("sess-delete-notify".to_string()),
        Some(Json(DeleteSessionBody::default())),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);

    assert_eq!(feed.next().await, ("Idle".into(), "Deleting".into()));
    let change = status_rx
        .try_recv()
        .expect("the canonical reservation was adopted");
    assert_eq!((change.old, change.new), (Status::Idle, Status::Deleting));
    assert!(
        status_rx.try_recv().is_err(),
        "the transition is emitted once"
    );
    assert!(state.instances.read().await.is_empty());
}

/// Failed purge bookkeeping publishes only its committed error transition.
#[tokio::test]
async fn failed_delete_notifies_plugins_of_the_error() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = delete_race_state("sess-delete-error");
    state.instances.write().await[0].status = Status::Deleting;
    let mut feed =
        PluginStatusFeed::attach(&state, &crate::session::config::effective_profile("")).await;
    let mut status_rx = state.status_tx.subscribe();

    let worker_state = state.clone();
    tokio::task::spawn_blocking(move || {
        use crate::session::SessionStore;
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state,
            &crate::session::config::effective_profile(""),
            Some("sess-delete-error".into()),
        )
        .unwrap();
        let store: &dyn SessionStore = &native;
        let rejected: anyhow::Result<()> = store.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == "sess-delete-error")
                .unwrap();
            row.status = Status::Error;
            anyhow::bail!("reject before commit")
        });
        assert!(rejected.is_err());
        assert_eq!(store.load().unwrap()[0].status, Status::Deleting);
        store
            .update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == "sess-delete-error")
                    .unwrap();
                row.status = Status::Error;
                row.last_error.set("boom");
                Ok(())
            })
            .unwrap();
    })
    .await
    .unwrap();

    assert_eq!(feed.next().await, ("Deleting".into(), "Error".into()));
    assert_eq!(state.instances.read().await[0].status, Status::Error);
    let change = status_rx
        .try_recv()
        .expect("the failed-purge status was adopted");
    assert_eq!((change.old, change.new), (Status::Deleting, Status::Error));
    assert!(
        status_rx.try_recv().is_err(),
        "rejected writes emit no transition"
    );
}

/// A direct stop sets `Stopped` on the live in-memory row without going through
/// `apply_status_intent`, which normally releases a plugin's pending revival mark on reaching
/// a terminal status; `stop_session` must do the same itself, on that same in-memory row (the
/// committed row it adopts is a fresh load, where the `#[serde(skip)]` field is always false
/// regardless).
#[tokio::test]
#[serial_test::serial]
async fn stop_session_clears_a_pending_plugin_revival() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = make_test_instance();
    inst.view = crate::session::View::Structured;
    inst.source_profile = "revival".into();
    inst.plugin_revival_pending = true;
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);

    // The stop commits through the store first, so the row it is about has to
    // be there: `stop_with_commit` reserves and settles it on disk before the
    // live row is adopted back.
    let storage = Storage::new("revival", state.file_watch.clone()).expect("storage");
    storage
        .update(|rows, _| {
            rows.push(inst);
            Ok(())
        })
        .expect("seed the committed row");
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)
            .expect("load profiles")
            .metadata;

    stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::new(),
    )
    .await;

    let instances = state.instances.read().await;
    let stopped = instances.iter().find(|i| i.id == id).unwrap();
    assert_eq!(stopped.status, Status::Stopped);
    assert!(
        !stopped.plugin_revival_pending,
        "a direct stop must release a stale pending mark"
    );
}

/// #3651: `prompt_submission` auto-vivifies a registry entry for whatever id it
/// is handed and nothing prunes it, so every externally reachable mutation must
/// prove the session exists first, or an authenticated client can grow daemon
/// memory with random ids.
#[tokio::test]
async fn session_mutations_allocate_no_prompt_lock_for_an_unknown_id() {
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let service = std::sync::Arc::clone(&state.session_service);

    for i in 0..3 {
        let id = format!("sess-gone-{i}");
        assert_eq!(
            rename_session(
                State(std::sync::Arc::clone(&state)),
                Path(id.clone()),
                Ok(Json(RenameSessionBody {
                    title: Some("new title".to_string()),
                    group: None,
                    profile: None,
                    rename_branch: false,
                })),
            )
            .await
            .into_response()
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            set_worktree_name(
                State(std::sync::Arc::clone(&state)),
                Path(id.clone()),
                Ok(Json(SetWorktreeNameBody {
                    name: "new-dir".to_string(),
                    rename_branch: false,
                    expected_profile: None,
                })),
            )
            .await
            .into_response()
            .status(),
            StatusCode::NOT_FOUND
        );
        assert!(matches!(
            crate::server::attach_project::attach_project(
                &state,
                &id,
                std::path::Path::new("/tmp"),
                crate::session::attach_project::ExistingBranch::Refuse,
            )
            .await,
            Err(crate::server::attach_project::AttachError::NotFound)
        ));
        assert!(matches!(
            service
                .edit_queued_prompt(&id, "q1".to_string(), "text".to_string())
                .await,
            crate::server::session_service::EditQueuedOutcome::NotFound
        ));
        assert!(!service
            .remove_queued_prompt(&id, "q1".to_string())
            .await
            .unwrap());
        service
            .clear_queued_prompts(&id, vec!["q1".into()])
            .await
            .unwrap();
    }

    assert_eq!(
        service.prompt_locks_len().await,
        0,
        "an id that was never admitted must not leave a lock-registry entry behind"
    );
}

/// Session and terminal handlers must take the per-session lock before
/// snapshotting the instance; a read-then-lock order lets a concurrent mutation
/// land between the two and hands `spawn_blocking` a stale clone.
#[tokio::test]
async fn handlers_take_instance_lock_before_snapshot() {
    let _home = crate::session::test_support::isolate_app_dir();
    for which in ["session", "send", "ensure", "container", "kill"] {
        let inst = make_test_instance();
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let lock = state.instance_lock(&id).await;
        let held = lock.lock().await;
        let handler = async {
            let query =
                axum::extract::Query(crate::server::live_ws::TerminalIndexQuery { index: 1 });
            match which {
                "session" => ensure_session(State(state.clone()), Path(id.clone()), Ok(None))
                    .await
                    .into_response(),
                "send" => send_message(
                    State(state.clone()),
                    Path(id.clone()),
                    Ok(Json(SendMessageRequest {
                        message: "hello".into(),
                        revive: false,
                    })),
                )
                .await
                .into_response(),
                "ensure" => {
                    ensure_terminal(State(state.clone()), Path(id.clone()), query, Ok(None))
                        .await
                        .into_response()
                }
                "container" => ensure_container_terminal(
                    State(state.clone()),
                    Path(id.clone()),
                    query,
                    Ok(None),
                )
                .await
                .into_response(),
                "kill" => kill_terminal(State(state.clone()), Path(id.clone()), query)
                    .await
                    .into_response(),
                _ => unreachable!(),
            }
        };
        tokio::pin!(handler);
        assert!(futures_util::poll!(&mut handler).is_pending(), "{which}");
        state.instances.write().await.clear();
        drop(held);
        assert_eq!(handler.await.status(), StatusCode::NOT_FOUND, "{which}");
    }
}

/// `?scope=` picks what the working tree is compared against.
#[tokio::test]
#[serial_test::serial]
async fn diff_scopes_compare_against_the_branch_or_head() {
    use axum::body::to_bytes;
    use axum::extract::Query;

    let _guard = crate::session::test_support::isolate_app_dir();
    let (dir, repo) = crate::git::test_support::init_repo();
    let root = repo.head().unwrap().peel_to_commit().unwrap().id();
    repo.branch("base", &repo.find_commit(root).unwrap(), false)
        .unwrap();
    crate::git::test_support::commit(
        &repo,
        Some("HEAD"),
        &[("branch.txt", b"b\n")],
        &[root],
        None,
    );
    let mut checkout = git2::build::CheckoutBuilder::new();
    repo.checkout_head(Some(checkout.force())).unwrap();
    std::fs::write(dir.path().join("before.txt"), "before\n").unwrap();
    let mut inst = Instance::new("scopes", dir.path().to_str().unwrap());
    inst.base_branch_override = Some("base".into());
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);

    let files = |scope| {
        let state = state.clone();
        let id = id.clone();
        async move {
            let resp = session_diff_files(State(state), Path(id), Query(DiffFilesQuery { scope }))
                .await
                .into_response();
            let status = resp.status();
            let body = to_bytes(resp.into_body(), 1 << 16).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let paths: Vec<String> = body["files"]
                .as_array()
                .map(|files| {
                    files
                        .iter()
                        .map(|f| f["path"].as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default();
            (status, paths)
        }
    };
    assert_eq!(
        files(DiffScope::Branch).await,
        (
            StatusCode::OK,
            vec!["before.txt".into(), "branch.txt".into()]
        )
    );
    assert_eq!(
        files(DiffScope::Uncommitted).await,
        (StatusCode::OK, vec!["before.txt".into()])
    );
}

/// An unknown scope is a client error, not a silent Branch diff.
#[test]
fn an_unknown_diff_scope_is_rejected() {
    let parse = |q: &str| {
        let uri: axum::http::Uri = format!("http://aoe/diff/files?{q}").parse().unwrap();
        axum::extract::Query::<DiffFilesQuery>::try_from_uri(&uri).map(|q| q.0.scope)
    };
    assert_eq!(parse("").unwrap(), DiffScope::Branch);
    assert_eq!(parse("scope=uncommitted").unwrap(), DiffScope::Uncommitted);
    assert!(parse("scope=last_turn").is_err());
    assert!(parse("scope=yesterday").is_err());
}

/// A workspace row can persist with `repos: []`; a file-diff request that
/// omits `?repo=` must get a 400 for it, not a panic on the empty repo list.
#[tokio::test]
async fn diff_file_rejects_workspace_with_no_repos() {
    use axum::extract::Query;

    let mut inst = Instance::new("empty-ws", "/tmp/aoe-empty-ws");
    inst.id = "empty-ws".to_string();
    inst.workspace_info = Some(crate::session::WorkspaceInfo {
        branch: "main".to_string(),
        workspace_dir: "/tmp/aoe-empty-ws".to_string(),
        repos: Vec::new(),
        created_at: crate::time::Timestamp::now(),
        cleanup_on_delete: true,
    });
    let state = crate::server::test_support::build_test_app_state(vec![inst]);

    let resp = session_diff_file(
        State(state),
        Path("empty-ws".to_string()),
        Query(FileDiffQuery {
            path: "Cargo.toml".to_string(),
            repo: None,
            scope: DiffScope::Branch,
        }),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// "Open file" in the diff list and the Files pane: each raw route serves a
/// file's current bytes, typed so passive files render in the tab while
/// scriptable or unrenderable ones download, and refuses whatever its confined
/// reader refuses.
mod open_file {
    use super::*;
    use axum::body::to_bytes;
    use axum::extract::Query;
    use axum::http::header;

    fn state_for(inst: Instance, cityhall: bool) -> Arc<crate::server::AppState> {
        if cityhall {
            crate::server::test_support::build_test_app_state_cityhall(vec![inst])
        } else {
            crate::server::test_support::build_test_app_state(vec![inst])
        }
    }

    fn single_repo(dir: &std::path::Path) -> Instance {
        let mut inst = Instance::new("raw", dir.to_str().unwrap());
        inst.id = "raw".to_string();
        inst
    }

    /// A workspace rooted at `dir` whose members each hold a `same.txt` naming
    /// their repo.
    fn workspace(dir: &std::path::Path, names: &[&str]) -> Instance {
        let repos = names
            .iter()
            .map(|name| {
                let worktree = dir.join(name);
                std::fs::create_dir(&worktree).unwrap();
                std::fs::write(worktree.join("same.txt"), name).unwrap();
                crate::session::WorkspaceRepo {
                    name: name.to_string(),
                    source_path: format!("/src/{name}"),
                    branch: "feature/x".to_string(),
                    worktree_path: worktree.to_string_lossy().into_owned(),
                    main_repo_path: format!("/src/{name}"),
                    managed_by_aoe: true,
                    branch_preexisting: false,
                    base_branch: None,
                    base_branch_override: None,
                    diff_base_generation: 0,
                }
            })
            .collect();
        let mut inst = single_repo(dir);
        inst.workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "feature/x".to_string(),
            workspace_dir: dir.to_string_lossy().into_owned(),
            repos,
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        inst
    }

    async fn get(
        state: &Arc<crate::server::AppState>,
        id: &str,
        path: &str,
        repo: Option<&str>,
    ) -> axum::response::Response {
        session_diff_file_raw(
            State(state.clone()),
            Path(id.to_string()),
            Query(FileDiffQuery {
                path: path.to_string(),
                repo: repo.map(str::to_string),
                scope: DiffScope::Branch,
            }),
        )
        .await
        .into_response()
    }

    /// `raw` picks the Files pane's "Open file" route over its viewer's read.
    async fn get_session_file(
        state: &Arc<crate::server::AppState>,
        id: &str,
        path: &str,
        raw: bool,
    ) -> axum::response::Response {
        let (state, id) = (State(state.clone()), Path(id.to_string()));
        let query = Query(SessionFileQuery {
            path: path.to_string(),
            version_only: false,
            editing: false,
        });
        if raw {
            session_file_raw(state, id, query).await.into_response()
        } else {
            session_file(state, id, query).await.into_response()
        }
    }

    #[tokio::test]
    async fn renders_passive_types_and_downloads_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        // (file name, bytes, Content-Type, Content-Disposition)
        let cases: [(&str, &[u8], &str, Option<&str>); 10] = [
            (
                "report.pdf",
                b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n",
                "application/pdf",
                None,
            ),
            ("shot.png", b"\x89PNG\r\n\x1a\n\0\0", "image/png", None),
            ("notes.txt", b"hello\n", "text/plain; charset=utf-8", None),
            // mime_guess calls `.ts` a video type; the text shows as text.
            (
                "main.ts",
                b"export const a = 1;\n",
                "text/plain; charset=utf-8",
                None,
            ),
            (
                "page.html",
                b"<script>alert(1)</script>",
                "application/octet-stream",
                Some("attachment"),
            ),
            (
                "d.svg",
                b"<svg xmlns='http://www.w3.org/2000/svg'/>",
                "application/octet-stream",
                Some("attachment"),
            ),
            (
                "data.xml",
                b"<a/>",
                "application/octet-stream",
                Some("attachment"),
            ),
            (
                "feed.rss",
                b"<rss/>",
                "application/octet-stream",
                Some("attachment"),
            ),
            (
                "archive.zip",
                b"PK\x03\x04\0\0",
                "application/zip",
                Some("attachment"),
            ),
            (
                "blob.unknown",
                b"\0\x01\x02",
                "application/octet-stream",
                Some("attachment"),
            ),
        ];
        for (name, bytes, _, _) in cases {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let state = state_for(single_repo(dir.path()), false);

        for (name, bytes, content_type, disposition) in cases {
            let resp = get(&state, "raw", name, None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{name}");
            let headers = resp.headers();
            assert_eq!(
                headers.get(header::CONTENT_TYPE).unwrap(),
                content_type,
                "{name}"
            );
            assert_eq!(
                headers
                    .get(header::CONTENT_DISPOSITION)
                    .map(|v| v.to_str().unwrap()),
                disposition,
                "{name}"
            );
            assert_eq!(
                headers.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
                "nosniff",
                "{name}"
            );
            assert_eq!(
                headers.get(header::CACHE_CONTROL).unwrap(),
                "no-store",
                "{name}"
            );
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&body[..], bytes, "{name}");
        }
    }

    #[tokio::test]
    async fn refuses_paths_the_confined_reader_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "KEY").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("link")).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        let absolute = dir.path().join("a.txt");
        let state = state_for(single_repo(dir.path()), false);

        // (path, repo, status)
        for (path, repo, status) in [
            ("deleted.txt", None, StatusCode::NOT_FOUND),
            ("../secret", None, StatusCode::BAD_REQUEST),
            (absolute.to_str().unwrap(), None, StatusCode::BAD_REQUEST),
            ("", None, StatusCode::BAD_REQUEST),
            ("sub", None, StatusCode::BAD_REQUEST),
            ("link", None, StatusCode::FORBIDDEN),
            ("a.txt", Some("other"), StatusCode::BAD_REQUEST),
        ] {
            let resp = get(&state, "raw", path, repo).await;
            assert_eq!(resp.status(), status, "path={path:?} repo={repo:?}");
        }

        assert_eq!(
            get(&state, "missing", "a.txt", None).await.status(),
            StatusCode::NOT_FOUND
        );
        let cityhall = state_for(single_repo(dir.path()), true);
        assert_eq!(
            get(&cityhall, "raw", "a.txt", None).await.status(),
            StatusCode::FORBIDDEN
        );
    }

    /// Workspace members can share a relative path, so `?repo=` must pick the
    /// worktree, and an omitted one means the first member.
    #[tokio::test]
    async fn reads_from_the_named_workspace_repo() {
        let ws = tempfile::tempdir().unwrap();
        let state = state_for(workspace(ws.path(), &["api", "web"]), false);

        for (repo, expected) in [(Some("web"), "web"), (Some("api"), "api"), (None, "api")] {
            let resp = get(&state, "raw", "same.txt", repo).await;
            assert_eq!(resp.status(), StatusCode::OK, "repo={repo:?}");
            let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            assert_eq!(&body[..], expected.as_bytes(), "repo={repo:?}");
        }
    }

    /// The Files pane lists paths relative to the session root, which in a
    /// workspace holds the repos, so its reads must resolve there too.
    #[tokio::test]
    async fn files_pane_reads_resolve_against_the_session_root() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("NOTES.md"), "notes").unwrap();
        let state = state_for(workspace(ws.path(), &["api", "web"]), false);

        for raw in [false, true] {
            for (path, expected) in [("NOTES.md", "notes"), ("web/same.txt", "web")] {
                let resp = get_session_file(&state, "raw", path, raw).await;
                assert_eq!(resp.status(), StatusCode::OK, "raw={raw} {path}");
                let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let content = if raw {
                    String::from_utf8(body.to_vec()).unwrap()
                } else {
                    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    json["content"].as_str().unwrap().to_string()
                };
                assert_eq!(content, expected, "raw={raw} {path}");
            }
        }
    }

    /// Unlike the diff route, the Files pane's raw route takes what its viewer
    /// takes: an absolute path under the root, or an outside file the agent
    /// touched this session.
    #[tokio::test]
    async fn files_pane_raw_serves_what_the_viewer_may_read() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let (touched, secret) = (
            outside.path().join("plan.md"),
            outside.path().join("secret"),
        );
        std::fs::write(&touched, "plan").unwrap();
        std::fs::write(&secret, "KEY").unwrap();
        std::os::unix::fs::symlink(&secret, dir.path().join("link")).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let page = dir.path().join("sub/page.html");
        std::fs::write(&page, "<script>alert(1)</script>").unwrap();
        let state = state_for(single_repo(dir.path()), false);
        let tool_call = crate::acp::state::ToolCall {
            prompt: None,
            id: "t1".to_string(),
            name: "Write".to_string(),
            kind: "edit".to_string(),
            args_preview: serde_json::json!({ "file_path": &touched }).to_string(),
            started_at: crate::time::Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: Vec::new(),
        };
        state
            .acp_event_store
            .record(
                "raw",
                1,
                &crate::acp::state::Event::ToolCallStarted { tool_call },
            )
            .unwrap();

        // (path, status, Content-Disposition)
        for (path, status, disposition) in [
            ("sub/page.html", StatusCode::OK, Some("attachment")),
            (page.to_str().unwrap(), StatusCode::OK, Some("attachment")),
            (touched.to_str().unwrap(), StatusCode::OK, None),
            (secret.to_str().unwrap(), StatusCode::FORBIDDEN, None),
            ("link", StatusCode::FORBIDDEN, None),
            ("../secret", StatusCode::BAD_REQUEST, None),
            ("sub", StatusCode::BAD_REQUEST, None),
            ("deleted.txt", StatusCode::NOT_FOUND, None),
        ] {
            let resp = get_session_file(&state, "raw", path, true).await;
            assert_eq!(resp.status(), status, "{path}");
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_DISPOSITION)
                    .map(|v| v.to_str().unwrap()),
                disposition,
                "{path}"
            );
        }

        assert_eq!(
            get_session_file(&state, "missing", "sub/page.html", true)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        let cityhall = state_for(single_repo(dir.path()), true);
        assert_eq!(
            get_session_file(&cityhall, "raw", "sub/page.html", true)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn send_message_refreshes_instance_after_instance_lock() {
    let _home = crate::session::test_support::isolate_app_dir();
    let inst = make_test_instance();
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let lock = state.instance_lock(&id).await;
    let held = lock.lock().await;
    let handler = send_message(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(SendMessageRequest {
            message: "hello".into(),
            revive: false,
        })),
    );
    tokio::pin!(handler);
    assert!(futures_util::poll!(&mut handler).is_pending());
    state.instances.write().await.clear();
    drop(held);
    assert_eq!(
        handler.await.into_response().status(),
        StatusCode::NOT_FOUND
    );
}
/// #4116: a container terminal for an archived or trashed sandboxed session is refused before
/// its container is started, and a purged row reads as gone.
#[tokio::test]
#[serial_test::serial]
async fn container_terminal_refuses_archived_trashed_and_purged_sessions() {
    use axum::body::to_bytes;
    let _home = crate::session::test_support::isolate_app_dir();
    type Case = (Option<fn(&mut Instance)>, StatusCode, &'static str);
    let cases: [Case; 3] = [
        (
            Some(Instance::archive),
            StatusCode::CONFLICT,
            "session_archived",
        ),
        (
            Some(Instance::trash),
            StatusCode::CONFLICT,
            "session_trashed",
        ),
        (None, StatusCode::NOT_FOUND, ""),
    ];
    for (shelve, status, code) in cases {
        let mut inst = make_test_instance();
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "ubuntu:latest".to_string(),
            container_name: "aoe-4116-never-started".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let stored = match shelve {
            Some(shelve) => {
                let mut row = inst.clone();
                shelve(&mut row);
                vec![row]
            }
            None => Vec::new(),
        };
        crate::server::test_support::seed_instances_on_disk_for_test(&inst.source_profile, stored);
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        let response = ensure_container_terminal(
            State(state),
            Path(id),
            axum::extract::Query(crate::server::live_ws::TerminalIndexQuery { index: 0 }),
            Ok(None),
        )
        .await
        .into_response();
        assert_eq!(response.status(), status, "{code}");
        if !code.is_empty() {
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap())
                    .unwrap();
            assert_eq!(body["error"], code);
        }
    }
}

/// #4116: the web start, attach-ensure and send-revive endpoints refuse to launch an archived or
/// trashed session, and leave its status alone.
#[tokio::test]
#[serial_test::serial]
async fn start_paths_refuse_archived_and_trashed_sessions() {
    use axum::body::to_bytes;
    let _home = crate::session::test_support::isolate_app_dir();
    let shelves: [(fn(&mut Instance), &str, &str); 2] = [
        (
            Instance::archive,
            "session_archived",
            "session is archived; unarchive it first",
        ),
        (
            Instance::trash,
            "session_trashed",
            "session is in trash; restore it first",
        ),
    ];
    for (shelve, code, message) in shelves {
        for which in ["start", "ensure", "send"] {
            let mut inst = make_test_instance();
            shelve(&mut inst);
            inst.status = Status::Stopped;
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let response = match which {
                "start" => start_session(
                    State(state.clone()),
                    Path(id.clone()),
                    HeaderMap::new(),
                    None,
                    Ok(None),
                )
                .await
                .into_response(),
                "ensure" => ensure_session(State(state.clone()), Path(id.clone()), Ok(None))
                    .await
                    .into_response(),
                _ => send_message(
                    State(state.clone()),
                    Path(id.clone()),
                    Ok(Json(SendMessageRequest {
                        message: "hello".into(),
                        revive: true,
                    })),
                )
                .await
                .into_response(),
            };
            assert_eq!(response.status(), StatusCode::CONFLICT, "{which} {code}");
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap())
                    .unwrap();
            assert_eq!(body["error"], code, "{which}");
            assert_eq!(body["message"], message, "{which}");
            let after = &state.instances.read().await[0];
            assert_eq!(after.status, Status::Stopped, "{which} {code}");
            assert!(!after.tmux_session().unwrap().exists(), "{which} {code}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_login_gate_tmux_start_ensure_and_send_are_409() {
    use axum::body::to_bytes;
    if !crate::tmux::tmux_command()
        .arg("-V")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let home = crate::session::test_support::isolate_app_dir();
    let (_runtime, calls) = crate::session::test_support::failing_container_runtime(home.path());
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true).unwrap();
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })
    .unwrap();
    let root = home.path().join(".claude").join("sandbox-v2");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".credentials.json"), "{}").unwrap();
    let message = crate::session::test_support::login_required("claude").to_string();

    for which in ["start", "ensure", "send"] {
        let mut inst = make_test_instance();
        inst.title = format!("login-gate-{which}");
        inst.project_path = home.path().to_string_lossy().into_owned();
        inst.source_profile = "default".to_string();
        inst.status = Status::Stopped;
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: format!("aoe-login-gate-{which}"),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let id = inst.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let session = inst.tmux_session().unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut headers = HeaderMap::new();
        headers.insert(
            crate::daemon::RUNTIME_EPOCH_HEADER,
            "test-epoch".parse().unwrap(),
        );
        let response = match which {
            "start" => start_session(
                State(state.clone()),
                Path(id.clone()),
                headers,
                None,
                Ok(Some(Json(crate::daemon::StartSessionRequest {
                    expected_terminal_profile: Some("default".into()),
                    ..Default::default()
                }))),
            )
            .await
            .into_response(),
            "ensure" => ensure_session(State(state.clone()), Path(id.clone()), Ok(None))
                .await
                .into_response(),
            // A terminal session has no queue: the send fails with the error text.
            _ => send_message(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(SendMessageRequest {
                    message: "hello".into(),
                    revive: true,
                })),
            )
            .await
            .into_response(),
        };
        let spawned = session.exists();
        let _ = session.kill();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{which}");
        if which == "start" {
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                "sandbox_login_required"
            );
        }
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "error": "sandbox_login_required", "message": message, "tool": "claude",
                "profile": crate::session::config::effective_profile(""),
            }),
            "{which}"
        );
        assert!(!spawned, "{which}");
        let after = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        // The refusal is the response above; the stored row only records that the launch
        // did not start (a failed launch persists no error text).
        assert_eq!(after.status, Status::Error, "{which}");
    }
    assert_eq!(std::fs::read_to_string(&calls).unwrap_or_default(), "");
}

/// #4116: a peer (e.g. `aoe session archive`) can shelve the stored row after the daemon's
/// memory check. Structured start and prompt-wake recheck that row inside their write, refuse,
/// and leave `archived_at` in place.
#[tokio::test]
#[serial_test::serial]
async fn structured_start_and_prompt_wake_recheck_the_stored_row() {
    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "default";
    for which in ["start", "prompt"] {
        let mut inst = Instance::new("peer-archived", "/tmp/aoe-4116-peer");
        inst.view = crate::session::View::Structured;
        inst.source_profile = profile.to_string();
        inst.status = Status::Stopped;
        // Snoozed in memory so the prompt path would wake (and persist) it.
        inst.snoozed_until = Some(crate::time::Timestamp::now() + crate::time::Duration::hours(1));
        let id = inst.id.clone();
        let mut peer = inst.clone();
        peer.archive();
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                *rows = vec![peer];
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

        let refused = match which {
            "start" => {
                start_session(
                    State(state.clone()),
                    Path(id.clone()),
                    HeaderMap::new(),
                    None,
                    Ok(None),
                )
                .await
                .into_response()
                .status()
                    == StatusCode::CONFLICT
            }
            _ => matches!(
                state
                    .session_service
                    .touch_and_wake_on_prompt(&id, false)
                    .await,
                crate::server::session_service::PromptTouch::Blocked(
                    crate::session::StartBlocked::Archived
                )
            ),
        };
        assert!(refused, "{which} must refuse a row archived on disk");
        let stored = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap();
        assert!(
            stored.is_archived(),
            "{which} must not clear the peer's archive"
        );
        assert_eq!(
            stored.status,
            Status::Stopped,
            "{which} must not mark it Idle"
        );
    }
}

/// #4116: `/start` answers from the stored row, not a stale cache: a row a peer archived is
/// refused and a purged one is not found, whether or not the cached session is stopped.
#[tokio::test]
#[serial_test::serial]
async fn start_rechecks_the_stored_row() {
    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "default";
    let cases = [
        (
            "stopped structured, purged",
            Status::Stopped,
            true,
            false,
            StatusCode::NOT_FOUND,
        ),
        (
            "running, archived on disk",
            Status::Running,
            false,
            true,
            StatusCode::CONFLICT,
        ),
        (
            "running, purged",
            Status::Running,
            false,
            false,
            StatusCode::NOT_FOUND,
        ),
    ];
    for (label, status, structured, stored_row, want) in cases {
        let mut inst = Instance::new("stale-cache", "/tmp/aoe-4116-stale");
        inst.source_profile = profile.to_string();
        inst.status = status;
        if structured {
            inst.view = crate::session::View::Structured;
        }
        let id = inst.id.clone();
        let mut peer = inst.clone();
        peer.archive();
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|rows, _| {
                *rows = if stored_row { vec![peer] } else { Vec::new() };
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

        let response = start_session(
            State(state.clone()),
            Path(id.clone()),
            HeaderMap::new(),
            None,
            Ok(None),
        )
        .await
        .into_response();
        assert_eq!(response.status(), want, "{label}");
        assert_eq!(state.instances.read().await[0].status, status, "{label}");
    }
}

/// The HTTP send boundary strips terminal control bytes from captured snippets before tmux input.
#[tokio::test]
#[serial_test::serial]
async fn send_strips_bracketed_paste_escape_from_captured_snippet() {
    if crate::tmux::tmux_command().arg("-V").output().is_err() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let mut inst = make_test_instance();
    inst.source_profile = "default".to_string();
    inst.project_path = project.path().to_str().unwrap().to_owned();
    Storage::new_unwatched("default")
        .unwrap()
        .update(|rows, _| {
            *rows = vec![inst.clone()];
            Ok(())
        })
        .unwrap();
    let id = inst.id.clone();
    let pane = crate::tmux::Session::generate_name(&id, &inst.title);
    let created = crate::tmux::tmux_command()
        .args([
            "new-session",
            "-d",
            "-s",
            &pane,
            "-c",
            project.path().to_str().unwrap(),
            "cat",
        ])
        .status();
    assert!(
        created.map(|status| status.success()).unwrap_or(false),
        "tmux new-session failed"
    );
    let _pane_guard = crate::tmux::test_helpers::TmuxTestSession::from_name(pane.clone());
    let pane_id = crate::tmux::test_helpers::only_pane_id(&pane);
    crate::tmux::test_helpers::wait_for_pane_command(&pane_id, "cat");
    crate::tmux::refresh_session_cache();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let response = send_message(
        State(state),
        Path(id),
        Ok(Json(SendMessageRequest {
            message: "Captured snippet: prefix\x1b[200~code 雪\x1b[201~following text".to_string(),
            revive: false,
        })),
    )
    .await
    .into_response();
    let status = response.status();
    let response_body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&response_body)
    );
    let expected = "Captured snippet: prefixcode 雪following text";
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let captured = loop {
        let output = crate::tmux::tmux_command()
            .args(["capture-pane", "-p", "-t", &pane])
            .output()
            .expect("tmux capture-pane");
        let captured = String::from_utf8_lossy(&output.stdout).into_owned();
        if captured.contains(expected) || std::time::Instant::now() >= deadline {
            break captured;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    assert!(captured.contains(expected), "{captured:?}");
    assert!(!captured.contains('\x1b'), "{captured:?}");
}
/// #4116: web `/send` rechecks the stored row under the lifecycle lock, so a peer's archive or
/// purge of a session with a live pane refuses the keystrokes, and an archive survives the send.
#[tokio::test]
#[serial_test::serial]
async fn send_refuses_a_live_pane_a_peer_shelved() {
    if crate::tmux::tmux_command().arg("-V").output().is_err() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "default";
    for (stored_row, want) in [(true, StatusCode::CONFLICT), (false, StatusCode::NOT_FOUND)] {
        let mut inst = make_test_instance();
        inst.source_profile = profile.to_string();
        let id = inst.id.clone();
        let mut peer = inst.clone();
        peer.archive();
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                *rows = if stored_row { vec![peer] } else { Vec::new() };
                Ok(())
            })
            .unwrap();
        let pane = crate::tmux::Session::generate_name(&id, &inst.title);
        let created = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &pane, "sleep", "60"])
            .status();
        assert!(
            created.map(|s| s.success()).unwrap_or(false),
            "tmux new-session failed"
        );
        crate::tmux::refresh_session_cache();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);

        let response = send_message(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SendMessageRequest {
                message: "hello".into(),
                revive: false,
            })),
        )
        .await
        .into_response();
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &pane])
            .output();
        assert_eq!(response.status(), want, "stored_row={stored_row}");
        if stored_row {
            assert!(storage.load().unwrap()[0].is_archived());
        }
    }
}

/// #4116: an archive write holds the instance lifecycle lock `aoe send` holds while it types, so
/// the archive cannot land mid-send; it waits for the send, then applies. This is the sequence
/// `update_session_archive` runs: take the lock, then write.
#[test]
#[serial_test::serial]
fn archive_persist_waits_for_an_in_flight_send() {
    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "default";
    let mut inst = make_test_instance();
    inst.source_profile = profile.to_string();
    let id = inst.id.clone();
    let storage = Storage::new_unwatched(profile).unwrap();
    storage
        .update(|rows, _| {
            *rows = vec![inst.clone()];
            Ok(())
        })
        .unwrap();
    let stored_archived = || storage.load().unwrap()[0].is_archived();

    let sending = inst.lock_for_input().unwrap();
    let (contended_tx, contended_rx) = std::sync::mpsc::channel();
    let archive = std::thread::spawn(move || {
        let _observer = crate::session::observe_lock_contention_for_test(contended_tx);
        let storage = Storage::new_unwatched(profile).unwrap();
        let _lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
        storage
            .update(|rows, _| {
                rows[0].archive();
                Ok(())
            })
            .unwrap();
    });
    contended_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the archive must reach the lock the send holds");
    assert!(!stored_archived(), "the archive must wait for the send");

    drop(sending);
    archive.join().unwrap();
    assert!(stored_archived());
}

/// #4116: the daemon writes the archive while holding the instance lifecycle lock `aoe send`
/// holds while it types, so no send lands between the teardown and the stamp. The lock is
/// what gates the write: while a send holds it the archive cannot land at all, and it lands
/// as soon as the send is done. This is where the invariant the TUI archive test used to pin
/// lives now that the runtime, not the TUI, owns the archive write; the test above only
/// restates the handler's sequence instead of running it.
#[tokio::test]
#[serial_test::serial]
async fn archive_persists_under_the_lifecycle_lock() -> anyhow::Result<()> {
    use std::time::Duration;

    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "archive-lifecycle-lock";
    let mut inst = make_test_instance();
    inst.source_profile = profile.to_string();
    inst.status = Status::Stopped;
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
    let storage = Storage::new(profile, state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(inst);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let stored_archived = |id: &str| -> anyhow::Result<bool> {
        Ok(storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .expect("the stored row")
            .is_archived())
    };

    // Stands in for the send `aoe send` holds while it types: the archive waits for it.
    let send_lock = storage.acquire_instance_lifecycle_lock(&id)?;
    let archived_id = id.clone();
    let mut archive = tokio::spawn({
        let state = state.clone();
        async move {
            update_session_archive(
                State(state),
                Path(archived_id),
                Ok(Json(UpdateArchiveBody {
                    archived: true,
                    kill_pane: false,
                })),
            )
            .await
            .into_response()
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut archive)
            .await
            .is_err(),
        "the archive must be waiting on the lifecycle lock, not writing past it"
    );
    assert!(
        !stored_archived(&id)?,
        "the archive must wait for the in-flight send"
    );

    drop(send_lock);
    let response = tokio::time::timeout(Duration::from_secs(10), archive)
        .await
        .expect("the archive lands once the lock is free")
        .expect("archive request");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(stored_archived(&id)?);
    Ok(())
}

/// #5346: a stale client can archive a session after a peer completed its Trash. The locked
/// canonical row refuses it and leaves the flags Trash preserves for restore; an active
/// pinned row still archives and drops its pin.
#[tokio::test]
#[serial_test::serial]
async fn archive_refuses_trashed_row_and_keeps_preserved_flags() -> anyhow::Result<()> {
    use axum::body::to_bytes;

    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "archive-trashed";
    let mut trashed = make_test_instance();
    trashed.source_profile = profile.to_string();
    trashed.status = Status::Stopped;
    trashed.pinned_at = Some(crate::time::Timestamp::now());
    trashed.trash();
    let mut active = make_test_instance();
    active.source_profile = profile.to_string();
    active.status = Status::Stopped;
    active.pinned_at = Some(crate::time::Timestamp::now());
    let mut pending = make_test_instance();
    pending.source_profile = profile.to_string();
    pending.status = Status::Stopped;
    pending.try_acquire_lifecycle_reservation(
        crate::session::LifecycleOperation::Trash,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now()
            - Instance::LIFECYCLE_RESERVATION_TTL
            - crate::time::Duration::seconds(1),
    )?;
    pending.trash();
    assert!(pending.has_pending_trash());
    let (trashed_id, active_id, pending_id) =
        (trashed.id.clone(), active.id.clone(), pending.id.clone());
    let state = crate::server::test_support::build_test_app_state(vec![
        trashed.clone(),
        active.clone(),
        pending.clone(),
    ]);
    let storage = Storage::new(profile, state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(trashed);
        rows.push(active);
        rows.push(pending);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let set_archived = |id: String, archived: bool| {
        let state = state.clone();
        async move {
            update_session_archive(
                State(state),
                Path(id),
                Ok(Json(UpdateArchiveBody {
                    archived,
                    kill_pane: false,
                })),
            )
            .await
            .into_response()
        }
    };
    let stored = |id: &str| -> anyhow::Result<Instance> {
        Ok(storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .expect("the stored row"))
    };

    for archived in [true, false] {
        let response = set_archived(trashed_id.clone(), archived).await;
        assert_eq!(
            response.status(),
            StatusCode::CONFLICT,
            "archived={archived}"
        );
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
        assert_eq!(body["error"], "session_trashed", "archived={archived}");
        let row = stored(&trashed_id)?;
        assert!(row.is_trashed());
        assert!(!row.is_archived());
        assert!(row.pinned_at.is_some());
    }

    let response = set_archived(pending_id.clone(), true).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
    assert_eq!(body["error"], "trash_incomplete");
    assert!(!stored(&pending_id)?.is_archived());

    let response = set_archived(active_id.clone(), true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let row = stored(&active_id)?;
    assert!(row.is_archived());
    assert!(row.pinned_at.is_none());
    Ok(())
}

/// #4116: a group archive reaches the runtime as one archive per member, so the ordering
/// invariant the TUI's sorted multi-lock test pinned has no multi-lock holder left to speak
/// of. What replaced it: each member's stamp is gated by that member's own lifecycle lock,
/// and a member is never gated on a sibling's, so a group archive cannot close a lock cycle
/// in any order. One member a send holds waits alone while the rest of the group lands.
#[tokio::test]
#[serial_test::serial]
async fn group_archive_gates_each_member_on_its_own_lifecycle_lock() -> anyhow::Result<()> {
    use std::time::Duration;

    let _home = crate::session::test_support::isolate_app_dir();
    let profile = "group-archive-locks";
    let members: Vec<Instance> = (0..3)
        .map(|_| {
            let mut row = make_test_instance();
            row.source_profile = profile.to_string();
            row.status = Status::Stopped;
            row
        })
        .collect();
    let ids: Vec<String> = members.iter().map(|row| row.id.clone()).collect();
    let (sending, free) = ids.split_at(1);
    let (sending, free) = (sending[0].clone(), free.to_vec());
    let state = crate::server::test_support::build_test_app_state(members.clone());
    let storage = Storage::new(profile, state.file_watch.clone())?;
    storage.update(|rows, _| {
        *rows = members;
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    let archived = |id: &str| -> anyhow::Result<bool> {
        Ok(storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .expect("the stored row")
            .is_archived())
    };
    let archive_task = |id: &str| {
        let state = state.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            update_session_archive(
                State(state),
                Path(id),
                Ok(Json(UpdateArchiveBody {
                    archived: true,
                    kill_pane: false,
                })),
            )
            .await
            .into_response()
        })
    };

    let send_lock = storage.acquire_instance_lifecycle_lock(&sending)?;
    let mut waiting = archive_task(&sending);
    let mut group: Vec<(String, tokio::task::JoinHandle<axum::response::Response>)> = free
        .iter()
        .map(|id| (id.clone(), archive_task(id)))
        .collect();
    for (id, member) in group.drain(..) {
        let response = tokio::time::timeout(Duration::from_secs(10), member)
            .await
            .unwrap_or_else(|_| panic!("{id}: a member must not wait on a sibling's lock"))
            .expect("archive request");
        assert_eq!(response.status(), StatusCode::OK, "{id}");
        assert!(archived(&id)?, "{id}");
    }
    assert!(
        !archived(&sending)?,
        "the member a send holds must wait for its own lock"
    );

    drop(send_lock);
    let response = tokio::time::timeout(Duration::from_secs(10), &mut waiting)
        .await
        .expect("the held member lands once its lock is free")
        .expect("archive request");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(archived(&sending)?);
    Ok(())
}

// ── validate_diff_path: security regression tests ──────────────────────────
//
// Regression for a path-traversal vulnerability in the first cut of the
// `/api/sessions/{id}/diff/file?path=...` endpoint. Any authenticated user
// could pass `?path=/etc/passwd` or `?path=../../etc/shadow` and have the
// server dump the file contents in a diff response. The validator must
// reject absolute paths, parent-dir traversal, and any path that isn't in
// the set of actually-changed files.

use crate::git::diff::{DiffFile, FileStatus};
use std::path::PathBuf;
use tempfile::TempDir;

fn changed(paths: &[&str]) -> Vec<DiffFile> {
    paths
        .iter()
        .map(|p| DiffFile {
            path: PathBuf::from(p),
            old_path: None,
            status: FileStatus::Modified,
            additions: 0,
            deletions: 0,
        })
        .collect()
}

/// An in-repo file that exists but is not in the changed set is accepted for the
/// full-file fallback (#1810), flagged `is_changed = false`. A changed file
/// deleted from disk stays diffable, so the validator falls back to the
/// non-canonical path when `canonicalize()` fails. A file neither changed nor
/// on disk has nothing to show.
#[test]
fn validate_diff_path_rejects_unsafe_and_classifies_in_repo_files() {
    {
        let dir = TempDir::new().unwrap();
        for path in [
            "/etc/passwd",
            "../../etc/passwd",
            "src/../../etc/passwd",
            "",
        ] {
            let err = validate_diff_path(
                dir.path(),
                std::path::Path::new(path),
                &changed(&["src/main.rs"]),
            )
            .unwrap_err();
            assert_eq!(err.0, StatusCode::BAD_REQUEST, "path={path:?}");
        }
    }
    {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("existing.txt"), "hello").unwrap();
        std::fs::write(dir.path().join("changed.txt"), "hello").unwrap();

        // (requested path, changed set, expected is_changed)
        for (path, changed_set, expected) in [
            ("existing.txt", &["src/main.rs"][..], false),
            ("changed.txt", &["changed.txt"][..], true),
            ("deleted.txt", &["deleted.txt"][..], true),
        ] {
            let (_, is_changed) = validate_diff_path(
                dir.path(),
                std::path::Path::new(path),
                &changed(changed_set),
            )
            .unwrap_or_else(|e| panic!("{path} should validate, got {:?}", e.0));
            assert_eq!(is_changed, expected, "path={path}");
        }

        let err = validate_diff_path(
            dir.path(),
            std::path::Path::new("ghost.txt"),
            &changed(&["src/main.rs"]),
        )
        .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    }
}

#[test]
fn truncate_title_truncates_on_character_boundaries() {
    // (input, limit, expected)
    for (input, limit, expected) in [
        ("hello", 10, "hello"),
        ("hello", 5, "hello"),
        ("abcdefghij", 5, "abcd\u{2026}"),
        // Each snowman is 3 bytes and 1 char, so the split must be by character.
        (
            "\u{2603}\u{2603}\u{2603}\u{2603}\u{2603}",
            3,
            "\u{2603}\u{2603}\u{2026}",
        ),
    ] {
        let out = truncate_title(input, limit);
        assert_eq!(out, expected, "input={input} limit={limit}");
        assert!(out.chars().count() <= limit);
    }
}

fn step(
    id: &str,
    title: &str,
    status: crate::acp::state::PlanStepStatus,
) -> crate::acp::state::PlanStep {
    crate::acp::state::PlanStep {
        id: id.into(),
        title: title.into(),
        detail: None,
        status,
    }
}

#[test]
fn plan_summary_counts_done_and_picks_the_first_non_done_step() {
    use crate::acp::state::PlanStepStatus::*;

    // (steps, expected total, completed, current step title)
    let cases: Vec<(Vec<_>, u32, u32, Option<&str>)> = vec![
        (
            vec![
                step("a", "alpha", Done),
                step("b", "beta", Done),
                step("c", "gamma", InProgress),
                step("d", "delta", Pending),
            ],
            4,
            2,
            Some("gamma"),
        ),
        // The first non-Done wins even when a later step is InProgress,
        // matching the helper's `find(..)`.
        (
            vec![
                step("a", "alpha", Done),
                step("b", "beta", Pending),
                step("c", "gamma", InProgress),
            ],
            3,
            1,
            Some("beta"),
        ),
        (
            vec![step("a", "alpha", Done), step("b", "beta", Done)],
            2,
            2,
            None,
        ),
        (vec![], 0, 0, None),
    ];

    for (steps, total, completed, current) in cases {
        let plan = crate::acp::state::Plan {
            plan_id: "p1".into(),
            version: 1,
            steps,
        };
        let s = plan_summary_from_plan(plan);
        assert_eq!(s.total, total);
        assert_eq!(s.completed, completed);
        assert_eq!(s.current_step_title.as_deref(), current);
    }
}
/// #4919: a structured worker is bound to its launch profile, so a profile move
/// stops it even though the cwd stays put; a title-only edit leaves it running.
#[tokio::test]
#[serial_test::serial]
async fn rename_session_quiesces_structured_worker_only_on_profile_move() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| {
        c.session
            .agent_acp_cmd
            .insert("bridge".into(), "bridge acp".into());
    })?;
    for (profile, alias) in [("rename-source", "/clear"), ("rename-target", "/new")] {
        let dir = crate::session::get_app_dir()?
            .join("profiles")
            .join(profile);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("config.toml"),
            format!("[session.agent_clear_alias]\nbridge = \"{alias}\"\n"),
        )?;
    }
    let cases = [
        ("profile-move", Some("rename-target"), false),
        ("title-only", None, true),
    ];
    for (id, profile, worker_survives) in cases {
        let mut inst = Instance::new("Before", &format!("/tmp/{id}"));
        inst.id = id.into();
        inst.tool = "bridge".into();
        inst.source_profile = "rename-source".into();
        inst.status = Status::Idle;
        inst.view = crate::session::View::Structured;
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let source = Storage::new("rename-source", state.file_watch.clone())?;
        source.update(|rows, _| {
            *rows = vec![inst];
            Ok(())
        })?;
        Storage::new("rename-target", state.file_watch.clone())?;
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.test_insert_worker(id).await;

        assert_eq!(
            project_current(&state).await[0].agent_profile.clear_aliases,
            ["/clear"]
        );
        let response = rename_session(
            State(state.clone()),
            Path(id.to_string()),
            Ok(Json(RenameSessionBody {
                title: profile.is_none().then(|| "After".to_string()),
                group: None,
                profile: profile.map(str::to_string),
                rename_branch: false,
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK, "{id}");
        assert_eq!(
            state.acp_supervisor.is_running(id).await,
            worker_survives,
            "{id}"
        );
        if profile.is_some() {
            let commands = state
                .acp_supervisor
                .test_insert_worker_cmd_recording(id)
                .await;
            let _live = crate::acp::supervisor::test_support::save_agent_record(id, "bridge", true);
            assert_eq!(
                project_current(&state).await[0].agent_profile.clear_aliases,
                ["/new"]
            );
            state
                .session_service
                .send_turn(
                    &crate::server::session_service::SessionCaller::User,
                    id,
                    crate::server::session_service::SendTurnRequest {
                        resume_authority:
                            crate::process::worker_registry::ResumeAuthority::Automatic,
                        text: "/new",
                        attachments: &[],
                        woke_idle_dormant: false,
                        prompt_ids: Vec::new(),
                        synthesized: false,
                        origin_session: None,
                        no_revive: false,
                        origin: crate::daemon::PromptOrigin::Unknown,
                    },
                )
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            state.acp_supervisor.test_flush_worker_commands(id).await;
            assert_eq!(*commands.lock().unwrap(), ["reset_session"]);
            crate::process::worker_registry::delete(id)?;
        }
    }
    Ok(())
}

/// #4919: a worker whose retirement is not proven blocks the profile move.
#[tokio::test]
#[serial_test::serial]
async fn rename_session_refuses_profile_move_while_worker_retirement_is_unproven(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = Instance::new("Before", "/tmp/stopping");
    inst.id = "stopping".into();
    inst.source_profile = "rename-source".into();
    inst.status = Status::Idle;
    inst.view = crate::session::View::Structured;
    let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
    let source = Storage::new("rename-source", state.file_watch.clone())?;
    source.update(|rows, _| {
        *rows = vec![inst];
        Ok(())
    })?;
    let target = Storage::new("rename-target", state.file_watch.clone())?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    state.acp_supervisor.test_hold_stopping("stopping");

    let response = rename_session(
        State(state.clone()),
        Path("stopping".to_string()),
        Ok(Json(RenameSessionBody {
            title: None,
            group: None,
            profile: Some("rename-target".into()),
            rename_branch: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body["error"], "worker_shutdown_failed");
    assert!(source.load()?.iter().any(|row| row.id == "stopping"));
    assert!(target.load()?.is_empty());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn composed_rename_receipt_contains_complete_source_and_target_profiles() -> anyhow::Result<()>
{
    let _home = crate::session::test_support::isolate_app_dir();
    let mut moving = Instance::new("Before", "/tmp/rename-moving");
    moving.source_profile = "rename-source".into();
    moving.group_path = "old".into();
    moving.status = Status::Stopped;
    let id = moving.id.clone();
    let source_peer = Instance::new("source peer", "/tmp/rename-source-peer");
    let source_peer_id = source_peer.id.clone();
    let target_peer = Instance::new("target peer", "/tmp/rename-target-peer");
    let target_peer_id = target_peer.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![moving.clone()]);
    let source = Storage::new("rename-source", state.file_watch.clone())?;
    source.update(|rows, _| {
        *rows = vec![moving, source_peer];
        Ok(())
    })?;
    let target = Storage::new("rename-target", state.file_watch.clone())?;
    target.update(|rows, _| {
        *rows = vec![target_peer];
        Ok(())
    })?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let response = rename_session(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(RenameSessionBody {
            title: Some("After".into()),
            group: Some("parent/destination".into()),
            profile: Some("rename-target".into()),
            rename_branch: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let epoch = response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER]
        .to_str()?
        .to_owned();
    let revision: u64 = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
        .to_str()?
        .parse()?;
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body["title"], "After");
    assert_eq!(body["profile"], "rename-target");
    assert_eq!(body["outcome"]["warnings"], serde_json::json!([]));
    assert!(!source.load()?.iter().any(|row| row.id == id));
    let target_rows = target.load()?;
    let moved = target_rows.iter().find(|row| row.id == id).unwrap();
    assert_eq!(moved.title, "After");
    assert_eq!(moved.group_path, "parent/destination");
    let snapshot = state.runtime.snapshot(&state).await?;
    assert_eq!(snapshot.value.cursor.epoch, epoch);
    assert!(snapshot.value.cursor.revision >= revision);
    for peer in [&source_peer_id, &target_peer_id] {
        assert!(snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|row| &row.id == peer));
    }
    let published = snapshot
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(published.title, "After");
    assert_eq!(published.profile, "rename-target");
    let target_profile = snapshot
        .value
        .contents
        .profiles
        .iter()
        .find(|profile| profile.name == "rename-target")
        .unwrap();
    assert!(target_profile
        .groups
        .iter()
        .any(|group| group.path == "parent"));
    assert!(target_profile
        .groups
        .iter()
        .any(|group| group.path == "parent/destination"));
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn composed_group_only_rename_preserves_authoritative_title_and_peer_fields(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut stale = Instance::new("stale title", "/tmp/rename-authoritative");
    stale.source_profile = "default".into();
    let id = stale.id.clone();
    let mut durable = stale.clone();
    durable.title = "durable title".into();
    durable.pin();
    let (storage, state) = build_rename_test_state(vec![durable], vec![stale]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let response = rename_session(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(RenameSessionBody {
            title: None,
            group: Some("assigned".into()),
            profile: None,
            rename_branch: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let row = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(row.title, "durable title");
    assert_eq!(row.group_path, "assigned");
    assert!(row.is_pinned());
    let snapshot = state.runtime.snapshot(&state).await?;
    let published = snapshot
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(published.title, "durable title");
    Ok(())
}

fn moved_worktree_fixture() -> anyhow::Result<(
    tempfile::TempDir,
    Instance,
    std::path::PathBuf,
    std::fs::Metadata,
)> {
    let root = tempfile::tempdir()?;
    let base = root.path().canonicalize()?;
    let main = base.join("repo");
    let old_parent = base.join("old-parent");
    std::fs::create_dir(&old_parent)?;
    let recorded = old_parent.join("recorded");
    let moved = base.join("moved");
    let repo = git2::Repository::init(&main)?;
    let signature = git2::Signature::now("Test", "test@example.com")?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    let git = crate::git::GitWorktree::new(main.clone())?;
    git.create_worktree("recorded", &recorded, true, None)?;
    let original_mount = std::fs::File::open(&recorded)?.metadata()?;
    git.move_worktree(&recorded, &moved)?;
    std::fs::remove_dir(&old_parent)?;
    std::fs::write(&old_parent, b"no longer a directory")?;
    let mut row = Instance::new("Managed checkout", recorded.to_str().unwrap());
    row.status = Status::Idle;
    row.worktree_info = Some(worktree("recorded", main.to_string_lossy(), None));
    Ok((root, row, moved, original_mount))
}

#[tokio::test]
#[serial_test::serial]
#[cfg(unix)]
async fn set_worktree_name_quiesces_worker_on_recovered_branch_only_edit() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(false);
    let (root, mut row, moved, original_mount) = moved_worktree_fixture()?;
    let main = std::path::PathBuf::from(&row.worktree_info.as_ref().unwrap().main_repo_path);
    let main_alias = root.path().join("repo-alias");
    std::os::unix::fs::symlink(&main, &main_alias)?;
    row.worktree_info.as_mut().unwrap().main_repo_path = main_alias.to_str().unwrap().into();
    let decoy_path = root.path().join("decoy");
    let decoy = git2::Repository::clone(main.to_str().unwrap(), &decoy_path)?;
    decoy.branch("recorded", &decoy.head()?.peel_to_commit()?, false)?;
    let ambient_id = root.path().join("ambient-id");
    let _docker = crate::session::test_support::install_login_shell_path_command(
        root.path(),
        "docker",
        &format!(
            "#!/bin/sh\nif [ -f {path} ]; then cat {path}; else echo 'Error: No such container' >&2; exit 1; fi\n",
            path = shell_words::quote(ambient_id.to_str().unwrap()),
        ),
    );
    crate::session::config::update_config(|config| {
        config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
    })?;
    let (pin, calls) =
        crate::session::test_support::fake_sandbox_pin(root.path(), "pinned-id", 0, "");
    let runtime_state = root.path().join("runtime-state");
    std::fs::write(&runtime_state, "true")?;
    std::fs::write(
        &pin.runtime.program,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> runtime-calls\ncase \"$4\" in '{{.Id}}') echo pinned-id;; '{{.State.Running}}') cat runtime-state;; esac\nif [ \"$1\" = rm ]; then\n  if [ -f late-target ]; then ln -s \"$(cat late-target)\" claimant; fi\n  if [ -f replace-checkout ]; then mv moved saved-checkout && mkdir moved; fi\nfi\n",
    )?;
    row.sandbox_pin = Some(pin);
    let (dev, ino) = crate::process::metadata_identity(&original_mount);
    row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
        "enabled": true,
        "container_id": "pinned-id",
        "image": "fixture",
        "container_name": "fixture",
        "workspace_root_identity": { "dev": dev, "ino": ino },
    }))?);
    row.view = crate::session::View::Structured;
    let id = row.id.clone();
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
    let claimant = root.path().join("claimant");
    storage.update(|rows, _| {
        rows.push(Instance::new("Late claimant", claimant.to_str().unwrap()));
        Ok(())
    })?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let edit = |rename_branch| {
        set_worktree_name(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SetWorktreeNameBody {
                name: "moved".into(),
                rename_branch,
                expected_profile: Some("default".into()),
            })),
        )
    };
    let before = std::fs::read(storage.sessions_path())?;
    state.acp_supervisor.test_insert_worker(&id).await;
    assert!(state.acp_supervisor.is_running(&id).await);
    let no_op = edit(false).await.into_response();
    assert_eq!(
        no_op.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::WorktreeNameUnchanged.as_str()
    );
    assert!(state.acp_supervisor.is_running(&id).await);
    assert!(
        !calls.exists(),
        "no-op must not probe or discard the sandbox"
    );
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    let held = edit(true).await.into_response();
    assert_eq!(
        held.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::SessionRunning.as_str()
    );
    assert!(std::fs::read_to_string(&calls)?
        .ends_with("container inspect -f {{.State.Running}} pinned-id\n"));
    assert!(state.acp_supervisor.is_running(&id).await);
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(
        git2::Repository::open(&moved)?.head()?.shorthand()?,
        "recorded"
    );

    std::fs::write(&runtime_state, "false")?;
    std::fs::write(&ambient_id, "replacement")?;
    let replacement = edit(true).await.into_response();
    assert_eq!(
        replacement.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::WorktreeEditConflict.as_str()
    );
    std::fs::remove_file(ambient_id)?;
    let repo = git2::Repository::open(&main)?;
    repo.branch("moved", &repo.head()?.peel_to_commit()?, false)?;
    let conflict = edit(true).await.into_response();
    assert_eq!(
        conflict.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::WorktreeEditConflict.as_str()
    );
    repo.find_branch("moved", git2::BranchType::Local)?
        .delete()?;
    {
        let alias = main_alias.clone();
        *super::rename::AFTER_WORKTREE_OBSERVATION.lock().unwrap() = Some((
            id.clone(),
            Box::new(move || {
                std::fs::remove_file(&alias).unwrap();
                std::os::unix::fs::symlink(decoy_path, alias).unwrap();
            }),
        ));
    }
    let retargeted = edit(true).await.into_response();
    let retargeted = assert_response_status(
        retargeted,
        StatusCode::CONFLICT,
        "main repository retargeted",
    )
    .await;
    let body = axum::body::to_bytes(retargeted.into_body(), usize::MAX).await?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body)?["error"],
        "superseded"
    );
    assert!(decoy
        .find_branch("recorded", git2::BranchType::Local)
        .is_ok());
    assert!(decoy.find_branch("moved", git2::BranchType::Local).is_err());
    assert_eq!(
        git2::Repository::open(&moved)?.head()?.shorthand()?,
        "recorded"
    );
    std::fs::remove_file(&main_alias)?;
    std::os::unix::fs::symlink(&main, &main_alias)?;
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert!(state.acp_supervisor.is_running(&id).await);
    assert!(!std::fs::read_to_string(&calls)?
        .lines()
        .any(|line| line.starts_with("rm ")));
    for (marker, code) in [
        ("late-target", "worktree_edit_failed"),
        ("replace-checkout", "superseded"),
    ] {
        let marker = root.path().join(marker);
        std::fs::write(&marker, moved.to_str().unwrap())?;
        let refused = edit(true).await.into_response();
        let refused = assert_response_status(refused, StatusCode::CONFLICT, code).await;
        let body = axum::body::to_bytes(refused.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["error"], code);
        assert!(body["message"]
            .as_str()
            .unwrap()
            .contains("The stopped sandbox was removed"));
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        if code == "superseded" {
            std::fs::remove_dir(&moved)?;
            std::fs::rename(root.path().join("saved-checkout"), &moved)?;
        } else {
            std::fs::remove_file(&claimant)?;
        }
        std::fs::remove_file(marker)?;
        assert_eq!(
            git2::Repository::open(&moved)?.head()?.shorthand()?,
            "recorded"
        );
        assert!(!state.acp_supervisor.is_running(&id).await);
        state.acp_supervisor.test_insert_worker(&id).await;
    }
    let response = edit(true).await.into_response();
    let response =
        assert_response_status(response, StatusCode::OK, "recovered branch-only edit").await;
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["outcome"]["new_path"], moved.to_str().unwrap());
    assert_eq!(body["outcome"]["new_branch"], "moved");
    assert_eq!(
        git2::Repository::open(&moved)?.head()?.shorthand()?,
        "moved"
    );
    assert_eq!(storage.load()?[0].project_path, moved.to_str().unwrap());
    assert!(
        !state.acp_supervisor.is_running(&id).await,
        "worker still holds the old cwd"
    );
    let log = std::fs::read_to_string(calls)?;
    assert_eq!(
        log.lines()
            .filter(|line| line.starts_with("rm "))
            .collect::<Vec<_>>(),
        ["rm -v pinned-id"; 3]
    );
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
#[cfg(unix)]
async fn set_worktree_name_refuses_recovered_checkout_claimed_in_another_profile(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(false);
    let (root, mut row, moved, _) = moved_worktree_fixture()?;
    row.status = Status::Stopped;
    let id = row.id.clone();
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
    let alias = root.path().join("alias");
    let nested = moved.join("nested");
    std::fs::create_dir(&nested)?;
    std::os::unix::fs::symlink(nested, &alias)?;
    let other = Storage::new_unwatched("another-profile")?;
    other.update(|rows, _| {
        rows.push(Instance::new("Existing claimant", alias.to_str().unwrap()));
        Ok(())
    })?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let profile = other.sessions_path().parent().unwrap();
    let external = root.path().join("external-registry");
    std::fs::rename(profile, &external)?;
    std::os::unix::fs::symlink(&external, profile)?;
    let before = std::fs::read(storage.sessions_path())?;
    let peer = std::fs::read(other.sessions_path())?;
    let response = set_worktree_name(
        State(state),
        Path(id),
        Ok(Json(SetWorktreeNameBody {
            name: "new-name".into(),
            rename_branch: true,
            expected_profile: Some("default".into()),
        })),
    )
    .await
    .into_response();
    assert_response_status(response, StatusCode::CONFLICT, "cross-profile claim").await;
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(std::fs::read(other.sessions_path())?, peer);
    assert_eq!(
        git2::Repository::open(&moved)?.head()?.shorthand()?,
        "recorded"
    );
    assert!(!moved.with_file_name("new-name").exists());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
#[cfg(unix)]
async fn set_worktree_name_revalidates_claims_observed_without_global_exclusion(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(false);
    for mode in ["new row", "late alias", "stalled registry"] {
        let late_alias = mode == "late alias";
        let (root, mut row, moved, _) = moved_worktree_fixture()?;
        row.status = Status::Stopped;
        if late_alias {
            row.view = crate::session::View::Structured;
        }
        let id = row.id.clone();
        let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
        let peer = Storage::new_unwatched("another-profile")?;
        peer.update(|rows, _| {
            rows.clear();
            if late_alias {
                rows.push(Instance::new(
                    "Dangling claimant",
                    root.path().join("alias").to_str().unwrap(),
                ));
            }
            Ok(())
        })?;
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let before = std::fs::read(storage.sessions_path())?;
        let namespace = state.profile_namespace.clone();
        let checkout = moved.clone();
        let alias = root.path().join("alias");
        let hold = if mode == "stalled registry" {
            Some(crate::server::alias_io::held::Hold::install(
                "default",
                "set-worktree-name-claims",
            ))
        } else {
            None
        };
        if late_alias {
            state.acp_supervisor.test_insert_worker(&id).await;
            *super::rename::BEFORE_RECOVERED_COMMIT.lock().unwrap() = Some((
                id.clone(),
                Box::new(move || std::os::unix::fs::symlink(checkout, alias).unwrap()),
            ));
        } else if hold.is_none() {
            *super::rename::AFTER_WORKTREE_OBSERVATION.lock().unwrap() = Some((
                id.clone(),
                Box::new(move || {
                    let _namespace = namespace
                        .try_write()
                        .expect("probe must not hold the namespace");
                    let _identity = crate::session::try_acquire_session_identity_lock()
                        .unwrap()
                        .expect("probe must not hold identity exclusion");
                    peer.update(|rows, _| {
                        rows.push(Instance::new("New claimant", checkout.to_str().unwrap()));
                        Ok(())
                    })
                    .unwrap();
                }),
            ));
        }
        let response = set_worktree_name(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SetWorktreeNameBody {
                name: "new-name".into(),
                rename_branch: true,
                expected_profile: Some("default".into()),
            })),
        )
        .await
        .into_response();
        if let Some(hold) = hold {
            hold.wait_entered();
            assert_response_status(
                response,
                StatusCode::SERVICE_UNAVAILABLE,
                "stalled registry",
            )
            .await;
            let _namespace = state.profile_namespace.try_write()?;
            assert!(crate::session::try_acquire_session_identity_lock()?.is_some());
            hold.release();
            crate::server::alias_io::wait_idle_for_test("default");
        } else {
            let response =
                assert_response_status(response, StatusCode::CONFLICT, "late claim").await;
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                crate::daemon::ApiErrorCode::WorktreeEditConflict.as_str()
            );
        }
        if late_alias {
            assert!(!state.acp_supervisor.is_running(&id).await);
        }
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        assert_eq!(
            git2::Repository::open(&moved)?.head()?.shorthand()?,
            "recorded"
        );
        assert!(!moved.with_file_name("new-name").exists());
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn tied_rename_persist_failure_reports_actual_git_effects_without_rollback(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let root = tempfile::tempdir()?;
    let main = root.path().join("main");
    let old = root.path().join("old");
    let new = root.path().join("new");
    let repo = git2::Repository::init(&main)?;
    let signature = git2::Signature::now("Test", "test@example.com")?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    crate::git::GitWorktree::new(main.clone())?.create_worktree("old", &old, true, None)?;
    std::fs::write(old.join("uncommitted"), b"preserved")?;
    let mut row = Instance::new("Old", old.to_str().unwrap());
    row.source_profile = "default".into();
    row.status = Status::Stopped;
    row.worktree_info = Some(worktree("old", main.to_string_lossy().into_owned(), None));
    let id = row.id.clone();
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let _failure = storage.fail_writes_for_test();
    let response = rename_session(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(RenameSessionBody {
            title: Some("New".into()),
            group: None,
            profile: None,
            rename_branch: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
    assert_eq!(body["error"], "persist_failed");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("not rolled back"));
    assert!(!old.exists());
    assert_eq!(std::fs::read(new.join("uncommitted"))?, b"preserved");
    assert_eq!(git2::Repository::open(&new)?.head()?.shorthand()?, "new");
    let durable = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(durable.title, "Old");
    assert_eq!(durable.project_path, old.to_string_lossy());
    assert_ne!(
        *state.canonical_health.read().await,
        crate::daemon::RuntimeHealth::Healthy
    );
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn composed_tied_rename_validates_target_before_git_and_publishes_actual_path(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let root = tempfile::tempdir()?;
    let main = root.path().join("main");
    let old = root.path().join("old");
    let new = root.path().join("new");
    let repo = git2::Repository::init(&main)?;
    let signature = git2::Signature::now("Test", "test@example.com")?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    crate::git::GitWorktree::new(main.clone())?.create_worktree("old", &old, true, None)?;
    std::fs::write(old.join("uncommitted"), b"retained")?;
    let mut moving = Instance::new("Old", old.to_str().unwrap());
    moving.source_profile = "rename-source".into();
    moving.status = Status::Stopped;
    moving.worktree_info = Some(worktree("old", main.to_string_lossy().into_owned(), None));
    let id = moving.id.clone();
    let duplicate = Instance::new("New", new.to_str().unwrap());
    let duplicate_id = duplicate.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![moving.clone()]);
    let source = Storage::new("rename-source", state.file_watch.clone())?;
    source.update(|rows, _| {
        rows.push(moving);
        Ok(())
    })?;
    let target = Storage::new("rename-target", state.file_watch.clone())?;
    target.update(|rows, _| {
        rows.push(duplicate);
        Ok(())
    })?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let request = || RenameSessionBody {
        title: Some("New".into()),
        group: Some("destination".into()),
        profile: Some("rename-target".into()),
        rename_branch: true,
    };
    let rejected = rename_session(State(state.clone()), Path(id.clone()), Ok(Json(request())))
        .await
        .into_response();
    assert_eq!(rejected.status(), StatusCode::CONFLICT);
    assert!(old.exists());
    assert!(!new.exists());
    assert_eq!(git2::Repository::open(&old)?.head()?.shorthand()?, "old");
    assert_eq!(
        source
            .load()?
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .title,
        "Old"
    );
    target.update(|rows, _| {
        rows.retain(|row| row.id != duplicate_id);
        Ok(())
    })?;
    let response = rename_session(State(state.clone()), Path(id.clone()), Ok(Json(request())))
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!old.exists());
    assert_eq!(std::fs::read(new.join("uncommitted"))?, b"retained");
    assert_eq!(git2::Repository::open(&new)?.head()?.shorthand()?, "new");
    assert!(!source.load()?.iter().any(|row| row.id == id));
    let rows = target.load()?;
    let moved = rows.iter().find(|row| row.id == id).unwrap();
    assert_eq!(moved.title, "New");
    assert_eq!(moved.project_path, new.to_string_lossy());
    assert_eq!(moved.group_path, "destination");
    assert_eq!(moved.worktree_info.as_ref().unwrap().branch, "new");
    let snapshot = state.runtime.snapshot(&state).await?;
    let published = snapshot
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(published.project_path, new.to_string_lossy());
    assert_eq!(published.profile, "rename-target");
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn attach_receipt_preserves_added_repo_metadata_and_complete_peer_publication(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let root = tempfile::tempdir()?;
    let main = root.path().join("main");
    let added = root.path().join("frontend");
    for path in [&main, &added] {
        let repo = git2::Repository::init(path)?;
        let signature = git2::Signature::now("Test", "test@example.com")?;
        let tree = repo.find_tree(repo.index()?.write_tree()?)?;
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    }
    let old = root.path().join("primary-worktree");
    crate::git::GitWorktree::new(main.clone())?.create_worktree(
        "attach-branch",
        &old,
        true,
        None,
    )?;
    let mut row = Instance::new("Attach receipt", old.to_str().unwrap());
    row.source_profile = "default".into();
    row.status = Status::Stopped;
    row.worktree_info = Some(worktree(
        "attach-branch",
        main.to_string_lossy().into_owned(),
        None,
    ));
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("default", state.file_watch.clone())?;
    let peer = Instance::new("peer", "/tmp/attach-receipt-peer");
    let peer_id = peer.id.clone();
    storage.update(|rows, _| {
        *rows = vec![row, peer];
        Ok(())
    })?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let response = attach_session_project(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(AttachProjectBody {
            project: added.to_string_lossy().into_owned(),
            attach_existing_branch: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .contains_key(crate::daemon::RUNTIME_EPOCH_HEADER));
    assert!(response
        .headers()
        .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
    let outcome = &body["outcome"];
    assert_eq!(outcome["attached"]["name"], "frontend");
    assert_eq!(outcome["attached"]["branch"], "attach-branch");
    assert_eq!(outcome["attached"]["branch_created"], true);
    assert_eq!(outcome["worker"]["status"], "not_running");
    let new_path = outcome["attached"]["moved_to"].as_str().unwrap();
    assert_eq!(body["project_path"], new_path);
    assert!(std::path::Path::new(outcome["attached"]["worktree_path"].as_str().unwrap()).exists());
    let durable = storage
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(durable.project_path, new_path);
    assert_eq!(durable.workspace_info.as_ref().unwrap().repos.len(), 2);
    assert!(durable.worktree_info.is_none());
    let snapshot = state.runtime.snapshot(&state).await?;
    assert!(snapshot
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == peer_id));
    assert_eq!(
        snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .project_path,
        new_path
    );
    Ok(())
}

// --- persist_session_update (the persist-first contract from #1589) ---
//
// The session-mutation PATCH handlers route every write through this helper and
// only touch memory after it returns `Ok`. Full-handler coverage is impractical
// (AppState has no test constructor), so these lock its two guarantees: a
// success durably writes, and every storage failure surfaces as `Err`.

#[tokio::test]
#[serial_test::serial]
async fn rename_rejects_missing_authoritative_row_without_synthesizing_it() {
    let _home = crate::session::test_support::isolate_app_dir();
    let stale = Instance::new("Old title", "/tmp/missing-authoritative");
    let id = stale.id.clone();
    let (storage, state) = build_rename_test_state(Vec::new(), vec![stale]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let response = rename_session(
        State(state),
        Path(id),
        Ok(Json(RenameSessionBody {
            title: Some("New title".into()),
            group: None,
            profile: None,
            rename_branch: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(storage.load().unwrap().is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn persist_session_update_surfaces_storage_error() {
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    let _ = crate::session::get_app_dir().expect("isolated app dir");

    let profile = "persist-failure";
    // Make `sessions.json` a directory so the store's `read_to_string`
    // during `update` fails, forcing the write path to error.
    let dir = crate::session::get_profile_dir(profile).unwrap();
    std::fs::create_dir_all(dir.join("sessions.json")).unwrap();

    let result = persist_session_update(
        profile.to_string(),
        "test",
        crate::file_watch::FileWatchService::noop(),
        |_instances| {},
    )
    .await;
    assert!(result.is_err(), "a storage failure must surface as Err");
}

#[tokio::test]
#[serial_test::serial]
async fn group_move_rechecks_the_choice_against_the_stored_rows() -> anyhow::Result<()> {
    use crate::daemon::{ApiErrorCode, GroupLocation, RUNTIME_EPOCH_HEADER};
    use crate::server::test_support::{build_test_app_state, refresh_canonical_metadata_for_test};

    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("Selected", "/tmp/group-move");
    row.source_profile = "default".into();
    let mut peer = Instance::new("Other", "/tmp/group-peer");
    peer.source_profile = "default".into();
    let id = row.id.clone();
    let storage = Storage::new_unwatched("default")?;
    storage.update(|rows, groups| {
        rows.extend([row.clone(), peer.clone()]);
        groups.push(crate::session::Group::new("existing", "existing"));
        Ok(())
    })?;
    let state = build_test_app_state(vec![row, peer]);
    refresh_canonical_metadata_for_test(&state).await;
    let snapshot = state.runtime.publish(&state).await?;
    assert!(snapshot
        .value
        .contents
        .sessions
        .iter()
        .any(|row| row.id == id && row.title == "Selected"));
    storage.update(|rows, _| {
        rows[0].title = "Renamed on disk".into();
        rows[1].title = "Selected".into();
        Ok(())
    })?;
    let groups = storage.sessions_path().with_file_name("groups.json");
    let before = (
        std::fs::read(storage.sessions_path())?,
        std::fs::read(&groups)?,
    );
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(RUNTIME_EPOCH_HEADER, snapshot.value.cursor.epoch.parse()?);

    let refusal = update_session_group(
        State(state),
        Path(id),
        headers,
        Ok(Json(UpdateGroupBody::Move {
            destination: GroupLocation {
                profile: "default".into(),
                path: "team/new".into(),
            },
            identifier: "Selected".into(),
        })),
    )
    .await
    .into_response();

    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert_eq!(
        refusal.headers()["aoe-error-code"],
        ApiErrorCode::StaleTarget.as_str()
    );
    assert_eq!(
        (
            std::fs::read(storage.sessions_path())?,
            std::fs::read(&groups)?
        ),
        before
    );
    Ok(())
}

// --- #2066: web-API on_create hook trust + execution ---

/// Write `.agent-of-empires/config.toml` with the given `on_create` hooks
/// into a fresh project dir. Returns the dir so the caller keeps it alive.
fn project_with_on_create_hooks(commands: &[&str]) -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let cfg_dir = project.path().join(".agent-of-empires");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let list = commands
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!("[hooks]\non_create = [{list}]\n"),
    )
    .unwrap();
    project
}

/// The fingerprint a TUI client presents when the user approves the exact
/// configuration the daemon reviewed. `trust_hooks: true` is only honoured
/// alongside a matching review, so the caller must recompute it over the same
/// served profile's base hooks and the repo state the daemon will read.
fn reviewed_creation_trust(
    profile: &str,
    project_path: &std::path::Path,
) -> crate::daemon::CreationTrustFingerprint {
    let base = crate::session::resolve_config(profile)
        .expect("served profile config")
        .hooks;
    let trust = crate::session::config::repo_config::check_repo_trust(project_path)
        .expect("repo trust state");
    crate::session::config::repo_config::creation_trust_fingerprint(&base, &trust)
}

#[test]
#[serial_test::serial]
fn resolve_hook_plan_refuses_untrusted_repo_hooks_until_trusted() {
    // #2066: the web API used to skip hooks entirely. The plan must refuse an
    // untrusted repo with hooks unless trust_hooks is passed, so the caller can
    // prompt rather than silently get an un-bootstrapped worktree.
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    let _app_dir = crate::session::get_app_dir().expect("isolated app dir");
    let project = project_with_on_create_hooks(&["bash scripts/setup-worktree.sh"]);
    // Approval trusts the whole hooks hash, so the refusal must surface
    // every hook type, not just on_create.
    std::fs::write(
        project.path().join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"bash scripts/setup-worktree.sh\"]\non_launch = [\"npm start\"]\non_destroy = [\"rm -rf /tmp/seed\"]\n",
    )
    .unwrap();

    let err = resolve_create_hook_plan(
        "default",
        &crate::session::resolve_config("default").unwrap().hooks,
        project.path(),
        false,
        None,
        None,
    )
    .expect_err("untrusted hooks must be refused");
    let needs_trust = err
        .downcast_ref::<HooksNeedTrust>()
        .expect("error must be HooksNeedTrust");
    assert_eq!(
        needs_trust.on_create,
        vec!["bash scripts/setup-worktree.sh".to_string()],
        "the refused error must carry the commands for the prompt"
    );
    assert_eq!(
        needs_trust.on_launch,
        vec!["npm start".to_string()],
        "approval also trusts on_launch, so the prompt must show it"
    );
    assert_eq!(needs_trust.on_destroy, vec!["rm -rf /tmp/seed".to_string()]);
    assert!(!needs_trust.needs_mcp_trust);
}

#[test]
#[serial_test::serial]
fn skipping_on_create_reports_only_commands_it_skipped() {
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    let project = tempfile::tempdir().unwrap();
    let with_create = crate::session::HooksConfig {
        on_create: vec!["echo setup".into()],
        ..Default::default()
    };
    let launch_only = crate::session::HooksConfig {
        on_launch: vec!["echo launch".into()],
        ..Default::default()
    };
    for (base, skip, skipped, runs) in [
        (&with_create, true, true, vec![]),
        (&with_create, false, false, vec!["echo setup"]),
        (&launch_only, true, false, vec![]),
    ] {
        let mut plan =
            resolve_create_hook_plan("default", base, project.path(), false, None, None).unwrap();
        assert_eq!(
            plan.apply_skip_on_create(skip),
            skipped,
            "{base:?} skip={skip}"
        );
        assert_eq!(plan.on_create(), runs, "{base:?} skip={skip}");
    }
}

#[test]
#[serial_test::serial]
fn resolve_hook_plan_distinguishes_approval_from_skip() {
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    let _app_dir = crate::session::get_app_dir().expect("isolated app dir");
    let project = project_with_on_create_hooks(&["echo hi"]);
    let base = crate::session::HooksConfig {
        on_create: vec!["echo global".into()],
        ..Default::default()
    };
    let skipped =
        resolve_create_hook_plan("default", &base, project.path(), false, Some(false), None)
            .unwrap();
    assert_eq!(skipped.on_create(), vec!["echo global"]);
    assert!(skipped.trust_write.is_none());

    assert!(
        resolve_create_hook_plan("default", &base, project.path(), false, Some(true), None)
            .is_err()
    );
    let trust = crate::session::config::repo_config::check_repo_trust(project.path()).unwrap();
    let review = crate::session::config::repo_config::creation_trust_fingerprint(&base, &trust);
    let plan = resolve_create_hook_plan(
        "default",
        &base,
        project.path(),
        false,
        Some(true),
        Some(&review),
    )
    .expect("a matching reviewed fingerprint approves trust");
    assert_eq!(plan.on_create(), vec!["echo hi".to_string()]);
    let (hooks_hash, mcp_hash) = plan
        .trust_write
        .expect("a newly-approved repo must record trust");
    assert!(hooks_hash.is_some(), "hooks hash must be recorded");
    assert!(mcp_hash.is_none(), "no .mcp.json means no mcp hash");

    crate::session::config::repo_config::trust_repo(
        project.path(),
        hooks_hash.as_deref(),
        mcp_hash.as_deref(),
    )
    .unwrap();
    let plan2 =
        resolve_create_hook_plan("default", &base, project.path(), false, Some(false), None)
            .expect("already-trusted hooks must run without trust_hooks");
    assert_eq!(plan2.on_create(), vec!["echo hi".to_string()]);
    assert!(
        plan2.trust_write.is_none(),
        "already-trusted repo needs no new trust record"
    );
    std::fs::write(
        project.path().join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"echo changed\"]\n",
    )
    .unwrap();
    let changed =
        resolve_create_hook_plan("default", &base, project.path(), false, Some(false), None)
            .unwrap();
    assert_eq!(changed.on_create(), vec!["echo global"]);
    assert!(changed.trust_write.is_none());
}

#[test]
#[serial_test::serial]
fn run_create_hooks_forwards_the_running_hook_and_its_output_to_progress() {
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    let project = project_with_on_create_hooks(&["echo from-the-hook"]);
    let base = crate::session::HooksConfig::default();
    let trust = crate::session::config::repo_config::check_repo_trust(project.path()).unwrap();
    let review = crate::session::config::repo_config::creation_trust_fingerprint(&base, &trust);
    let plan = resolve_create_hook_plan(
        "default",
        &base,
        project.path(),
        false,
        Some(true),
        Some(&review),
    )
    .expect("a matching reviewed fingerprint approves trust");
    let registry = crate::server::create_progress::CreateProgressRegistry::default();
    let registration = registry.register(
        "key",
        crate::server::create_progress::CreateProgressVisibility::WebReadable,
    );
    let mut instance = Instance::new("hooked", project.path().to_str().unwrap());

    let storage = crate::session::Storage::new_unwatched("default").unwrap();
    let record = |event| registration.progress.record(event);
    run_create_hooks(
        &mut instance,
        &plan,
        &storage,
        &tokio_util::sync::CancellationToken::new(),
        Some(&record),
    )
    .unwrap();

    let snapshot = registry.snapshot("key", None).unwrap();
    assert_eq!(snapshot.hook.as_deref(), Some("echo from-the-hook"));
    assert!(
        snapshot.output.iter().any(|l| l.contains("from-the-hook")),
        "{:?}",
        snapshot.output
    );
}

/// Container setup in the on_create hooks pulls a missing image under the create's own
/// cancel. A create cancelled while that pull is shared reads as cancelled, even when the pull
/// is cancelled for everyone too; a pull cancelled only for everyone fails the create.
#[test]
#[serial_test::serial]
fn a_create_cancelled_during_its_container_setup_pull_reads_as_cancelled() {
    use crate::containers::error::DockerError;
    use crate::containers::image_pull::{self, PullKey};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};
    const IMAGE: &str = "aoe-test/setup-pull:1";
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    // The runtime is up, but the image and the container are missing, so setup pulls.
    let bin = tempfile::tempdir().unwrap();
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in --version|info|'system status') exit 0;; \
             *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;; esac\n\
             exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let project = project_with_on_create_hooks(&["true"]);
    let base = crate::session::HooksConfig::default();
    let trust = crate::session::config::repo_config::check_repo_trust(project.path()).unwrap();
    let review = crate::session::config::repo_config::creation_trust_fingerprint(&base, &trust);
    let plan = resolve_create_hook_plan(
        "default",
        &base,
        project.path(),
        false,
        Some(true),
        Some(&review),
    )
    .unwrap();
    let storage = crate::session::Storage::new_unwatched("default").unwrap();
    let runtime = crate::containers::get_container_runtime();
    let key = PullKey {
        runtime: runtime.display_name(),
        image: IMAGE.to_string(),
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::yield_now();
        }
    };

    // (create cancelled, pull cancelled for everyone)
    for (own, shared) in [(true, true), (false, true), (true, false)] {
        // Another create's pull of the same image, which this create's setup joins.
        // It outlasts the test's own waits, so setup ending first shows the cancel ended it.
        let other = image_pull::join_with(key.clone(), |pull| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !pull.kill.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(DockerError::Cancelled(format!("pull of {IMAGE}")))
        });
        let mut instance = Instance::new("setup-pull", project.path().to_str().unwrap());
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: IMAGE.to_string(),
            container_name: "aoe-setup-pull-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        instance.source_profile = "default".into();
        storage
            .update(|rows, _| {
                *rows = vec![instance.clone()];
                Ok(())
            })
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let error = std::thread::scope(|scope| {
            let create =
                scope.spawn(|| run_create_hooks(&mut instance, &plan, &storage, &cancel, None));
            until("setup never joined the shared pull", &|| {
                create.is_finished() || image_pull::waiters_for_test(&key) == 2
            });
            if create.is_finished() {
                panic!("setup ended before its pull: {:?}", create.join().unwrap());
            }
            if own {
                cancel.cancel();
            }
            if shared {
                runtime
                    .cancel_pull(IMAGE, None, Duration::from_secs(5))
                    .unwrap();
            } else {
                until("the create's cancel didn't end its setup", &|| {
                    create.is_finished()
                });
                assert_eq!(
                    image_pull::waiters_for_test(&key),
                    1,
                    "the other create's pull goes on"
                );
            }
            create
                .join()
                .unwrap()
                .expect_err("a cancelled pull fails setup")
        });
        let case = format!("own={own} shared={shared}: {error:#}");
        assert_eq!(
            error.is::<crate::server::session_service::CreationCancelled>(),
            own,
            "{case}"
        );
        if !own {
            assert!(
                error.chain().any(|cause| matches!(
                    cause.downcast_ref::<DockerError>(),
                    Some(DockerError::PullCancelled(_))
                )),
                "{case}"
            );
        }
        drop(other);
        until("the stand-in pull never ended", &|| {
            image_pull::waiters_for_test(&key) == 0
        });
    }
}

/// A `Creating` row whose key no create holds, as a restart leaves it, reads as an
/// unknown outcome; a live create, even one the caller may not read, stays `404`.
#[tokio::test]
async fn creation_progress_reports_an_orphaned_creating_row_as_an_unknown_outcome() {
    use crate::server::create_progress::CreateProgressVisibility;
    let _home = crate::session::test_support::isolate_app_dir();
    let mut orphan = Instance::new("orphan", "/tmp/orphan");
    orphan.status = Status::Creating;
    orphan.idempotency_key = Some("orphan-key".into());
    let mut done = Instance::new("done", "/tmp/done");
    done.idempotency_key = Some("done-key".into());
    let state = crate::server::test_support::build_test_app_state(vec![orphan, done]);
    let progress = |key: &str| {
        super::create::create_session_progress(
            State(state.clone()),
            Path(key.to_string()),
            axum::extract::Query(super::create::CreateSessionQuery { wait: None }),
            None,
        )
    };
    for (key, status, code) in [
        (
            "orphan-key",
            StatusCode::CONFLICT,
            Some("create_outcome_unknown"),
        ),
        ("done-key", StatusCode::NOT_FOUND, None),
        ("no-row-key", StatusCode::NOT_FOUND, None),
    ] {
        let response = progress(key).await.into_response();
        assert_eq!(response.status(), status, "{key}");
        assert_eq!(
            response
                .headers()
                .get("aoe-error-code")
                .and_then(|value| value.to_str().ok()),
            code,
            "{key}"
        );
    }
    // CityHall hides a terminal row, so its orphan answers like an unknown key.
    let mut hidden = Instance::new("hidden", "/tmp/hidden");
    hidden.status = Status::Creating;
    hidden.idempotency_key = Some("hidden-key".into());
    let cityhall = crate::server::test_support::build_test_app_state_cityhall(vec![hidden]);
    let response = super::create::create_session_progress(
        State(cityhall),
        Path("hidden-key".into()),
        axum::extract::Query(super::create::CreateSessionQuery { wait: None }),
        None,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let _live = state
        .create_progress
        .register("orphan-key", CreateProgressVisibility::UnixOwnerOnly);
    assert_eq!(
        progress("orphan-key").await.into_response().status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_keyless_creating_row_left_by_a_restart_reports_an_unknown_outcome_and_clears(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    let project = tempfile::tempdir()?;
    // A plugin create sends no idempotency key; the restart ended it under its Launch reservation.
    let mut orphan = Instance::new("orphan", project.path().to_str().unwrap());
    orphan.source_profile = "receipt".into();
    orphan.status = Status::Creating;
    orphan.try_acquire_lifecycle_reservation(
        crate::session::LifecycleOperation::Launch,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;
    let mut done = Instance::new("done", project.path().to_str().unwrap());
    done.source_profile = "receipt".into();
    let mut running = orphan.clone();
    running.id = "still-creating".into();
    let mut to_trash = orphan.clone();
    to_trash.id = "orphan-to-trash".into();
    let id = orphan.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![
        orphan.clone(),
        done.clone(),
        running.clone(),
        to_trash.clone(),
    ]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.extend([
            orphan.clone(),
            done.clone(),
            running.clone(),
            to_trash.clone(),
        ]);
        Ok(())
    })?;
    let _live = state
        .session_service
        .register_creation(&running.id, "running", "receipt", None)?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    for (session, status, code) in [
        (
            id.as_str(),
            StatusCode::CONFLICT,
            Some("create_outcome_unknown"),
        ),
        (done.id.as_str(), StatusCode::NO_CONTENT, None),
        (running.id.as_str(), StatusCode::NO_CONTENT, None),
        ("no-such-session", StatusCode::NOT_FOUND, None),
    ] {
        let response = super::create::creation_outcome(State(state.clone()), Path(session.into()))
            .await
            .into_response();
        assert_eq!(response.status(), status, "{session}");
        if let Some(code) = code {
            assert_eq!(response.headers()[crate::daemon::ERROR_CODE_HEADER], code);
        }
    }
    // A create still running keeps its reservation, so its delete is refused.
    let response = delete_session(State(state.clone()), Path(running.id.clone()), None)
        .await
        .into_response();
    assert_ne!(response.status(), StatusCode::OK);
    assert!(storage.load()?.iter().any(|row| row.id == running.id));
    let response = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!storage.load()?.iter().any(|row| row.id == id));
    // Trash, a Profile's default for Delete, frees the dead create's reservation too.
    let response = trash_session(State(state), Path(to_trash.id.clone()), None)
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(storage
        .load()?
        .iter()
        .any(|row| row.id == to_trash.id && row.is_trashed()));
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn creation_progress_http_preserves_web_access_and_hides_unix_owner_entries(
) -> anyhow::Result<()> {
    use crate::server::create_progress::CreateProgressVisibility;
    use crate::server::peer::ConnectionPeer;
    use crate::session::config::repo_config::HookProgress;
    use tower::ServiceExt;
    let _home = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state_impl(
        vec![],
        vec!["localhost".into()],
        vec![],
        Some("progress-test-token".into()),
        false,
        |_| {},
        |supervisor| supervisor,
    );
    let app = crate::server::test_support::build_router_for_test(state.clone());
    for visibility in [
        CreateProgressVisibility::WebReadable,
        CreateProgressVisibility::UnixOwnerOnly,
    ] {
        let registration = state.create_progress.register("visible-key", visibility);
        registration
            .progress
            .record(HookProgress::Started("synthetic command".into()));
        registration
            .progress
            .record(HookProgress::Output("synthetic-progress-marker".into()));
        for (owner, peer) in [
            (
                true,
                ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ),
            (false, ConnectionPeer::Tcp("127.0.0.1:4521".parse()?)),
            (false, ConnectionPeer::Tcp("192.0.2.1:4521".parse()?)),
        ] {
            let request = axum::http::Request::builder()
                .uri("/api/sessions/create-progress/visible-key")
                .header("host", "localhost")
                .header("authorization", "Bearer progress-test-token")
                .extension(axum::extract::ConnectInfo(peer))
                .body(axum::body::Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            let visible = owner || visibility == CreateProgressVisibility::WebReadable;
            assert_eq!(
                response.status(),
                if visible {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            );
            let bytes = axum::body::to_bytes(response.into_body(), 65536).await?;
            assert_eq!(
                String::from_utf8_lossy(&bytes).contains("synthetic-progress-marker"),
                visible
            );
        }
        drop(registration);
        assert!(state
            .create_progress
            .snapshot(
                "visible-key",
                Some(&crate::server::principal::Principal::LocalPeer {
                    uid: nix::unistd::geteuid().as_raw(),
                })
            )
            .is_none());
    }
    Ok(())
}

/// None of these refuse a create. A scratch session has no repo config anchor,
/// so it skips the repo trust check entirely (matching the CLI scratch branch),
/// and an untrusted `.mcp.json` is gated by the supervisor at spawn rather than
/// here, so blocking creation on it would be stricter than the CLI.
#[test]
#[serial_test::serial]
fn resolve_hook_plan_refuses_nothing_without_untrusted_repo_hooks() {
    // (label, repo has untrusted on_create hooks, repo has .mcp.json, scratch)
    for (label, hooks, mcp, scratch) in [
        ("no hooks at all", false, false, false),
        ("scratch pointed at untrusted hooks", true, false, true),
        // The supervisor gates MCP at spawn, so an untrusted `.mcp.json`
        // without hooks must not refuse creation: the session is created with
        // MCP left untrusted.
        ("untrusted mcp without hooks", false, true, false),
    ] {
        let temp_home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
        let _app_dir = crate::session::get_app_dir().expect("isolated app dir");
        let base = crate::session::resolve_config("default").unwrap().hooks;

        let hooked;
        let plain;
        let project = if hooks {
            hooked = project_with_on_create_hooks(&["echo nope"]);
            hooked.path()
        } else {
            plain = tempfile::tempdir().unwrap();
            plain.path()
        };
        if mcp {
            std::fs::write(
                project.join(".mcp.json"),
                r#"{"mcpServers": {"foo": {"command": "echo"}}}"#,
            )
            .unwrap();
        }

        let plan = resolve_create_hook_plan("default", &base, project, scratch, Some(false), None)
            .unwrap_or_else(|e| panic!("{label} must not refuse: {e:#}"));
        assert!(plan.on_create().is_empty(), "{label}");
        assert!(plan.trust_write.is_none(), "{label}");
    }
}

#[test]
#[serial_test::serial]
fn resolve_hook_plan_inherits_trust_across_worktrees() {
    // Secondary half of #2066: hook trust is keyed on the main repo, so a
    // worktree created from an already-trusted repo inherits that trust without
    // a fresh prompt, even with trust_hooks: false.
    let temp_home = tempfile::tempdir().unwrap();
    let _home = crate::session::test_support::isolate_app_dir_at(temp_home.path());
    let _app_dir = crate::session::get_app_dir().expect("isolated app dir");

    let parent = tempfile::Builder::new()
        .prefix("aoe-test-")
        .tempdir()
        .unwrap();
    let root = parent.path().join("proj");
    std::fs::create_dir(&root).unwrap();
    let repo = git2::Repository::init(&root).unwrap();
    let sig = git2::Signature::now("Test", "test@example.com").unwrap();
    std::fs::create_dir_all(root.join(".agent-of-empires")).unwrap();
    std::fs::write(
        root.join(".agent-of-empires/config.toml"),
        "[hooks]\non_create = [\"echo wt\"]\n",
    )
    .unwrap();
    std::fs::write(root.join("README.md"), "proj\n").unwrap();
    let tree_id = {
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("README.md")).unwrap();
        index.write_tree().unwrap()
    };
    let tree = repo.find_tree(tree_id).unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .unwrap();

    // Trust the main repo at its current hooks hash.
    let hooks = crate::session::config::repo_config::load_repo_config(&root)
        .unwrap()
        .and_then(|rc| rc.hooks())
        .unwrap();
    let hash = crate::session::config::repo_config::compute_hooks_hash(&hooks);
    crate::session::config::repo_config::trust_repo(&root, Some(&hash), None).unwrap();

    // A worktree of that repo inherits the trust.
    let main_wt = crate::git::GitWorktree::new(root.clone()).unwrap();
    let wt_path = parent.path().join("proj-wt");
    main_wt
        .create_worktree("wt-branch", &wt_path, true, None)
        .unwrap();

    let plan = resolve_create_hook_plan(
        "default",
        &crate::session::resolve_config("default").unwrap().hooks,
        &wt_path,
        false,
        None,
        None,
    )
    .expect("worktree must inherit the main repo's hook trust");
    assert_eq!(plan.on_create(), vec!["echo wt".to_string()]);
    assert!(
        plan.trust_write.is_none(),
        "inherited trust needs no new record"
    );
}

#[tokio::test]
async fn list_sessions_projects_pending_approvals_only_for_running_workers() {
    use crate::acp::permissions::build_approval;
    use crate::acp::state::ToolCall;
    use crate::acp::Event;

    let mut inst = Instance::new("pending-approval", "/tmp/pending-approval");
    inst.id = "pending-approval".to_string();
    inst.view = crate::session::View::Structured;
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    let approval = build_approval(
        ToolCall {
            prompt: None,
            id: "tool-1".to_string(),
            name: "shell".to_string(),
            kind: "execute".to_string(),
            args_preview: r#"{"command":"echo hello"}"#.to_string(),
            started_at: crate::time::Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: Vec::new(),
        },
        Vec::new(),
    );
    let nonce = approval.nonce.0.clone();
    state
        .acp_event_store
        .record(&id, 1, &Event::ApprovalRequested { approval })
        .expect("record pending approval");

    // A durable nonce without a live worker cannot be resolved.
    let response = project_current(&state).await;
    assert!(
        response[0].pending_approvals.is_empty(),
        "a pending approval on a non-running worker must not be projected"
    );

    state.acp_supervisor.test_insert_worker(&id).await;
    let response = project_current(&state).await;
    assert_eq!(
        response[0].pending_approvals,
        vec![PendingApproval {
            nonce,
            tool_name: "shell".to_string(),
            target: "echo hello".to_string(),
            destructive: false,
            choice: false,
        }]
    );
}

// A worktree session's project_path is its checkout, so the override must be keyed by the main repo.
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_applies_project_smart_rename_override_to_worktree_sessions() {
    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let repo = tempfile::tempdir().expect("repo");
    let checkout = tempfile::tempdir().expect("worktree checkout");
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "demo",
            repo.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        )
        .with_overrides(crate::session::ProjectOverrides {
            smart_rename: Some(false),
            ..Default::default()
        }),
        false,
    )
    .unwrap();

    let mk = |path: &std::path::Path| {
        let mut inst = Instance::new("Vikings", path.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.source_profile = "default".to_string();
        inst.view = crate::session::View::Structured;
        inst
    };
    let mut in_worktree = mk(checkout.path());
    in_worktree.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feat".to_string(),
        main_repo_path: repo.path().to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    // Same checkout without the worktree link: unregistered, so it stays eligible.
    let unregistered = mk(checkout.path());

    let state = crate::server::test_support::build_test_app_state(vec![
        mk(repo.path()),
        in_worktree,
        unregistered,
    ]);
    let resp = list_sessions(
        axum::extract::State(state),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let states: Vec<&str> = envelope["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["smart_rename"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["inactive", "inactive", "pending"]);
}

// A session path that reaches a registered project through a symlink still finds its override.
#[test]
#[serial_test::serial]
fn project_override_matches_a_verbatim_or_symlinked_path_and_not_a_stranger() {
    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());
    let repo = tempfile::tempdir().expect("repo");
    let stranger = tempfile::tempdir().expect("stranger");
    let link = tmp_home.path().join("repo-link");
    std::os::unix::fs::symlink(repo.path(), &link).unwrap();
    crate::session::projects::add(
        "default",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "demo",
            repo.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        )
        .with_overrides(crate::session::ProjectOverrides {
            smart_rename: Some(false),
            ..Default::default()
        }),
        false,
    )
    .unwrap();
    let cfg = crate::session::config::SessionConfig::default();
    let mut cache = ProjectRegistryCache::new();
    for (case, path, want) in [
        ("verbatim", repo.path(), Some(false)),
        ("symlinked", link.as_path(), Some(false)),
        ("symlinked again", link.as_path(), Some(false)),
        ("stranger", stranger.path(), None),
    ] {
        assert_eq!(
            cache.smart_rename_override("default", false, path.to_str().unwrap(), &cfg),
            want,
            "{case}"
        );
    }
}

#[test]
fn native_runtime_frame_stays_readable_with_a_valid_full_text_queue() {
    use crate::daemon::{
        QueuedPromptEntry, RuntimeCapabilities, RuntimeContents, RuntimeCursor, RuntimeFrame,
        RuntimeHealth, RuntimeSnapshot,
    };

    let mut instance = Instance::new("queued", "/tmp/queued");
    instance.queued_prompts = (0..64)
        .map(|seq| QueuedPromptEntry {
            id: format!("prompt-{seq}"),
            seq,
            text: "a".repeat(256 * 1024),
            attachments: Vec::new(),
            created_at: "2026-01-01T00:00:00Z".into(),
            origin_device: None,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        })
        .collect();
    let snapshot = RuntimeSnapshot {
        cursor: RuntimeCursor {
            epoch: "epoch".into(),
            revision: 1,
        },
        contents: RuntimeContents {
            health: RuntimeHealth::Healthy,
            capabilities: RuntimeCapabilities {
                mutations: true,
                native_interaction: true,
            },
            default_profile: "default".into(),
            sessions: vec![session_response_from_instance(&instance)],
            profiles: Vec::new(),
            workspace_ordering: Vec::new(),
            placed_workspaces: Vec::new(),
            repository_order: Vec::new(),
            global_projects: Vec::new(),
            sidebar_view: Default::default(),
        },
    };
    let frame = serde_json::to_vec(&RuntimeFrame::Snapshot(&snapshot)).unwrap();
    assert!(
        frame.len() < 16 * 1024 * 1024,
        "native WS frame is {} bytes",
        frame.len()
    );
}

// A scratch session has no stable path to key a project-registry override on, so its
// smart-rename override lives on `session.scratch_smart_rename` in Config instead (#4138 review).
#[tokio::test]
#[serial_test::serial]
async fn list_sessions_applies_scratch_smart_rename_setting_from_config() {
    let tmp_home = tempfile::tempdir().expect("tempdir HOME");
    let _home = crate::session::test_support::isolate_app_dir_at(tmp_home.path());

    crate::session::config::update_config(|cfg| {
        cfg.session.scratch_smart_rename = crate::session::config::ScratchSmartRenameMode::Off;
    })
    .unwrap();

    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let mut scratch_inst = Instance::new("Vikings", scratch_dir.path().to_str().unwrap());
    scratch_inst.tool = "claude".to_string();
    scratch_inst.source_profile = "default".to_string();
    scratch_inst.view = crate::session::View::Structured;
    scratch_inst.scratch = true;

    let state = crate::server::test_support::build_test_app_state(vec![scratch_inst]);
    let resp = list_sessions(
        axum::extract::State(state),
        axum::extract::Query(ListSessionsQuery { state: None }),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let states: Vec<&str> = envelope["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["smart_rename"].as_str().unwrap())
        .collect();
    assert_eq!(
        states,
        ["inactive"],
        "scratch_smart_rename=Off forces the override even though the global smart_rename \
         toggle defaults on; a path-based project override would never match a scratch session"
    );
}

/// #4084 review: deleting one session of a shared managed worktree, through
/// either delete endpoint, removes that record but keeps the worktree and
/// branch a surviving session still works in. A dirty worktree kept this way
/// does not block the delete (#4108); one nothing keeps still does.
#[tokio::test]
#[serial_test::serial]
async fn permanent_delete_keeps_a_worktree_a_surviving_session_uses() {
    use axum::body::to_bytes;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    // (workspace endpoint, dirty, survivor also selected)
    for (workspace_endpoint, dirty, both_selected) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let main_repo = tmp.path().join("main");
        let checkout = tmp.path().join("shared");
        std::fs::create_dir_all(&main_repo).unwrap();
        git(&main_repo, &["init", "-b", "main"]);
        git(&main_repo, &["commit", "--allow-empty", "-m", "init"]);
        git(
            &main_repo,
            &["worktree", "add", "-b", "feat", checkout.to_str().unwrap()],
        );
        std::fs::write(checkout.join("untracked.txt"), b"survivor data").unwrap();

        let profile = "shared-worktree-4084";
        let mk = |title: &str, managed: bool| {
            let mut inst = Instance::new(title, checkout.to_str().unwrap());
            inst.source_profile = profile.to_string();
            inst.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feat".into(),
                main_repo_path: main_repo.to_string_lossy().into_owned(),
                managed_by_aoe: managed,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            inst
        };
        let owner = mk("owner", true);
        let peer = mk("survivor", false);
        let rows = vec![owner.clone(), peer.clone()];
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|instances, _groups| {
                instances.extend(rows.clone());
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(rows);
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)
                .unwrap()
                .metadata;
        if dirty {
            std::fs::write(checkout.join("wip.txt"), "unsaved").unwrap();
        }
        let mut session_ids = vec![owner.id.clone()];
        if both_selected {
            session_ids.push(peer.id.clone());
        }

        let resp = if workspace_endpoint {
            delete_workspace(
                State(state.clone()),
                Some(Json(DeleteWorkspaceBody {
                    session_ids,
                    delete_worktree: true,
                    delete_branch: true,
                    ..Default::default()
                })),
            )
            .await
            .into_response()
        } else {
            delete_session(
                State(state.clone()),
                Path(owner.id.clone()),
                Some(Json(DeleteSessionBody {
                    delete_worktree: true,
                    delete_branch: true,
                    ..Default::default()
                })),
            )
            .await
            .into_response()
        };
        let status = resp.status();
        let body = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let case = format!("endpoint {workspace_endpoint}, dirty {dirty}: {body}");
        if both_selected {
            assert_eq!(status, StatusCode::CONFLICT, "{case}");
            assert_eq!(body["error"], "dirty_worktree", "{case}");
            assert_eq!(storage.load().unwrap().len(), 2, "{case}");
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{case}");
        assert!(
            body["messages"].to_string().contains("another session"),
            "the kept worktree must be reported: {body}"
        );

        assert!(
            checkout.join(".git").exists(),
            "shared worktree was removed: {case}"
        );
        assert_eq!(checkout.join("wip.txt").exists(), dirty, "{case}");
        let branches = std::process::Command::new("git")
            .args(["branch", "--list", "feat"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        assert!(!branches.stdout.is_empty(), "shared branch was deleted");
        let stored: Vec<String> = storage.load().unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(stored, vec![peer.id.clone()]);
        assert!(state
            .instances
            .read()
            .await
            .iter()
            .all(|i| i.id != owner.id));
    }
}

#[tokio::test]
#[serial_test::serial]
async fn purges_finish_when_request_is_cancelled() {
    for workspace in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "workspace-disconnect";
        let mut instance = Instance::new("cancelled-request", tmp.path().to_str().unwrap());
        instance.source_profile = profile.to_string();
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)
                .unwrap()
                .metadata;

        let lease = state
            .runtime
            .purge_namespace_lease(&state.profile_namespace)
            .await;
        let mut request = Box::pin(async {
            if workspace {
                delete_workspace(
                    State(state.clone()),
                    Some(Json(DeleteWorkspaceBody {
                        session_ids: vec![instance.id.clone()],
                        ..Default::default()
                    })),
                )
                .await
                .into_response()
            } else {
                delete_session(
                    State(state.clone()),
                    Path(instance.id.clone()),
                    Some(Json(DeleteSessionBody::default())),
                )
                .await
                .into_response()
            }
        });
        let first_poll = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(request.as_mut(), cx))
        })
        .await;
        assert!(
            first_poll.is_pending(),
            "purge must wait for the namespace lease"
        );
        drop(request);
        drop(lease);

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if storage.load().unwrap().is_empty()
                    && state
                        .instances
                        .read()
                        .await
                        .iter()
                        .all(|row| row.id != instance.id)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{workspace}: deletion must finish after request cancellation"));
    }
}

async fn post_create(
    state: &std::sync::Arc<AppState>,
    body: serde_json::Value,
) -> (axum::http::StatusCode, serde_json::Value) {
    let (status, bytes) = post_create_bytes(state, body).await;
    (status, serde_json::from_slice(&bytes).unwrap())
}

/// [`post_create`] without assuming a JSON body.
async fn post_create_bytes(
    state: &std::sync::Arc<AppState>,
    body: serde_json::Value,
) -> (axum::http::StatusCode, axum::body::Bytes) {
    post_create_bytes_with(state, axum::http::HeaderMap::new(), body).await
}

async fn post_create_bytes_with(
    state: &std::sync::Arc<AppState>,
    headers: axum::http::HeaderMap,
    body: serde_json::Value,
) -> (axum::http::StatusCode, axum::body::Bytes) {
    use axum::response::IntoResponse;
    let response = create_session(
        axum::extract::State(state.clone()),
        axum::extract::Query(CreateSessionQuery { wait: None }),
        None,
        None,
        None,
        headers,
        Ok(axum::Json(serde_json::from_value(body).unwrap())),
    )
    .await
    .into_response();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes)
}

/// [`post_create`] plus the `aoe-error-code` header, which is the only thing
/// telling a refusal that corrects itself (`creation_trust_changed`,
/// `creation_cancelled`) apart from an ordinary `create_failed`.
async fn post_create_raw(
    state: &std::sync::Arc<AppState>,
    body: serde_json::Value,
) -> (axum::http::StatusCode, Option<String>, serde_json::Value) {
    use axum::response::IntoResponse;
    let response = create_session(
        axum::extract::State(state.clone()),
        axum::extract::Query(CreateSessionQuery { wait: None }),
        None,
        None,
        None,
        axum::http::HeaderMap::new(),
        Ok(axum::Json(serde_json::from_value(body).unwrap())),
    )
    .await
    .into_response();
    let status = response.status();
    let code = response
        .headers()
        .get(axum::http::HeaderName::from_static(
            crate::daemon::ERROR_CODE_HEADER,
        ))
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, code, serde_json::from_slice(&bytes).unwrap())
}
#[test]
fn only_a_local_owner_sees_why_the_latest_image_pull_failed() {
    let error = anyhow::Error::new(crate::server::session_spawn::ImageUpdateFailed {
        image: "img:1".into(),
        detail: "dial tcp: lookup ghcr.io: no such host".into(),
        failure: crate::server::session_spawn::UpdateFailure::Pull(
            crate::containers::image_pull::PullFailureReason::Network,
        ),
    });
    let stage = crate::server::create_progress::CreateStage::PullingImage;
    let public = create_failure(&error, stage, "ref").unwrap();
    // The banner's wording for everyone; the runtime's output only for a local owner.
    let why = "Couldn't download the sandbox image: no network connection.";
    assert_eq!(public.message, why);
    for (local_owner, message) in [
        (false, why.to_string()),
        (
            true,
            format!("{why} dial tcp: lookup ghcr.io: no such host"),
        ),
    ] {
        let shown = with_local_pull_detail(public.clone(), &error, local_owner);
        assert_eq!(shown.message, message, "local_owner={local_owner}");
        assert_eq!(
            (shown.code, shown.stage),
            ("sandbox_image_update_failed", stage)
        );
    }
}

#[tokio::test]
async fn create_refuses_pull_latest_image_when_it_cannot_pull() {
    use axum::http::StatusCode;
    // None: CityHall strips the operator-owned Sandbox fields, the pull included.
    for (label, sandbox, cityhall, allow_image_pull, expected) in [
        (
            "unsandboxed",
            false,
            false,
            true,
            Some((StatusCode::BAD_REQUEST, "validation_failed")),
        ),
        (
            "pull gate off",
            true,
            false,
            false,
            Some((StatusCode::FORBIDDEN, "pull_disabled")),
        ),
        ("cityhall", true, true, true, None),
    ] {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.allow_image_pull = allow_image_pull;
        })
        .unwrap();
        let project = tempfile::tempdir().unwrap();
        // CityHall forces Structured view, so its create needs an adapter the host may lack.
        let _adapter =
            cityhall.then(crate::session::test_support::stub_claude_adapter_on_agent_path);
        if cityhall {
            crate::session::projects::add(
                "default",
                crate::session::ProjectScope::Global,
                crate::session::Project::new(
                    "cityhall",
                    project.path().to_string_lossy(),
                    crate::session::ProjectScope::Global,
                ),
                false,
            )
            .unwrap();
        }
        let state = crate::server::test_support::build_test_app_state_impl(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            cityhall,
            |_| {},
            |supervisor| supervisor,
        );
        let (got, body) = post_create(
            &state,
            serde_json::json!({
                "title": "pull", "path": "", "tool": "claude", "scratch": true,
                "view": "terminal", "sandbox": sandbox, "pull_latest_image": true,
            }),
        )
        .await;
        match expected {
            Some((status, code)) => {
                assert_eq!(
                    (got, body["error"].as_str()),
                    (status, Some(code)),
                    "{label}: {body}"
                );
                assert!(state.instances.read().await.is_empty(), "{label}");
            }
            // Only a failure inside the spawn carries a stage.
            None => assert!(
                body.get("error").is_none() || body["stage"].is_string(),
                "{label}: {got} {body}"
            ),
        }
    }
    // An allowed create would spawn a real pull, so check its gate directly.
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|config| config.sandbox.allow_image_pull = true).unwrap();
    let state = crate::server::test_support::build_test_app_state_configured(Vec::new(), |_| {});
    let default_image = crate::session::Config::load()
        .unwrap()
        .sandbox
        .effective_image();
    for (requested, refused) in [
        (None, None),
        (Some(default_image.as_str()), None),
        (
            Some("registry.example/other:latest"),
            Some(StatusCode::BAD_REQUEST),
        ),
    ] {
        let refusal = crate::server::api::create_pull_refusal(&state, requested, None).await;
        assert_eq!(refusal.map(|r| r.status()), refused, "{requested:?}");
    }
}

/// The dashboard pulls only a configured image; a create that pulls must not reach further.
#[tokio::test]
async fn create_refuses_to_pull_an_unconfigured_image() {
    use std::os::unix::fs::PermissionsExt;
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|config| config.sandbox.allow_image_pull = true).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("calls");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
        calls.display()
    );
    for runtime in ["docker", "podman", "container"] {
        let path = dir.path().join(runtime);
        std::fs::write(&path, &script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = crate::session::test_support::path_prepended(dir.path());
    let state = crate::server::test_support::build_test_app_state_configured(Vec::new(), |_| {});
    let (got, body) = post_create(
        &state,
        serde_json::json!({
            "title": "pull", "path": "", "tool": "claude", "scratch": true, "view": "terminal",
            "sandbox": true, "sandbox_image": "registry.example/other:latest",
            "pull_latest_image": true,
        }),
    )
    .await;
    assert_eq!(
        (got, body["error"].as_str()),
        (axum::http::StatusCode::BAD_REQUEST, Some("unknown_image")),
        "{body}"
    );
    assert!(state.instances.read().await.is_empty());
    let ran = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(!ran.lines().any(|line| line.starts_with("pull")), "{ran}");
}

#[tokio::test]
async fn create_rejects_hook_env_without_sandbox() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor,
    );
    let (status, body) = post_create(
        &state,
        serde_json::json!({
            "title": "hook-env", "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "hook_env": ["A=1"],
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "validation_failed");
    assert!(state.instances.read().await.is_empty());
}

/// A dev plugin's agent that remote exposure holds is refused with that cause, not as unknown.
#[tokio::test]
#[serial_test::serial]
async fn create_names_the_remote_hold_on_a_dev_plugin_agent() {
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::test_support::install_overlapping_agent_plugins();
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor,
    );
    let _remote = crate::plugin::RemoteExposureGuard::new();
    // (tool, message prefix): the command alone does not name the held agent.
    for (tool, prefix) in [
        (
            "zzgrok-cli",
            "zzgrok-cli comes from dev plugin agent-of-empires.zzgrok",
        ),
        ("zzgrok", "Unknown agent 'zzgrok'"),
        ("zzshared", "Unknown agent 'zzshared'"),
    ] {
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "held", "path": "", "tool": tool, "scratch": true, "view": "terminal",
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["message"].as_str().unwrap().starts_with(prefix),
            "{tool}: {body}"
        );
    }
    assert!(state.instances.read().await.is_empty());
}

#[tokio::test]
async fn create_rejects_blank_or_oversized_initial_prompt() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor,
    );
    let oversized = "x".repeat(crate::session::MAX_INITIAL_PROMPT_BYTES + 1);
    let at_limit = "x".repeat(crate::session::MAX_INITIAL_PROMPT_BYTES);
    // (prompt, issue_text): the limit applies to the composed prompt.
    for (prompt, issue_text) in [
        ("  \n", None),
        (oversized.as_str(), None),
        (at_limit.as_str(), Some("issue")),
    ] {
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "bad-prompt", "path": "", "tool": "claude",
                "scratch": true, "view": "structured", "initial_prompt": prompt,
                "issue_text": issue_text,
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "validation_failed");
        assert!(state.instances.read().await.is_empty());
    }
}

#[tokio::test]
async fn create_persists_initial_prompt_as_pending_turn() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.default_profile = "chosen-default".to_string();
    })
    .unwrap();
    crate::session::Storage::new_unwatched("chosen-default").unwrap();
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let _registry = crate::server::api::suggestions_tests::register_provider();
    let host = crate::plugin::host::PluginHost::new(
        &crate::session::get_app_dir().unwrap().join("host"),
        "default",
        None,
        Arc::new(crate::server::runtime::RuntimeWork::default()),
    )
    .unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", None, "42");
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |state| {
            state.profile = std::sync::RwLock::new(crate::session::config::effective_profile(""));
            state.plugin_host = Some(host);
        },
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let mut tui = axum::http::HeaderMap::new();
    tui.insert(
        axum::http::HeaderName::from_static("x-aoe-prompt-origin"),
        axum::http::HeaderValue::from_static("tui"),
    );
    // A multi-line preset prompt, as the dashboard and the TUI send it.
    const MULTI_LINE: &str = "Review it\n\n1. Find it.   Then run:\r\n2. Done\n";
    for (title, headers) in [
        ("with-prompt", axum::http::HeaderMap::new()),
        ("with-prompt-tui", tui),
        ("multi-line", axum::http::HeaderMap::new()),
    ] {
        let mut body = serde_json::json!({
            "title": title, "path": "", "tool": "claude",
            "scratch": true, "view": "structured",
            "initial_prompt": if title == "multi-line" { MULTI_LINE } else { "fix the bug" },
        });
        if title == "with-prompt" {
            body["suggestion"] = serde_json::json!({ "provider_id": "acme.gh", "id": "42" });
        }
        let (status, bytes) = post_create_bytes_with(&state, headers, body).await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{bytes:?}");
    }
    let instances = state.instances.read().await;
    let origin_of = |title: &str| {
        let row = instances.iter().find(|i| i.title == title).expect("row");
        let turn = row.pending_initial_turn.as_ref().expect("queued");
        assert_eq!(
            turn.text,
            if title == "multi-line" {
                MULTI_LINE
            } else {
                "fix the bug"
            }
        );
        assert!(!turn.synthesized);
        turn.origin
    };
    assert_eq!(
        origin_of("with-prompt"),
        crate::daemon::PromptOrigin::Unknown
    );
    assert_eq!(
        origin_of("with-prompt-tui"),
        crate::daemon::PromptOrigin::Tui
    );
    origin_of("multi-line");
    let linked = instances.iter().find(|i| i.title == "with-prompt").unwrap();
    let origin = linked.suggestion.as_ref().expect("linked");
    assert_eq!(
        (origin.provider_id.as_str(), origin.id.as_str()),
        ("acme.gh", "42")
    );
    // Created in `chosen-default`, published under the host's `default`.
    assert_ne!(instances[0].source_profile, "default");
    assert_eq!(origin.profile.as_deref(), Some("default"));
    let host = state.plugin_host.clone().unwrap();
    let links = host
        .with_suggestions_db(crate::plugin::suggestions::links)
        .unwrap();
    let started = crate::plugin::suggestions::started_sessions(&links, instances.iter());
    assert_eq!(
        started[&("acme.gh".to_string(), "42".to_string())]["id"],
        instances[0].id
    );
}

/// App state with a plugin host holding suggestion "42" of `acme.gh`, and the
/// guards that keep its isolated app dir and provider registered. Its creates
/// succeed, so a start that reaches one ends in 201.
pub(crate) async fn suggestion_state() -> (
    (
        crate::session::test_support::AppDirGuard,
        tempfile::TempDir,
        crate::plugin::ReloadRegistryOnDrop,
    ),
    std::sync::Arc<AppState>,
) {
    suggestion_state_in(false).await
}

async fn suggestion_state_in(
    cityhall: bool,
) -> (
    (
        crate::session::test_support::AppDirGuard,
        tempfile::TempDir,
        crate::plugin::ReloadRegistryOnDrop,
    ),
    std::sync::Arc<AppState>,
) {
    let home = crate::session::test_support::isolate_app_dir();
    let adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.default_profile = "chosen-default".to_string();
    })
    .unwrap();
    crate::session::Storage::new_unwatched("chosen-default").unwrap();
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let registry = crate::server::api::suggestions_tests::register_provider();
    let host = crate::plugin::host::PluginHost::new(
        &crate::session::get_app_dir().unwrap().join("host"),
        "default",
        None,
        Arc::new(crate::server::runtime::RuntimeWork::default()),
    )
    .unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", None, "42");
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |state| {
            state.profile = std::sync::RwLock::new(crate::session::config::effective_profile(""));
            state.plugin_host = Some(host);
            state.cityhall_mode = cityhall;
        },
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    ((home, adapter, registry), state)
}

fn linked_body(title: &str, key: Option<&str>) -> serde_json::Value {
    let mut body = serde_json::json!({
        "title": title, "path": "", "tool": "claude", "scratch": true, "view": "structured",
        "suggestion": { "provider_id": "acme.gh", "id": "42" },
    });
    if let Some(key) = key {
        body["idempotency_key"] = key.into();
    }
    body
}

/// A link records which path made its Session, so a client can tell a preset
/// start (safe to redo) from a wizard one (custom choices).
#[tokio::test]
#[serial_test::serial]
async fn a_link_records_whether_start_or_the_wizard_made_it() {
    use crate::plugin::suggestions::StartedVia;
    let (_guards, state) = suggestion_state().await;
    let host = state.plugin_host.clone().unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "43", None, "43");
    let (status, body) = post_create(&state, linked_body("wizard", None)).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
    let mut start = linked_body("start", None);
    start["suggestion"]["id"] = "43".into();
    let response = create::create_session_with(
        state.clone(),
        false,
        "test",
        false,
        serde_json::from_value(start).unwrap(),
        create::CreateOrigin {
            initial_turn: None,
            prompt_origin: crate::daemon::PromptOrigin::Unknown,
            via: StartedVia::Start(Some("the preset prompt".to_string())),
            auto_start: None,
            level_elevated: true,
            level_check: None,
            sandbox_omitted: false,
        },
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);

    let links = host
        .with_suggestions_db(crate::plugin::suggestions::links)
        .unwrap();
    let instances = state.instances.read().await;
    let started = crate::plugin::suggestions::started_sessions(&links, instances.iter());
    let field =
        |id: &str, name: &str| started[&("acme.gh".to_string(), id.to_string())][name].clone();
    assert_eq!(field("42", "started_via"), "wizard");
    assert_eq!(field("43", "started_via"), "start");
    assert_eq!(field("42", "initial_prompt"), serde_json::Value::Null);
    assert_eq!(field("43", "initial_prompt"), "the preset prompt");

    // A preset edited after Start cannot change what the link recorded.
    host.with_suggestions_db(|conn, profile| {
        crate::plugin::suggestions::set_preset(
            conn,
            profile,
            "acme.gh",
            "assigned",
            &crate::plugin::suggestions::Preset {
                agent: "claude".to_string(),
                view: crate::plugin::suggestions::PresetView::Structured,
                worktree: false,
                sandbox: false,
                yolo: false,
                prompt: Some("a different prompt".to_string()),
            },
        )
        .unwrap();
    });
    let links = host
        .with_suggestions_db(crate::plugin::suggestions::links)
        .unwrap();
    let started = crate::plugin::suggestions::started_sessions(&links, instances.iter());
    assert_eq!(
        started[&("acme.gh".to_string(), "43".to_string())]["initial_prompt"],
        "the preset prompt"
    );
}

/// Starts racing on one suggestion leave exactly one primary Session.
#[tokio::test]
#[serial_test::serial]
async fn concurrent_starts_of_one_suggestion_create_one_session() {
    let (_guards, state) = suggestion_state().await;
    let starts: Vec<_> = (0..8)
        .map(|n| {
            let state = state.clone();
            tokio::spawn(async move {
                post_create(&state, linked_body(&format!("racer {n}"), None)).await
            })
        })
        .collect();
    let mut created = 0;
    for start in starts {
        let (status, body) = start.await.unwrap();
        match status {
            axum::http::StatusCode::CREATED => created += 1,
            axum::http::StatusCode::CONFLICT => assert_eq!(body["error"], "already_started"),
            other => panic!("unexpected {other}: {body}"),
        }
    }
    assert_eq!(created, 1, "one winner");
    let rows = state.instances.read().await;
    assert_eq!(rows.len(), 1, "one Session exists");
}

/// A client that drops mid-create must not leave the link claimed: the create
/// task frees it when the create fails, so the next start is not told "starting".
#[tokio::test]
#[serial_test::serial]
async fn a_dropped_suggestion_create_frees_its_link() {
    let (_guards, state) = suggestion_state().await;
    let gate = create::panic_hook::arm("drop-link");
    let first = tokio::spawn({
        let state = state.clone();
        async move { post_create(&state, linked_body("dropped", Some("drop-link"))).await }
    });
    gate.wait_until_entered().await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let host = state.plugin_host.clone().unwrap();
    let linked = || {
        host.with_suggestions_db(|conn, _| {
            conn.query_row("SELECT COUNT(*) FROM suggestion_links", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        })
    };
    assert_eq!(linked(), 1, "claimed while provisioning");
    let link_rows = || {
        host.with_suggestions_db(|conn, _| {
            conn.prepare("SELECT holder, pending FROM suggestion_links")
                .unwrap()
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        })
    };
    let before_second = link_rows();
    let _diag = crate::test_diag::on_panic("dropped suggestion create", || {
        format!(
            "suggestion_links (holder, pending) before the second start: {before_second:?}, now: {:?}",
            link_rows()
        )
    });
    let (status, starting) = post_create(&state, linked_body("second", None)).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{starting}");
    assert_eq!(starting["error"], "already_started");
    assert!(
        starting["session_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the 409 names the Session being created: {starting}"
    );
    gate.release();
    wait_for("the failed create to free its link", || linked() == 0).await;
    let (status, retry) = post_create(&state, linked_body("retry", None)).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{retry}");
}

/// A 409 names the Session holding the link only to a caller that can see it:
/// CityHall does not see terminal Sessions, nor one still being created.
#[tokio::test]
#[serial_test::serial]
async fn a_conflict_names_the_holder_only_where_the_caller_can_see_it() {
    for cityhall in [false, true] {
        let (_guards, state) = suggestion_state_in(cityhall).await;
        let mut holder = crate::session::Instance::new("terminal holder", "/tmp/x");
        holder.source_profile = "default".into();
        let holder_id = holder.id.clone();
        state.instances.write().await.push(holder);
        let host = state.plugin_host.clone().unwrap();
        let link = |holder: &str, pending: bool| {
            host.with_suggestions_db(|conn, _| {
                conn.execute("DELETE FROM suggestion_links", []).unwrap();
                conn.execute(
                    "INSERT INTO suggestion_links (profile, provider_id, item_id, holder, pending)
                     VALUES ('default', 'acme.gh', '42', ?1, ?2)",
                    rusqlite::params![holder, pending],
                )
                .unwrap();
            })
        };
        let origin = crate::session::SuggestionOrigin {
            provider_id: "acme.gh".into(),
            id: "42".into(),
            profile: Some("default".into()),
            source_url: None,
        };
        let refused = || async {
            let response = create::claim_suggestion_link(
                &state,
                Some(&origin),
                "new",
                crate::plugin::suggestions::StartedVia::Wizard,
                None,
            )
            .await
            .err()
            .expect("the link is held");
            assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
        link(&holder_id, false);
        let settled = refused().await;
        assert_eq!(settled["error"], "already_started");
        assert_eq!(settled.get("session_id").is_some(), !cityhall, "{settled}");

        let _starting = crate::plugin::suggestions::mark_starting("provisioning");
        link("provisioning", true);
        let starting = refused().await;
        assert_eq!(starting["error"], "already_started");
        assert_eq!(
            starting.get("session_id").is_some(),
            !cityhall,
            "{starting}"
        );
    }
}

/// The origin a start claims carries the item's own source, read from the store,
/// so the Session records what it is about after the item stops being published.
#[tokio::test]
#[serial_test::serial]
async fn a_claimed_link_carries_the_items_source() {
    let (_guards, state) = suggestion_state_in(false).await;
    let host = state.plugin_host.clone().unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", None, "42");
    let origin = crate::session::SuggestionOrigin {
        provider_id: "acme.gh".into(),
        id: "42".into(),
        profile: Some("default".into()),
        source_url: None,
    };
    let link = create::claim_suggestion_link(
        &state,
        Some(&origin),
        "new",
        crate::plugin::suggestions::StartedVia::Wizard,
        None,
    )
    .await
    .expect("the link is free")
    .expect("a claimed link");
    assert_eq!(link.0.source_url.as_deref(), Some("https://example.com/1"));
}

#[tokio::test]
async fn a_suggestion_has_one_primary_session() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.default_profile = "chosen-default".to_string();
    })
    .unwrap();
    crate::session::Storage::new_unwatched("chosen-default").unwrap();
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let _registry = crate::server::api::suggestions_tests::register_provider();
    let host = crate::plugin::host::PluginHost::new(
        &crate::session::get_app_dir().unwrap().join("host"),
        "default",
        None,
        Arc::new(crate::server::runtime::RuntimeWork::default()),
    )
    .unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", None, "42");
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |state| {
            state.profile = std::sync::RwLock::new(crate::session::config::effective_profile(""));
            state.plugin_host = Some(host);
        },
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let create = |title: &str, linked: bool, extra: serde_json::Value| {
        let mut body = serde_json::json!({
            "title": title, "path": "", "tool": "claude",
            "scratch": true, "view": "structured",
        });
        if linked {
            body["suggestion"] = serde_json::json!({
                "provider_id": "acme.gh",
                "id": "42",
                "source_url": "https://bogus.example/not-the-item",
            });
        }
        if let serde_json::Value::Object(extra) = extra {
            body.as_object_mut().unwrap().extend(extra);
        }
        post_create(&state, body)
    };
    let null = serde_json::Value::Null;

    // A failed start frees the link: this one is refused after it claimed.
    let (status, _) = create("fails", true, serde_json::json!({ "trust_hooks": true })).await;
    assert!(status.is_client_error(), "{status}");
    let (status, first) = create("first", true, null.clone()).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{first}");

    // The stored source is the item's, not the one the client posted.
    let stored_source = state
        .instances
        .read()
        .await
        .iter()
        .find(|i| i.id == first["id"].as_str().unwrap())
        .and_then(|i| i.suggestion.as_ref())
        .and_then(|s| s.source_url.clone());
    assert_eq!(stored_source.as_deref(), Some("https://example.com/1"));

    // A second start loses, and learns who won.
    let (status, lost) = create("second", true, null.clone()).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{lost}");
    assert_eq!(lost["error"], "already_started");
    assert_eq!(lost["session_id"], first["id"]);

    // "Start another" carries no origin, so it takes no link.
    let (status, another) = create("another", false, null.clone()).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{another}");

    // Trash frees the link; archive keeps it. Both go through the handlers, so the
    // durable row changes too: an in-memory edit is replaced by the next publish.
    let first_id = first["id"].as_str().unwrap().to_string();
    let response = update_session_archive(
        State(state.clone()),
        Path(first_id.clone()),
        Ok(Json(UpdateArchiveBody {
            archived: true,
            kill_pane: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let (status, _) = create("while archived", true, null.clone()).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    let response = trash_session(State(state.clone()), Path(first_id), None)
        .await
        .into_response();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let (status, second) = create("after trash", true, null).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{second}");
}

#[tokio::test]
async fn start_creates_the_session_from_the_preset_and_links_it() {
    use axum::response::IntoResponse;

    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config.default_profile = "chosen-default".to_string();
    })
    .unwrap();
    crate::session::Storage::new_unwatched("chosen-default").unwrap();
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let _registry = crate::server::api::suggestions_tests::register_provider();
    let repo = tempfile::tempdir().unwrap();
    crate::session::projects::add(
        "default",
        crate::session::projects::ProjectScope::Global,
        crate::session::projects::Project::new(
            "repo",
            repo.path().to_string_lossy(),
            crate::session::projects::ProjectScope::Global,
        ),
        false,
    )
    .unwrap();
    let host = crate::plugin::host::PluginHost::new(
        &crate::session::get_app_dir().unwrap().join("host"),
        "default",
        None,
        Arc::new(crate::server::runtime::RuntimeWork::default()),
    )
    .unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", Some("acme/web"), "42");
    host.with_suggestions_db(|conn, profile| {
        crate::plugin::suggestions::put_mapping(
            conn,
            profile,
            "acme.gh",
            "acme/web",
            &[repo.path().to_string_lossy().into_owned()],
        )
    })
    .unwrap();
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |state| {
            state.profile = std::sync::RwLock::new(crate::session::config::effective_profile(""));
            state.plugin_host = Some(host);
        },
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let start = || async {
        let body: crate::server::api::StartBody =
            serde_json::from_value(serde_json::json!({ "provider_id": "acme.gh", "id": "42" }))
                .unwrap();
        let response = crate::server::api::start_suggestion(
            axum::extract::State(state.clone()),
            Ok(axum::Json(body)),
        )
        .await
        .into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        )
    };

    let (status, started) = start().await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{started}");
    let instances = state.instances.read().await;
    let session = instances
        .iter()
        .find(|i| i.id == started["session_id"])
        .expect("created");
    assert_eq!(session.tool, "claude");
    assert_eq!(session.suggestion.as_ref().unwrap().id, "42");
    // The plugin's own prompt, as the preset has none of its own.
    assert_eq!(
        session.pending_initial_turn.as_ref().unwrap().text,
        "Fix #{number}"
    );
    drop(instances);

    let (status, again) = start().await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{again}");
    assert_eq!(again["error"], "already_started");
    assert_eq!(again["session_id"], started["session_id"]);
}

/// Start shows the hooks and MCP servers it needs approved, starts once they are
/// approved at the reviewed fingerprint, and refuses a stale approval.
#[tokio::test]
#[serial_test::serial]
async fn start_approves_reviewed_hooks_and_refuses_a_changed_review() {
    use axum::response::IntoResponse;
    let (_guards, state) = suggestion_state().await;
    let repo = tempfile::tempdir().unwrap();
    let config = repo.path().join(".agent-of-empires/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[hooks]\non_create = [\"true\"]\n").unwrap();
    std::fs::write(
        repo.path().join(".mcp.json"),
        r#"{ "mcpServers": { "fs": { "command": "mcp-fs" } } }"#,
    )
    .unwrap();
    crate::session::projects::add(
        "default",
        crate::session::projects::ProjectScope::Global,
        crate::session::projects::Project::new(
            "repo",
            repo.path().to_string_lossy(),
            crate::session::projects::ProjectScope::Global,
        ),
        false,
    )
    .unwrap();
    let host = state.plugin_host.clone().unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", Some("acme/web"), "42");
    host.with_suggestions_db(|conn, profile| {
        crate::plugin::suggestions::put_mapping(
            conn,
            profile,
            "acme.gh",
            "acme/web",
            &[repo.path().to_string_lossy().into_owned()],
        )
    })
    .unwrap();
    let start = |extra: serde_json::Value| {
        let state = state.clone();
        async move {
            let mut body = serde_json::json!({ "provider_id": "acme.gh", "id": "42" });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let body: crate::server::api::StartBody = serde_json::from_value(body).unwrap();
            let response = crate::server::api::start_suggestion(
                axum::extract::State(state),
                Ok(axum::Json(body)),
            )
            .await
            .into_response();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            )
        }
    };

    let (status, review) = start(serde_json::json!({})).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{review}");
    assert_eq!(review["error"], "hooks_need_trust");
    assert_eq!(review["commands"]["on_create"], serde_json::json!(["true"]));
    assert_eq!(review["needs_mcp_trust"], true);
    assert_eq!(
        review["mcp_summaries"].as_array().unwrap().len(),
        1,
        "{review}"
    );
    assert!(review["mcp_summaries"][0].as_str().unwrap().contains("fs"));

    // The repo's hooks change after the review: the old approval is refused.
    std::fs::write(&config, "[hooks]\non_create = [\"true\", \"echo more\"]\n").unwrap();
    let approve = |review: &serde_json::Value| {
        serde_json::json!({
            "approve_hooks": true,
            "review_fingerprint": review["review_fingerprint"],
        })
    };
    let (status, stale) = start(approve(&review)).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"], "trust_changed");

    // Reviewed again, approving starts the Session.
    let (_, fresh) = start(serde_json::json!({})).await;
    assert_eq!(fresh["error"], "hooks_need_trust", "{fresh}");
    let (status, started) = start(approve(&fresh)).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{started}");
    assert!(state
        .instances
        .read()
        .await
        .iter()
        .any(|i| i.id == started["session_id"]));
}

#[tokio::test]
async fn create_rejects_a_suggestion_that_is_not_published() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::server::api::suggestions_tests::register_provider();
    let host = crate::plugin::host::PluginHost::new(
        &crate::session::get_app_dir().unwrap().join("host"),
        "default",
        None,
        Arc::new(crate::server::runtime::RuntimeWork::default()),
    )
    .unwrap();
    crate::server::api::suggestions_tests::seed_item_on(&host, "42", None, "42");
    let with_host = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |state| state.plugin_host = Some(host),
        |supervisor| supervisor,
    );
    let without_host = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor,
    );
    for (state, provider, id) in [
        (&with_host, "acme.gh", "gone"),
        (&with_host, "nobody.else", "42"),
        (&without_host, "acme.gh", "42"),
    ] {
        let (status, body) = post_create(
            state,
            serde_json::json!({
                "title": "unpublished", "path": "", "tool": "claude",
                "scratch": true, "view": "structured",
                "suggestion": { "provider_id": provider, "id": id },
            }),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::CONFLICT,
            "{provider} {id}: {body}"
        );
        assert_eq!(body["error"], "stale_suggestion");
        assert!(state.instances.read().await.is_empty());
    }
}

#[tokio::test]
async fn create_rejects_a_blank_or_oversized_suggestion_reference() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor,
    );
    for suggestion in [
        serde_json::json!({ "provider_id": " ", "id": "42" }),
        serde_json::json!({ "provider_id": "acme.github", "id": "x".repeat(257) }),
    ] {
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "bad-ref", "path": "", "tool": "claude",
                "scratch": true, "view": "structured", "suggestion": suggestion,
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "validation_failed");
    }
    assert!(state.instances.read().await.is_empty());
}

#[tokio::test]
async fn scratch_create_resolves_profile_before_publication_and_purge() {
    use axum::response::IntoResponse;

    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_config(|config| {
        config.default_profile = "chosen-default".to_string();
    })
    .unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");

    for profile in ["chosen-default", "explicit-other", "server-only"] {
        crate::session::Storage::new_unwatched(profile).unwrap();
    }

    for (server_profile, requested_profile, expected_profile) in [
        ("", None, Some("chosen-default")),
        ("", Some(""), None),
        ("", Some("explicit-other"), Some("explicit-other")),
        ("server-only", None, Some("server-only")),
    ] {
        let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
        let state = crate::server::test_support::build_test_app_state_impl(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            false,
            |state| {
                state.profile = std::sync::RwLock::new(crate::session::config::effective_profile(
                    server_profile,
                ));
            },
            |supervisor| supervisor.with_launcher(launcher),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut body = serde_json::json!({
            "title": "profile-scratch", "path": "", "tool": "claude",
            "scratch": true, "view": "structured",
        });
        if let Some(profile) = requested_profile {
            body["profile"] = profile.into();
        }
        let (status, session) = post_create(&state, body).await;
        let Some(expected_profile) = expected_profile else {
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{session}");
            assert_eq!(session["error"], "profile_not_found");
            assert!(state.instances.read().await.is_empty());
            continue;
        };
        assert_eq!(status, axum::http::StatusCode::CREATED, "{session}");
        let id = session["id"].as_str().unwrap();
        wait_for("launcher-rejected startup", || {
            state
                .acp_event_store
                .replay_from(id, 0)
                .iter()
                .any(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
        })
        .await;

        assert_eq!(session["profile"], expected_profile);
        let path = std::path::PathBuf::from(session["project_path"].as_str().unwrap());
        assert!(path.is_dir());
        assert_eq!(
            state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .source_profile,
            expected_profile,
        );

        let response = delete_workspace(
            State(state.clone()),
            Some(Json(DeleteWorkspaceBody {
                session_ids: vec![id.to_string()],
                ..Default::default()
            })),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert!(
            !path.exists(),
            "scratch directory survived permanent deletion"
        );
        assert!(state.instances.read().await.iter().all(|row| row.id != id));
        assert!(crate::session::Storage::open_unwatched(expected_profile)
            .unwrap()
            .load()
            .unwrap()
            .iter()
            .all(|row| row.id != id));
    }
}

async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// A client that drops mid-create (a backgrounded mobile tab) must not abandon
/// it, and its same-key retry joins the running create instead of starting another.
#[tokio::test]
#[serial_test::serial]
async fn a_dropped_create_finishes_and_its_retry_returns_the_same_session() {
    use crate::server::test_support as support;
    for native_origin in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        let gate = tempfile::tempdir().unwrap();
        let (ready, release) = (gate.path().join("ready"), gate.path().join("release"));
        struct ReleaseHook(std::path::PathBuf);
        impl Drop for ReleaseHook {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "");
            }
        }
        let _release_on_failure = ReleaseHook(release.clone());
        let hook = format!(
        "echo origin-progress-marker; : > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; echo hook-done",
        ready.display(),
        release.display()
    );
        let project = project_with_on_create_hooks(&[hook.as_str()]);
        support::seed_instances_on_disk_for_test("test", Vec::new());
        let (launcher, _launches) = support::counting_failing_launcher();
        let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let review = reviewed_creation_trust("test", project.path());
        let body = serde_json::json!({
            "title": "detached-create", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "trust_review": review,
            "idempotency_key": "drop-me",
        });

        let first = tokio::spawn({
            let (state, body) = (state.clone(), body.clone());
            async move {
                create_session(
                    State(state),
                    axum::extract::Query(CreateSessionQuery { wait: None }),
                    None,
                    native_origin.then_some(axum::Extension(
                        crate::server::principal::Principal::LocalPeer {
                            uid: nix::unistd::geteuid().as_raw(),
                        },
                    )),
                    None,
                    axum::http::HeaderMap::new(),
                    Ok(Json(serde_json::from_value(body).unwrap())),
                )
                .await
                .into_response()
            }
        });
        wait_for("the on_create hook to start", || ready.exists()).await;
        let local = crate::server::principal::Principal::LocalPeer {
            uid: nix::unistd::geteuid().as_raw(),
        };
        wait_for("hook output to reach the progress registry", || {
            state
                .create_progress
                .snapshot("drop-me", Some(&local))
                .is_some_and(|snapshot| {
                    snapshot
                        .output
                        .iter()
                        .any(|line| line.contains("origin-progress-marker"))
                })
        })
        .await;
        let snapshot = state.runtime.publish(&state).await.unwrap();
        let public_key = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|row| row.idempotency_key.as_deref() == Some("drop-me"))
            .and_then(|row| row.idempotency_key.as_ref())
            .expect("public Creating correlation key");
        for owner in [false, true] {
            let response = super::create::create_session_progress(
                State(state.clone()),
                Path(public_key.clone()),
                axum::extract::Query(super::create::CreateSessionQuery { wait: None }),
                owner.then_some(axum::Extension(
                    crate::server::principal::Principal::LocalPeer {
                        uid: nix::unistd::geteuid().as_raw(),
                    },
                )),
            )
            .await
            .into_response();
            let visible = !native_origin || owner;
            assert_eq!(
                response.status(),
                if visible {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            );
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&bytes).contains("origin-progress-marker"),
                visible
            );
        }
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());

        let retry = tokio::spawn({
            let state = state.clone();
            async move { post_create(&state, body).await }
        });
        std::fs::write(&release, "").unwrap();
        let (status, session) = retry.await.unwrap();

        assert_eq!(status, axum::http::StatusCode::OK, "{session}");
        let rows = support::load_instances_from_disk_for_test("test");
        let created: Vec<_> = rows
            .iter()
            .filter(|r| r.title == "detached-create")
            .collect();
        assert_eq!(
            created.len(),
            1,
            "the retry must not create a second session"
        );
        assert_eq!(session["id"], created[0].id.as_str());
        assert!(state.create_progress.snapshot("drop-me", None).is_none());
    }
}

/// A retry whose first response was lost gets that failure back rather than
/// running the create again; a fresh key runs it.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_create_is_replayed_to_a_same_key_retry() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("later");
    let body = |key: &str| {
        serde_json::json!({
            "title": "replayed", "path": path, "tool": "claude",
            "view": "structured", "profile": "test", "idempotency_key": key,
        })
    };

    let (_logs, log) = crate::server::test_helpers::capture_logs();
    let (status, failed) = post_create(&state, body("k1")).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["error"], "working_dir_missing", "{failed}");
    assert_eq!(failed["stage"], "preparing", "{failed}");
    // The reference shown in the browser finds the failure's one log line.
    let reference = failed["reference"].as_str().unwrap();
    assert_eq!(failure_log_lines(&log, reference), 1);
    // A re-run would now succeed, so a matching 400, stage and reference included,
    // proves the replay.
    std::fs::create_dir_all(&path).unwrap();
    assert_eq!(post_create(&state, body("k1")).await, (status, failed));
    let (fresh, session) = post_create(&state, body("k2")).await;
    assert_eq!(fresh, axum::http::StatusCode::CREATED, "{session}");
}

/// Failure events carrying `reference`; a hook's message can span lines, so events are
/// split on the "Session creation failed" text rather than on newlines.
fn failure_log_lines(log: &std::sync::Mutex<Vec<u8>>, reference: &str) -> usize {
    String::from_utf8(log.lock().unwrap().clone())
        .unwrap()
        .split("Session creation failed")
        .skip(1)
        .filter(|event| event.contains(&format!("reference={reference}")))
        .count()
}

/// A create whose request is dropped still logs its failure under the reference its
/// retry replays.
#[tokio::test]
#[serial_test::serial]
async fn a_dropped_failing_create_logs_the_reference_its_retry_replays() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let gate = tempfile::tempdir().unwrap();
    let (ready, release) = (gate.path().join("ready"), gate.path().join("release"));
    let runs = gate.path().join("runs");
    let hook = format!(
        "echo run >> '{}'; : > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; exit 1",
        runs.display(),
        ready.display(),
        release.display()
    );
    let project = project_with_on_create_hooks(&[hook.as_str()]);
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let review = reviewed_creation_trust("test", project.path());
    let body = serde_json::json!({
        "title": "dropped-failure", "path": project.path(), "tool": "claude",
        "view": "structured", "profile": "test", "trust_hooks": true,
        "trust_review": review, "idempotency_key": "drop-fail",
    });

    let (_logs, log) = crate::server::test_helpers::capture_logs();
    let first = tokio::spawn({
        let (state, body) = (state.clone(), body.clone());
        async move { post_create(&state, body).await }
    });
    wait_for("the on_create hook to start", || ready.exists()).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    std::fs::write(&release, "").unwrap();

    let (status, failed) = post_create(&state, body).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["stage"], "running_hooks", "{failed}");
    assert_eq!(std::fs::read_to_string(&runs).unwrap().lines().count(), 1);
    let reference = failed["reference"].as_str().unwrap();
    assert_eq!(failure_log_lines(&log, reference), 1);
}

/// The log line behind a reference carries the whole cause chain, not just the
/// outermost context.
#[test]
fn the_failure_log_names_a_context_wrapped_cause() {
    let (_logs, log) = crate::server::test_helpers::capture_logs();
    let error = anyhow::Error::new(GitError::NotAGitRepo).context("Worktree mode needs a repo");
    log_create_failure(
        &error,
        crate::server::create_progress::CreateStage::Preparing,
        "ref-chain",
    );
    let logged = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert!(logged.contains("Worktree mode needs a repo"), "{logged}");
    assert!(
        logged.contains(&GitError::NotAGitRepo.to_string()),
        "{logged}"
    );
}

/// A create that lost its image pull to a shared cancel is not replayed, so a same-key retry
/// runs again once the image can be pulled. Any other failure is replayed.
#[tokio::test]
async fn a_create_whose_shared_pull_was_cancelled_is_not_replayed() {
    use crate::containers::error::DockerError;
    use crate::server::session_spawn::{ImageUpdateFailed, UpdateFailure};
    let failed = |cancelled| ImageUpdateFailed {
        image: "img".into(),
        detail: String::new(),
        failure: if cancelled {
            UpdateFailure::Cancelled
        } else {
            UpdateFailure::Pull(crate::containers::image_pull::PullFailureReason::Other)
        },
    };
    let cases: Vec<(&str, anyhow::Error, bool)> = vec![
        ("latest pull cancelled", failed(true).into(), false),
        (
            "missing image pull cancelled",
            anyhow::Error::from(DockerError::PullCancelled("img".into())).context("ensure image"),
            false,
        ),
        (
            "missing image pull cancelled during container setup",
            CreateHookFailed::new(DockerError::PullCancelled("img".into()).into(), None, false)
                .into(),
            false,
        ),
        ("latest pull failed", failed(false).into(), true),
        (
            "a hook failure wrapping another error",
            CreateHookFailed::new(anyhow::anyhow!("exit 7"), None, false).into(),
            true,
        ),
        (
            "the create cancelled during container setup",
            CreateHookFailed::wrap(
                crate::server::session_service::CreationCancelled.into(),
                None,
                false,
            ),
            false,
        ),
    ];
    // Not recorded means a same-key retry runs the create again instead of replaying.
    for (case, error, replayed) in cases {
        let failures = crate::server::create_progress::CreateProgressRegistry::default();
        let progress = crate::server::create_progress::CreateProgress::default();
        let result = run_create_task(
            async { Err::<(), _>(error) },
            &failures,
            &progress,
            Some(case),
            "ref",
        )
        .await;
        assert!(result.is_err(), "{case}");
        assert_eq!(failures.recent_failure(case).is_some(), replayed, "{case}");
    }
}

/// A create that panics after its request is gone is still logged under its reference
/// and recorded, so a same-key retry replays it instead of running the create again.
#[tokio::test]
async fn a_panicking_create_nobody_awaits_is_logged_and_replayed() {
    let (_logs, log) = crate::server::test_helpers::capture_logs();
    let failures = Arc::new(crate::server::create_progress::CreateProgressRegistry::default());
    let progress = Arc::new(crate::server::create_progress::CreateProgress::default());
    drop(tokio::spawn({
        let (failures, progress) = (Arc::clone(&failures), Arc::clone(&progress));
        async move {
            run_create_task(
                async { panic!("create blew up") as anyhow::Result<()> },
                &failures,
                &progress,
                Some("dropped-panic"),
                "ref-panic",
            )
            .await
        }
    }));

    wait_for("the panic to be recorded", || {
        failures.recent_failure("dropped-panic").is_some()
    })
    .await;
    let failure = failures.recent_failure("dropped-panic").unwrap();
    assert_eq!(
        failure.status,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(failure.code, "internal");
    assert_eq!(failure.reference, "ref-panic");
    let logged = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert_eq!(logged.matches("reference=ref-panic").count(), 1, "{logged}");
    assert!(logged.contains("create blew up"), "{logged}");
}

/// A create that panics after its request was dropped is replayed to a same-key retry
/// with the reference it was logged under, and does not run again.
#[tokio::test]
#[serial_test::serial]
async fn a_dropped_panicking_create_is_replayed_to_its_retry() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let body = serde_json::json!({
        "title": "dropped-panic", "path": "", "tool": "claude", "scratch": true,
        "view": "structured", "profile": "test", "idempotency_key": "drop-panic",
    });

    let gate = create::panic_hook::arm("drop-panic");
    let (_logs, log) = crate::server::test_helpers::capture_logs();
    let first = tokio::spawn({
        let (state, body) = (state.clone(), body.clone());
        async move { post_create(&state, body).await }
    });
    gate.wait_until_entered().await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    gate.release();

    let (status, failed) = post_create(&state, body).await;
    assert_eq!(
        status,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "{failed}"
    );
    assert_eq!(failed["error"], "internal", "{failed}");
    let reference = failed["reference"].as_str().unwrap();
    let logged = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert_eq!(
        logged.matches(&format!("reference={reference}")).count(),
        1,
        "{logged}"
    );
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Repo approval covers only the repo's own commands, so a failing global or profile
/// on_create hook reaches a remote client without its command, even when the repo
/// declares other hook types.
#[tokio::test]
#[serial_test::serial]
async fn only_an_approved_repo_on_create_hook_is_named_to_a_remote_client() {
    use crate::server::test_support as support;
    const SENTINEL: &str = "global-hook-sentinel";
    let global_hook = format!("echo {SENTINEL}; exit 4 # {SENTINEL}");
    let repo_hooks = |toml: &str| {
        let project = tempfile::tempdir().unwrap();
        let cfg_dir = project.path().join(".agent-of-empires");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("config.toml"), toml).unwrap();
        project
    };
    let neutral = "An on_create hook exited with code 4.".to_string();
    let rows = [
        (
            "no repo hooks",
            tempfile::tempdir().unwrap(),
            false,
            neutral.clone(),
        ),
        (
            "repo declares only on_launch",
            repo_hooks("[hooks]\non_launch = [\"true\"]\n"),
            true,
            neutral,
        ),
        (
            "repo declares on_create",
            repo_hooks("[hooks]\non_create = [\"exit 4\"]\n"),
            true,
            "The Repo hook `exit 4` exited with code 4.".to_string(),
        ),
    ];
    for (label, project, trust, expected) in rows {
        let _home = crate::session::test_support::isolate_app_dir();
        let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        crate::session::config::update_config(|c| c.hooks.on_create = vec![global_hook.clone()])
            .unwrap();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        support::seed_instances_on_disk_for_test("test", Vec::new());
        let (launcher, _launches) = support::counting_failing_launcher();
        let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
        support::refresh_canonical_metadata_for_test(&state).await;
        let mut body = serde_json::json!({
            "title": "hook-origin", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test",
        });
        if trust {
            body["trust_hooks"] = true.into();
            body["trust_review"] =
                serde_json::to_value(reviewed_creation_trust("test", project.path())).unwrap();
        }

        let (status, failed) = post_create(&state, body).await;
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "{label}: {failed}"
        );
        assert_eq!(failed["error"], "hook_failed", "{label}: {failed}");
        assert_eq!(failed["message"], expected.as_str(), "{label}");
        assert!(!failed.to_string().contains(SENTINEL), "{label}: {failed}");
    }
}

/// A full replay map must not forget a live failure: its retry would run the create,
/// and its hooks, a second time. New keyed creates are refused instead.
#[tokio::test]
#[serial_test::serial]
async fn a_full_failure_map_replays_its_oldest_key_and_refuses_new_ones() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    // The failed create's rollback purges its own row through the purge-owner
    // registry, which a fresh app dir has not initialized yet. Without it the
    // half-created row survives and the retry would find it instead of the
    // recorded failure.
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let marker = tempfile::tempdir().unwrap();
    let runs = marker.path().join("runs");
    let hook = format!("echo run >> '{}'; exit 1", runs.display());
    let project = project_with_on_create_hooks(&[hook.as_str()]);
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let review = reviewed_creation_trust("test", project.path());
    let body = |key: &str| {
        serde_json::json!({
            "title": "hook-fails", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "trust_review": review,
            "idempotency_key": key,
        })
    };
    let hook_runs = || {
        std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count()
    };

    let (status, failed) = post_create(&state, body("oldest")).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{failed}");
    assert_eq!(failed["error"], "hook_failed", "{failed}");
    assert_eq!(failed["stage"], "running_hooks", "{failed}");
    assert_eq!(hook_runs(), 1);

    // More live failures than the map holds.
    for n in 0..5000 {
        state.create_progress.record_failure(
            &format!("filler-{n}"),
            crate::server::create_progress::CreateFailure {
                status: axum::http::StatusCode::BAD_REQUEST,
                code: "create_failed",
                message: "filler".to_string(),
                stage: crate::server::create_progress::CreateStage::Preparing,
                reference: format!("filler-{n}"),
            },
        );
    }

    assert_eq!(post_create(&state, body("oldest")).await, (status, failed));
    let (full, refused) = post_create(&state, body("fresh")).await;
    assert_eq!(
        full,
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        "{refused}"
    );
    assert_eq!(hook_runs(), 1, "neither retry may run the create again");
}

/// A daemon restart empties the in-memory replay record. A same-key retry that names the
/// earlier run must then be refused as unknown, not run again with its hooks.
#[tokio::test]
#[serial_test::serial]
async fn a_retry_across_a_daemon_restart_never_reruns_a_failed_create() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    let marker = tempfile::tempdir().unwrap();
    let side_effects = marker.path().join("side-effects");
    // The first hook leaves an external side effect, the second fails.
    let effect = format!("echo effect >> '{}'", side_effects.display());
    let project = project_with_on_create_hooks(&[effect.as_str(), "exit 1"]);
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let effects = || {
        std::fs::read_to_string(&side_effects)
            .unwrap_or_default()
            .lines()
            .count()
    };
    let review = reviewed_creation_trust("test", project.path());
    let body = |origin: Option<&str>| {
        serde_json::json!({
            "title": "restart", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "trust_review": review,
            "idempotency_key": "across-restart", "retry_origin": origin,
        })
    };

    let (launcher, _) = support::counting_failing_launcher();
    let before = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&before).await;
    let first_run = before.create_progress.boot_id().to_string();
    let (status, _) = post_create(&before, body(None)).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(effects(), 1);

    // The response was lost and the daemon restarted.
    let (launcher, _) = support::counting_failing_launcher();
    let after = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&after).await;
    assert_ne!(after.create_progress.boot_id(), first_run);
    let (status, refused) = post_create(&after, body(Some(&first_run))).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "create_outcome_unknown");
    assert_eq!(effects(), 1, "the retry must not run the hooks again");

    // A retry that names this run is not fenced: this run would know the key if it ran.
    let own = after.create_progress.boot_id().to_string();
    let (status, _) = post_create(&after, body(Some(&own))).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(effects(), 2);
}

/// Validation that reads mutable state must not answer a retry the restart fence owns:
/// with the first attempt's profile deleted after the restart, the retry is still an
/// unknown outcome, not a definitive `profile_not_found`, and no hook runs again.
#[tokio::test]
#[serial_test::serial]
async fn a_retry_across_a_restart_is_fenced_before_profile_validation() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    let marker = tempfile::tempdir().unwrap();
    let side_effects = marker.path().join("side-effects");
    let effect = format!("echo effect >> '{}'", side_effects.display());
    let project = project_with_on_create_hooks(&[effect.as_str(), "exit 1"]);
    // A second profile, since the last one cannot be deleted.
    crate::session::create_profile("keep").unwrap();
    crate::session::create_profile("work").unwrap();
    support::seed_instances_on_disk_for_test("work", Vec::new());
    let effects = || {
        std::fs::read_to_string(&side_effects)
            .unwrap_or_default()
            .lines()
            .count()
    };
    // Reviewed while `work` still exists: the daemon recomputes the fingerprint
    // itself, so the client's copy stays valid across the later profile delete.
    let review = reviewed_creation_trust("work", project.path());
    let body = |origin: Option<&str>| {
        serde_json::json!({
            "title": "gone-profile", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "work", "trust_hooks": true,
            "trust_review": review,
            "idempotency_key": "profile-then-restart", "retry_origin": origin,
        })
    };

    let (launcher, _) = support::counting_failing_launcher();
    let before = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&before).await;
    let first_run = before.create_progress.boot_id().to_string();
    let (status, _) = post_create(&before, body(None)).await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(effects(), 1);

    // The response was lost, the daemon restarted, and the profile was deleted.
    crate::session::delete_profile("work").unwrap();
    let (launcher, _) = support::counting_failing_launcher();
    let after = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    let (status, refused) = post_create(&after, body(Some(&first_run))).await;
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "create_outcome_unknown");
    assert_eq!(effects(), 1);
}

/// A refusal the caller corrects and resends **under the same idempotency key**
/// must never reach the replay map. `create_failure` returning `None` is what
/// keeps such a key live; a recorded failure instead short-circuits every later
/// attempt on that key for a whole `FAILURE_TTL`.
///
/// This is the web wizard's own `creation_trust_changed` recovery: it re-reviews
/// the hooks and resubmits the same body, key included. A fresh key creates
/// first, so a broken environment cannot be mistaken for the regression.
#[tokio::test]
#[serial_test::serial]
async fn a_trust_changed_refusal_does_not_freeze_its_idempotency_key() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("stale-review");
    std::fs::create_dir_all(&path).unwrap();
    let body = |key: &str, reviewed: bool| {
        let mut body = serde_json::json!({
            "title": "stale-review", "path": path, "tool": "claude",
            "view": "structured", "profile": "test", "trust_hooks": true,
            "idempotency_key": key,
        });
        if reviewed {
            // Re-read for every send, as `openHooksTrust` does: an approved
            // create records the repo trust, which moves the fingerprint.
            body["trust_review"] =
                serde_json::to_value(reviewed_creation_trust("test", &path)).unwrap();
        }
        body
    };

    // The control: this environment can create at all.
    let (created, session) = post_create(&state, body("control", true)).await;
    assert_eq!(created, axum::http::StatusCode::CREATED, "{session}");

    // Trust asked for without a review is refused, and named as such.
    let (refused, code, body_json) = post_create_raw(&state, body("retry", false)).await;
    assert_eq!(refused, axum::http::StatusCode::CONFLICT, "{body_json}");
    assert_eq!(
        code.as_deref(),
        Some("creation_trust_changed"),
        "{body_json}"
    );

    // The wizard re-reviewed and resent the same key. That create must run.
    let (retried, session) = post_create(&state, body("retry", true)).await;
    assert_eq!(
        retried,
        axum::http::StatusCode::CREATED,
        "{retried} {session}"
    );
    assert!(
        state.create_progress.recent_failure("retry").is_none(),
        "a refusal the caller corrects must not occupy a replay slot"
    );
}

/// A failing `on_create` costs the session unless the resubmit skips setup. The skip rides
/// a fresh key: the failed key still replays its failure.
#[tokio::test]
#[serial_test::serial]
async fn a_create_without_setup_keeps_the_session_and_tags_it() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let ran = tempfile::tempdir().unwrap();
    let sentinel = ran.path().join("setup-ran");
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|c| {
        c.hooks.on_create = vec![format!("touch '{}'; exit 4", sentinel.display())];
    })
    .unwrap();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let project = tempfile::tempdir().unwrap();
    let body = |key: &str, skip: bool| {
        serde_json::json!({
            "title": "setup", "path": project.path(), "tool": "claude",
            "view": "structured", "profile": "test", "idempotency_key": key,
            "skip_on_create": skip,
        })
    };

    let (failed, error) = post_create(&state, body("first", false)).await;
    assert_eq!(failed, axum::http::StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["error"], "hook_failed", "{error}");
    assert!(sentinel.exists(), "the control ran the hook");
    std::fs::remove_file(&sentinel).unwrap();

    let (replayed, error) = post_create(&state, body("first", true)).await;
    assert_eq!(replayed, axum::http::StatusCode::BAD_REQUEST, "{error}");
    assert_eq!(error["error"], "hook_failed", "{error}");

    let (created, session) = post_create(&state, body("second", true)).await;
    assert_eq!(created, axum::http::StatusCode::CREATED, "{session}");
    assert_eq!(session["created_without_setup"], true, "{session}");
    assert!(!sentinel.exists(), "a skipped on_create still ran");
    let stored = crate::session::Storage::new_unwatched("test")
        .unwrap()
        .load()
        .unwrap();
    assert!(
        stored.iter().any(|row| row.created_without_setup),
        "the tag is persisted"
    );
}

/// A cancelled create is the refusal a user asked for, so its key stays live
/// too. Each distinct cancelled key also occupies one of the registry's
/// `MAX_FAILURES` slots for a whole `FAILURE_TTL`, and when those run out every
/// keyed create is refused with `create_failures_full`, including the TUI's,
/// which has no way to release one.
#[tokio::test]
#[serial_test::serial]
async fn a_cancelled_create_does_not_freeze_its_idempotency_key() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    // The refused create rolls its row back through the purge-owner registry,
    // which a fresh app dir has not initialized, and the retry would then find
    // that half-created row instead of running again.
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let (launcher, _launches) = support::counting_failing_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let gate = tempfile::tempdir().unwrap();
    let (started, release) = (gate.path().join("started"), gate.path().join("release"));
    let hook = format!(
        ": > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
        started.display(),
        release.display()
    );
    let project = project_with_on_create_hooks(&[hook.as_str()]);
    let mut body = serde_json::json!({
        "title": "cancelled-create", "path": project.path(), "tool": "claude",
        "view": "structured", "profile": "test", "trust_hooks": true,
        "trust_review": reviewed_creation_trust("test", project.path()),
        "idempotency_key": "cancelled-create",
    });
    body["path"] = serde_json::to_value(project.path()).unwrap();

    let create = tokio::spawn({
        let (state, body) = (state.clone(), body.clone());
        async move { post_create_raw(&state, body).await }
    });
    wait_for("the on_create hook to start", || started.exists()).await;

    // The reservation is published before provisioning, and the hook running
    // means the creation is registered, so its id addresses a live entry.
    let reserved = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .find(|row| row.idempotency_key.as_deref() == Some("cancelled-create"))
            .map(|row| row.id.clone())
            .expect("a reserved row carries the create's idempotency key")
    };
    assert!(
        state.session_service.cancel_creation(&reserved),
        "the in-flight creation must be cancellable"
    );
    std::fs::write(&release, "").unwrap();
    let (status, code, body_json) = create.await.unwrap();
    assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body_json}");
    assert_eq!(code.as_deref(), Some("creation_cancelled"), "{body_json}");

    let (again, session) = post_create(&state, body).await;
    assert_eq!(again, axum::http::StatusCode::CREATED, "{again} {session}");
    assert!(
        state
            .create_progress
            .recent_failure("cancelled-create")
            .is_none(),
        "a cancelled create must not occupy a replay slot"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn import_requires_a_listed_id_in_its_cwd_on_a_plain_host_session() {
    use crate::session::test_support::isolate_home;
    let tmp = tempfile::tempdir().unwrap();
    let claude = tmp.path().join("claude");
    let project = tmp.path().join("proj");
    let other = tmp.path().join("other");
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let pi_acp = bin.join("pi-acp");
    std::fs::write(
        &pi_acp,
        format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"list":{{}}}}}}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[{{"sessionId":"listed","cwd":"{}"}}]}}}}\n' "$id" ;;
  esac
done
"#,
            project.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        &pi_acp,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
    )
    .unwrap();
    crate::session::test_support::write_stub_adapter(&bin, "claude-agent-acp");
    let path = std::env::join_paths(
        std::iter::once(bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let _env = isolate_home(tmp.path())
        .and_set("CLAUDE_CONFIG_DIR", &claude)
        .and_set("PATH", path)
        .and_set("AOE_ACP_ADAPTERS_DIR", &bin);
    let store = claude.join("projects").join("-proj");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join("listed.jsonl"),
        format!(
            r#"{{"type":"user","cwd":"{}","message":{{"role":"user","content":"hi"}}}}"#,
            project.display()
        ),
    )
    .unwrap();

    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let other = other.to_string_lossy().into_owned();
    for (extra, message) in [
        (
            serde_json::json!({ "agent_name": "wrapper" }),
            "requires a built-in ACP agent",
        ),
        (
            serde_json::json!({ "scratch": true, "path": "" }),
            "cannot use scratch",
        ),
        (
            serde_json::json!({ "extra_repo_paths": ["/x"] }),
            "cannot use scratch",
        ),
        (serde_json::json!({ "sandbox": true }), "cannot use scratch"),
        (
            serde_json::json!({ "worktree_branch": "feat/x" }),
            "cannot use scratch",
        ),
        (serde_json::json!({ "path": other }), "Unknown session"),
        (
            serde_json::json!({ "import_acp_session_id": "unlisted" }),
            "Unknown session",
        ),
        (
            serde_json::json!({ "tool": "pi", "path": other }),
            "Unknown session",
        ),
        (
            serde_json::json!({ "tool": "pi", "import_acp_session_id": "unlisted" }),
            "Unknown session",
        ),
    ] {
        let mut body = serde_json::json!({
            "path": project.to_string_lossy(),
            "tool": "claude",
            "title": "imported",
            "import_acp_session_id": "listed",
        });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let (status, json) = post_create(&state, body).await;
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "{extra}: {json}"
        );
        assert!(
            json["message"]
                .as_str()
                .unwrap_or_default()
                .contains(message),
            "{extra}: {json}"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn failed_forced_trash_drop_requires_selected_identity_and_returns_receipt() {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    let profile = "failed-trash-drop";
    let mut row = Instance::new("failed forced purge", "");
    let root = crate::session::scratch::provision_scratch_dir(&row.id).unwrap();
    row.project_path = root.to_string_lossy().into_owned();
    row.scratch = true;
    let payload = root.join("retained-files");
    std::fs::write(&payload, b"must survive metadata drop").unwrap();
    row.source_profile = profile.into();
    row.view = crate::session::View::Structured;
    row.trash();
    row.lifecycle_generation = 4;
    row.record_failed_purge(true);
    crate::server::test_support::seed_instances_on_disk_for_test(profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)
            .unwrap()
            .metadata;
    for (marker, generation, trashed_at, identity, status) in [
        (
            None,
            Some(4),
            row.trashed_at,
            row.trash_lifecycle_id.clone(),
            StatusCode::CONFLICT,
        ),
        (
            Some(false),
            Some(4),
            row.trashed_at,
            row.trash_lifecycle_id.clone(),
            StatusCode::CONFLICT,
        ),
        (
            Some(true),
            None,
            row.trashed_at,
            row.trash_lifecycle_id.clone(),
            StatusCode::BAD_REQUEST,
        ),
        (
            Some(true),
            Some(4),
            None,
            row.trash_lifecycle_id.clone(),
            StatusCode::BAD_REQUEST,
        ),
        (
            Some(true),
            Some(4),
            row.trashed_at,
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            Some(true),
            Some(4),
            row.trashed_at,
            Some(uuid::Uuid::new_v4().to_string()),
            StatusCode::CONFLICT,
        ),
    ] {
        let worker_state = state.clone();
        let id = row.id.clone();
        tokio::task::spawn_blocking(move || {
            let native = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                profile,
                Some(id.clone()),
            )
            .unwrap();
            (&native as &dyn crate::session::SessionStore)
                .update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                    row.failed_purge = None;
                    if let Some(forced) = marker {
                        row.record_failed_purge(forced);
                    }
                    Ok(())
                })
                .unwrap();
        })
        .await
        .unwrap();
        state.runtime.publish(&state).await.unwrap();
        let storage = Storage::open_unwatched(profile).unwrap();
        let before = std::fs::read(storage.sessions_path()).unwrap();
        let mut status_rx = state.status_tx.subscribe();
        let response = delete_session(
            State(state.clone()),
            Path(row.id.clone()),
            Some(Json(DeleteSessionBody {
                expected_trash: true,
                expected_trashed_at: trashed_at,
                expected_trash_lifecycle_id: identity.clone(),
                expected_generation: generation,
                drop_failed: true,
                ..Default::default()
            })),
        )
        .await
        .into_response();
        assert_eq!(
            response.status(),
            status,
            "marker={marker:?}, generation={generation:?}, trashed_at={trashed_at:?}"
        );
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
        assert!(
            status_rx.try_recv().is_err(),
            "refusals never reserve a purge"
        );
        assert_eq!(
            std::fs::read(&payload).unwrap(),
            b"must survive metadata drop"
        );
        let stored = Storage::open_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(stored[0].id, row.id);
        assert_eq!(stored[0].lifecycle_generation, 4);
        assert_eq!(stored[0].failed_purge_forced(), marker);
        assert_eq!(
            state
                .runtime
                .snapshot(&state)
                .await
                .unwrap()
                .value
                .contents
                .sessions[0]
                .failed_purge_forced,
            marker
        );
    }
    for (generation, status) in [(3, StatusCode::CONFLICT), (4, StatusCode::OK)] {
        let response = delete_session(
            State(state.clone()),
            Path(row.id.clone()),
            Some(Json(DeleteSessionBody {
                expected_trash: true,
                expected_trashed_at: row.trashed_at,
                expected_trash_lifecycle_id: row.trash_lifecycle_id.clone(),
                expected_generation: Some(generation),
                drop_failed: true,
                ..Default::default()
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), status);
        assert_eq!(
            std::fs::read(&payload).unwrap(),
            b"must survive metadata drop"
        );
        let stored = Storage::open_unwatched(profile).unwrap().load().unwrap();
        let snapshot = state.runtime.snapshot(&state).await.unwrap();
        if generation == 3 {
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].failed_purge_forced(), Some(true));
            assert_eq!(
                snapshot.value.contents.sessions[0].failed_purge_forced,
                Some(true)
            );
        } else {
            assert!(stored.is_empty());
            assert!(snapshot.value.contents.sessions.is_empty());
            assert_eq!(
                response
                    .headers()
                    .get(crate::daemon::RUNTIME_EPOCH_HEADER)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                snapshot.value.cursor.epoch
            );
            assert_eq!(
                response
                    .headers()
                    .get(crate::daemon::RUNTIME_REVISION_HEADER)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                snapshot.value.cursor.revision.to_string()
            );
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn same_timestamp_retrash_rejects_stale_force_and_drop_consent() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir()?)?;
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let profile = "same-clock-trash-consent";
    let mut selected = Instance::new("selected trash", "");
    let root = crate::session::scratch::provision_scratch_dir(&selected.id)?;
    selected.project_path = root.to_string_lossy().into_owned();
    selected.scratch = true;
    selected.source_profile = profile.into();
    selected.view = crate::session::View::Structured;
    selected.trash();
    selected.lifecycle_generation = 4;
    selected.record_failed_purge(true);
    let mut current = selected.clone();
    current.untrash();
    current.trash();
    current.trashed_at = selected.trashed_at;
    current.record_failed_purge(true);
    assert_ne!(current.trash_lifecycle_id, selected.trash_lifecycle_id);
    let payload = root.join("retained-files");
    std::fs::write(&payload, b"same-clock retrash survives")?;
    crate::server::test_support::seed_instances_on_disk_for_test(profile, vec![current.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![current.clone()]);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    let storage = Storage::open_unwatched(profile)?;
    let before = std::fs::read(storage.sessions_path())?;
    for drop_failed in [false, true] {
        let response = delete_session(
            State(state.clone()),
            Path(selected.id.clone()),
            Some(Json(DeleteSessionBody {
                expected_trash: true,
                expected_trashed_at: selected.trashed_at,
                expected_trash_lifecycle_id: selected.trash_lifecycle_id.clone(),
                expected_generation: Some(selected.lifecycle_generation),
                force_failed: !drop_failed,
                drop_failed,
                use_cleanup_defaults: true,
                ..Default::default()
            })),
        )
        .await
        .into_response();
        if drop_failed {
            assert_eq!(response.status(), StatusCode::CONFLICT);
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let outcome: crate::daemon::PurgeOutcome = serde_json::from_slice(&bytes)?;
            assert!(matches!(
                outcome,
                crate::daemon::PurgeOutcome::Kept {
                    teardown_started: false,
                    ..
                }
            ));
        }
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        assert_eq!(std::fs::read(&payload)?, b"same-clock retrash survives");
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(
            snapshot.value.contents.sessions[0].trash_lifecycle_id,
            current.trash_lifecycle_id
        );
        assert_eq!(
            snapshot.value.contents.sessions[0].failed_purge_forced,
            Some(true)
        );
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn workspace_purge_retains_changed_trash_lifecycles_and_requires_complete_consent(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir()?;
    crate::session::purge_owners::initialize(&app)?;
    crate::tmux::tool_retirement::initialize(&app)?;
    let profile = "workspace-trash-consent";
    for case in [
        "restored",
        "retrashed",
        "generation",
        "timestamp",
        "missing",
        "matching",
    ] {
        let mut selected = Instance::new("selected trash", "");
        let root = crate::session::scratch::provision_scratch_dir(&selected.id)?;
        selected.project_path = root.to_string_lossy().into_owned();
        selected.scratch = true;
        selected.source_profile = profile.into();
        selected.view = crate::session::View::Structured;
        selected.trash();
        selected.lifecycle_generation = 7;
        let mut current = selected.clone();
        match case {
            "restored" => current.untrash(),
            "retrashed" => {
                current.untrash();
                current.trash();
                current.trashed_at = selected.trashed_at;
                current.lifecycle_generation = selected.lifecycle_generation;
                assert_ne!(current.trash_lifecycle_id, selected.trash_lifecycle_id);
            }
            "generation" => current.lifecycle_generation += 1,
            "timestamp" => {
                current.trashed_at = selected
                    .trashed_at
                    .map(|at| at + crate::time::Duration::seconds(1));
            }
            _ => {}
        }
        let payload = root.join("owned-content");
        std::fs::write(&payload, b"selected lifecycle owns this content")?;
        crate::server::test_support::seed_instances_on_disk_for_test(
            profile,
            vec![current.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![current]);
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let storage = Storage::open_unwatched(profile)?;
        let before = std::fs::read(storage.sessions_path())?;
        let mut body = DeleteWorkspaceBody {
            session_ids: vec![selected.id.clone()],
            expected_trash: true,
            force_delete: true,
            trash_consents: std::collections::HashMap::from([(
                selected.id.clone(),
                super::delete::TrashPurgeConsent {
                    expected_trashed_at: selected.trashed_at.unwrap(),
                    expected_trash_lifecycle_id: selected.trash_lifecycle_id.unwrap(),
                    expected_generation: selected.lifecycle_generation,
                },
            )]),
            ..Default::default()
        };
        if case == "missing" {
            body.trash_consents.clear();
        }
        let response = delete_workspace(State(state.clone()), Some(Json(body)))
            .await
            .into_response();
        assert_eq!(
            response.status(),
            if case == "missing" {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::OK
            },
            "{case}"
        );
        if case == "matching" {
            let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
            let result: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(result["deleted"], serde_json::json!([selected.id]));
            assert!(storage.load()?.is_empty());
            assert!(!payload.exists());
        } else {
            assert_eq!(std::fs::read(storage.sessions_path())?, before, "{case}");
            assert_eq!(
                std::fs::read(&payload)?,
                b"selected lifecycle owns this content",
                "{case}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn committed_setting_reports_unconfirmed_until_canonical_recovery() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("setting adoption", "/tmp");
    row.source_profile = "default".into();
    row.view = crate::session::View::Structured;
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let storage = Storage::open_unwatched("default")?;
    let failing_state = state.clone();
    let response = super::update::commit_profile_update(
        &state,
        "default".into(),
        "pin adoption",
        move |rows| {
            rows[0].pinned_at = Some(crate::time::Timestamp::now());
            failing_state
                .canonical_metadata
                .blocking_write()
                .profiles
                .clear();
        },
        None,
    )
    .await
    .expect_err("a persisted edit without canonical adoption cannot return success");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!response.headers().contains_key("aoe-runtime-epoch"));
    assert!(!response.headers().contains_key("aoe-runtime-revision"));
    let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(body["error"], "outcome_unconfirmed");
    assert!(storage.load()?[0].pinned_at.is_some());
    assert!(state.instances.read().await[0].pinned_at.is_none());
    assert!(matches!(
        *state.canonical_health.read().await,
        crate::daemon::RuntimeHealth::Degraded { .. }
    ));

    let loaded = crate::server::reload::load_all_profiles(&state.file_watch)?;
    crate::server::reload::reload_state_instances_from_disk(
        &state,
        loaded.instances.into(),
        Vec::new(),
        crate::server::state::StatusSource::DiskOnly,
        0,
        Ok(loaded.metadata),
        Default::default(),
    )
    .await;
    assert_eq!(
        *state.canonical_health.read().await,
        crate::daemon::RuntimeHealth::Healthy
    );
    let snapshot = state.runtime.snapshot(&state).await?;
    assert!(snapshot.value.contents.sessions[0].pinned_at.is_some());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn workspace_trash_consent_follows_siblings_and_protects_the_shared_owner(
) -> anyhow::Result<()> {
    fn git(dir: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
    for changed_sibling in [false, true] {
        let tmp = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
        let app = crate::session::get_app_dir()?;
        crate::session::purge_owners::initialize(&app)?;
        crate::tmux::tool_retirement::initialize(&app)?;
        let repo = tmp.path().join("repo");
        let checkout = tmp.path().join("checkout");
        std::fs::create_dir(&repo)?;
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["commit", "--allow-empty", "-m", "init"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "selected",
                checkout.to_str().unwrap(),
            ],
        );
        let payload = checkout.join("owned-content");
        std::fs::write(&payload, b"shared selected worktree")?;
        let profile = "workspace-owner-consent";
        let mut selected = Vec::new();
        for (title, managed, generation) in [
            ("owner", true, 11),
            ("first", false, 22),
            ("second", false, 33),
        ] {
            let mut row = Instance::new(title, checkout.to_str().unwrap());
            row.source_profile = profile.into();
            row.view = crate::session::View::Structured;
            row.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "selected".into(),
                main_repo_path: repo.to_string_lossy().into_owned(),
                managed_by_aoe: managed,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            row.trash();
            row.lifecycle_generation = generation;
            selected.push(row);
        }
        let mut current = selected.clone();
        if changed_sibling {
            current[1].untrash();
            current[1].trash();
            current[1].trashed_at = selected[1].trashed_at;
            current[1].lifecycle_generation = selected[1].lifecycle_generation;
            assert_ne!(
                current[1].trash_lifecycle_id,
                selected[1].trash_lifecycle_id
            );
        }
        crate::server::test_support::seed_instances_on_disk_for_test(profile, current.clone());
        let state = crate::server::test_support::build_test_app_state(current);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let response = delete_workspace(
            State(state),
            Some(Json(DeleteWorkspaceBody {
                session_ids: selected.iter().map(|row| row.id.clone()).collect(),
                expected_trash: true,
                trash_consents: selected
                    .iter()
                    .map(|row| {
                        (
                            row.id.clone(),
                            super::delete::TrashPurgeConsent {
                                expected_trashed_at: row.trashed_at.unwrap(),
                                expected_trash_lifecycle_id: row
                                    .trash_lifecycle_id
                                    .clone()
                                    .unwrap(),
                                expected_generation: row.lifecycle_generation,
                            },
                        )
                    })
                    .collect(),
                force_delete: true,
                delete_worktree: true,
                delete_branch: true,
                ..Default::default()
            })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
        let outcome: serde_json::Value = serde_json::from_slice(&bytes)?;
        let stored = Storage::open_unwatched(profile)?.load()?;
        if changed_sibling {
            assert_eq!(outcome["deleted"], serde_json::json!([]));
            assert_eq!(stored.len(), 3);
            assert_eq!(std::fs::read(&payload)?, b"shared selected worktree");
            assert!(checkout.join(".git").exists());
        } else {
            assert!(stored.is_empty(), "{outcome}");
            assert!(!checkout.exists(), "{outcome}");
        }
    }
    Ok(())
}

/// A structured create whose adapter resolves nowhere is refused with a
/// stable code before anything is provisioned; the cases the check exempts
/// never get that code.
#[tokio::test]
#[serial_test::serial]
async fn create_refuses_a_structured_session_without_its_adapter() {
    let _home = crate::session::test_support::isolate_app_dir();
    let adapter = format!("aoe-test-adapter-{}", std::process::id());
    crate::session::config::update_config(|config| {
        config
            .session
            .custom_agents
            .insert("fake".into(), "true".into());
        config
            .session
            .agent_acp_cmd
            .insert("fake".into(), adapter.clone());
    })
    .unwrap();
    let project = tempfile::tempdir().unwrap();
    let _path = crate::session::test_support::EnvGuard::set(&[("PATH", project.path())]);
    let path = project.path().display().to_string();
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    // Holds the only worker slot, so an exempt create that gets through never launches an agent.
    state.acp_supervisor.test_insert_worker("occupant").await;
    let base = |extra: serde_json::Value| {
        let mut body = serde_json::json!({ "title": "no-adapter", "path": path, "tool": "fake" });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let refused = [
        serde_json::json!({ "view": "structured" }),
        serde_json::json!({ "view": "structured", "scratch": true, "path": "" }),
        // An import is structured whatever `view` says.
        serde_json::json!({ "import_acp_session_id": "native-1" }),
        serde_json::json!({ "view": "structured", "fork_from": "parent-1" }),
        serde_json::json!({ "view": "structured", "tool": "claude", "agent_name": "fake" }),
        // The session's command can't stand in for a custom agent's ACP command.
        serde_json::json!({ "view": "structured", "command_override": "true acp" }),
    ];
    for extra in refused {
        let (status, body) = post_create(&state, base(extra.clone())).await;
        assert_eq!(
            status,
            axum::http::StatusCode::BAD_REQUEST,
            "{extra}: {body}"
        );
        assert_eq!(body["error"], "acp_adapter_missing", "{extra}: {body}");
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.contains(&adapter)),
            "{extra}: {body}"
        );
        assert!(state.instances.read().await.is_empty(), "{extra}");
        assert!(
            crate::server::test_support::load_instances_from_disk_for_test("default").is_empty(),
            "{extra}"
        );
    }
    let exempt = [
        serde_json::json!({ "view": "structured", "sandbox": true }),
        // It replaces an adapter that is the agent's own CLI, so that's what is checked.
        serde_json::json!({ "view": "structured", "tool": "gemini", "command_override": "/bin/sh" }),
        serde_json::json!({ "view": "terminal" }),
    ];
    for extra in exempt {
        // Past the check the create may fail later with no JSON body; only the code matters here.
        let (_, bytes) = post_create_bytes(&state, base(extra.clone())).await;
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_ne!(body["error"], "acp_adapter_missing", "{extra}: {body}");
    }
    // An on_create hook may install the adapter before launch, so it isn't refused, unless
    // the create skips the repository's hooks or skips on_create.
    let hooked = project_with_on_create_hooks(&["npm install"]);
    let hooked_path = hooked.path().display().to_string();
    let refused_for = |extra: serde_json::Value| {
        let (state, request) = (state.clone(), base(extra.clone()));
        async move {
            let (_, bytes) = post_create_bytes(&state, request).await;
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (
                body["error"] == "acp_adapter_missing",
                format!("{extra}: {body}"),
            )
        }
    };
    for (trust_hooks, skip, refused) in [
        (None, false, false),
        (Some(true), false, false),
        (Some(false), false, true),
        (None, true, true),
    ] {
        let mut extra = serde_json::json!({
            "view": "structured", "path": hooked_path, "skip_on_create": skip,
        });
        if let Some(trust) = trust_hooks {
            extra["trust_hooks"] = serde_json::json!(trust);
        }
        let (got, detail) = refused_for(extra).await;
        assert_eq!(got, refused, "{detail}");
    }
    crate::session::config::update_config(|config| {
        config.hooks.on_create = vec!["npm install".into()];
    })
    .unwrap();
    for (skip, refused) in [(false, false), (true, true)] {
        let extra = serde_json::json!({ "view": "structured", "skip_on_create": skip });
        let (got, detail) = refused_for(extra).await;
        assert_eq!(got, refused, "profile on_create: {detail}");
    }
}

/// Recreate goes through the restart: the container is removed under the launch reservation,
/// then the relaunch, tmux or the structured Worker's respawn, creates a new one from the local
/// image. Only a sandboxed, free, writable session gets that far.
#[tokio::test]
#[serial_test::serial]
async fn recreate_container_removes_the_container_before_the_agent_restarts() -> anyhow::Result<()>
{
    use std::os::unix::fs::PermissionsExt;
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let bin = tempfile::tempdir()?;
    let calls = bin.path().join("runtime-calls");
    // Removal succeeds, the image is local and a container reads as gone, so a relaunch stops
    // at creating the new container.
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = rm ]; then exit 0; fi\n\
                 case \"$*\" in \"image inspect\"*) exit 0;; *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;; esac\n\
                 echo 'permission denied' >&2\nexit 1\n",
                calls.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let project = tempfile::tempdir()?;

    // (case, structured, sandboxed, read_only, busy, refusal); no refusal means recreated.
    let cases = [
        ("terminal", false, true, false, false, None),
        ("structured", true, true, false, false, None),
        (
            "not sandboxed",
            false,
            false,
            false,
            false,
            Some(StatusCode::CONFLICT),
        ),
        (
            "read only",
            false,
            true,
            true,
            false,
            Some(StatusCode::FORBIDDEN),
        ),
        ("busy", false, true, false, true, Some(StatusCode::CONFLICT)),
    ];
    for (case, structured, sandboxed, read_only, busy, refusal) in cases {
        let _ = std::fs::remove_file(&calls);
        let mut row = Instance::new(case, project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.status = Status::Stopped;
        if structured {
            row.view = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
            row.mark_idle_dormant();
        }
        if sandboxed {
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: "recreate-test".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
        }
        if busy {
            row.try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )?;
        }
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let container = crate::containers::DockerContainer::from_session_id(&row.id).name;
        let state = crate::server::test_support::build_test_app_state_impl(
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            None,
            false,
            |s| s.read_only = read_only,
            std::convert::identity,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let response = recreate_container(State(state.clone()), Path(row.id.clone())).await;
        let code = response.status();
        let body = axum::body::to_bytes(response.into_body(), 8192).await?;
        let body = String::from_utf8_lossy(&body);
        let log = std::fs::read_to_string(&calls).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        let removals: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("rm ") && lines[i].ends_with(&container))
            .collect();
        let created = lines
            .iter()
            .position(|line| line.starts_with("run ") || line.starts_with("create "));
        match refusal {
            Some(expected) => {
                assert_eq!(code, expected, "{case}: {body}");
                assert!(removals.is_empty() && created.is_none(), "{case}: {log}");
            }
            None => {
                // The fake runtime fails the create, so the relaunch itself fails.
                assert!(!code.is_success(), "{case}: {code} {body}");
                assert_eq!(removals.len(), 1, "{case}: {log}");
                assert!(
                    created.is_some_and(|at| at > removals[0]),
                    "{case}: no container was created after the removal:\n{log}"
                );
            }
        }
    }
    Ok(())
}

/// One request purges the requested profile's trash, skips a busy row, and leaves
/// other profiles and live rows alone.
#[tokio::test]
async fn empty_trash_purges_one_profiles_trash_and_reports_busy_rows() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let root = crate::session::get_app_dir()?;
    crate::session::purge_owners::initialize(&root)?;
    crate::tmux::tool_retirement::initialize(&root)?;
    let (profile, other) = ("empty-trash-bulk", "empty-trash-other");
    let project = tempfile::tempdir()?;
    let row = |title: &str, profile: &str, trashed: bool| {
        let mut row = Instance::new(title, project.path().to_str().unwrap());
        row.source_profile = profile.into();
        if trashed {
            row.trash();
        }
        row
    };
    let (a, b) = (row("a", profile, true), row("b", profile, true));
    let mut busy = row("busy", profile, true);
    busy.try_acquire_lifecycle_reservation(
        LifecycleOperation::Restore,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;
    let live = row("live", profile, false);
    let elsewhere = row("elsewhere", other, true);
    for (name, rows) in [
        (
            profile,
            vec![a.clone(), b.clone(), busy.clone(), live.clone()],
        ),
        (other, vec![elsewhere.clone()]),
    ] {
        crate::server::test_support::seed_instances_on_disk_for_test(name, rows);
    }
    let state = crate::server::test_support::build_test_app_state(vec![
        a.clone(),
        b.clone(),
        busy.clone(),
        live.clone(),
        elsewhere.clone(),
    ]);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let response = empty_trash(
        State(state.clone()),
        Ok(Json(crate::daemon::EmptyTrashBody {
            profile: profile.into(),
        })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    let outcome = &body;
    let mut purged: Vec<_> = outcome["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["id"].as_str().unwrap().to_owned(), s["status"].clone()))
        .collect();
    purged.sort_by(|l, r| l.0.cmp(&r.0));
    let mut expected = vec![
        (a.id.clone(), "deleted".into()),
        (b.id.clone(), "deleted".into()),
    ];
    expected.sort_by(|l: &(String, serde_json::Value), r| l.0.cmp(&r.0));
    assert_eq!(purged, expected, "{body}");
    let failures = outcome["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1, "{body}");
    assert_eq!(failures[0]["id"], busy.id);
    assert_eq!(failures[0]["code"], "lifecycle_busy");

    let mut left: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .map(|row| row.id.clone())
        .collect();
    left.sort();
    let mut kept = vec![busy.id, live.id, elsewhere.id];
    kept.sort();
    assert_eq!(left, kept);
    Ok(())
}

#[tokio::test]
async fn empty_trash_refuses_an_unknown_profile() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    let response = empty_trash(
        State(state),
        Ok(Json(crate::daemon::EmptyTrashBody {
            profile: "no-such-profile".into(),
        })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// A row moved to another profile while an earlier row is purging must survive.
#[tokio::test]
async fn empty_trash_skips_a_row_moved_to_another_profile_mid_purge() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let root = crate::session::get_app_dir()?;
    crate::session::purge_owners::initialize(&root)?;
    crate::tmux::tool_retirement::initialize(&root)?;
    let (profile, other) = ("empty-trash-race", "empty-trash-race-dest");
    let project = tempfile::tempdir()?;
    let row = |id: &str, profile: &str| {
        let mut row = Instance::new(id, project.path().to_str().unwrap());
        row.id = id.into();
        row.source_profile = profile.into();
        row.trash();
        row
    };
    let (first, second) = (row("a-first", profile), row("b-second", profile));
    crate::server::test_support::seed_instances_on_disk_for_test(
        profile,
        vec![first.clone(), second.clone()],
    );
    crate::server::test_support::seed_instances_on_disk_for_test(other, Vec::new());
    let state =
        crate::server::test_support::build_test_app_state(vec![first.clone(), second.clone()]);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let submission = state.session_service.prompt_submission(&first.id).await;
    let mut claims = state.session_service.watch_submission_claims();
    let request = tokio::spawn(empty_trash(
        State(state.clone()),
        Ok(Json(crate::daemon::EmptyTrashBody {
            profile: profile.into(),
        })),
    ));
    let claimed = tokio::time::timeout(std::time::Duration::from_secs(10), claims.recv())
        .await?
        .expect("claim channel open");
    assert_eq!(claimed, first.id, "the handler is parked on the first row");
    let mut moved = second.clone();
    moved.source_profile = other.into();
    crate::server::test_support::seed_instances_on_disk_for_test(profile, vec![first.clone()]);
    crate::server::test_support::seed_instances_on_disk_for_test(other, vec![moved.clone()]);
    state
        .instances
        .write()
        .await
        .iter_mut()
        .find(|row| row.id == second.id)
        .unwrap()
        .source_profile = other.into();
    drop(submission);

    let response = tokio::time::timeout(std::time::Duration::from_secs(10), request).await??;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    let purged: Vec<_> = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(purged, [first.id.as_str()], "{body}");
    assert!(body["failures"].as_array().unwrap().is_empty(), "{body}");
    assert!(state
        .instances
        .read()
        .await
        .iter()
        .any(|row| row.id == second.id && row.is_trashed()));
    Ok(())
}

/// A client that disconnects mid-purge must not abort the owned batch.
#[tokio::test]
async fn empty_trash_batch_survives_the_client_disconnecting() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let root = crate::session::get_app_dir()?;
    crate::session::purge_owners::initialize(&root)?;
    crate::tmux::tool_retirement::initialize(&root)?;
    let profile = "empty-trash-disconnect";
    let project = tempfile::tempdir()?;
    let mut row = Instance::new("only", project.path().to_str().unwrap());
    row.source_profile = profile.into();
    row.trash();
    crate::server::test_support::seed_instances_on_disk_for_test(profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let submission = state.session_service.prompt_submission(&row.id).await;
    let mut claims = state.session_service.watch_submission_claims();
    let mut request = Box::pin(empty_trash(
        State(state.clone()),
        Ok(Json(crate::daemon::EmptyTrashBody {
            profile: profile.into(),
        })),
    ));
    assert!(futures_util::poll!(request.as_mut()).is_pending());
    let claimed = tokio::time::timeout(std::time::Duration::from_secs(10), claims.recv())
        .await?
        .expect("claim channel open");
    assert_eq!(claimed, row.id, "the batch is parked on the row");
    drop(request);
    drop(submission);

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while state
            .instances
            .read()
            .await
            .iter()
            .any(|existing| existing.id == row.id)
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

/// A row restored, edited and retrashed while an earlier row purges is kept with its edits.
#[tokio::test]
async fn empty_trash_keeps_a_row_retrashed_after_selection() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let root = crate::session::get_app_dir()?;
    crate::session::purge_owners::initialize(&root)?;
    crate::tmux::tool_retirement::initialize(&root)?;
    let profile = "empty-trash-retrash";
    let project = tempfile::tempdir()?;
    let row = |id: &str| {
        let mut row = Instance::new(id, project.path().to_str().unwrap());
        row.id = id.into();
        row.source_profile = profile.into();
        row.trash();
        row
    };
    let (first, second) = (row("a-first"), row("b-second"));
    crate::server::test_support::seed_instances_on_disk_for_test(
        profile,
        vec![first.clone(), second.clone()],
    );
    let state =
        crate::server::test_support::build_test_app_state(vec![first.clone(), second.clone()]);
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

    let submission = state.session_service.prompt_submission(&first.id).await;
    let mut claims = state.session_service.watch_submission_claims();
    let request = tokio::spawn(empty_trash(
        State(state.clone()),
        Ok(Json(crate::daemon::EmptyTrashBody {
            profile: profile.into(),
        })),
    ));
    let claimed = tokio::time::timeout(std::time::Duration::from_secs(10), claims.recv())
        .await?
        .expect("claim channel open");
    assert_eq!(claimed, first.id, "the handler is parked on the first row");
    let mut retrashed = second.clone();
    retrashed.untrash();
    retrashed.title = "edited while the batch ran".into();
    retrashed.lifecycle_generation += 1;
    retrashed.trash();
    crate::server::test_support::seed_instances_on_disk_for_test(
        profile,
        vec![first.clone(), retrashed.clone()],
    );
    *state
        .instances
        .write()
        .await
        .iter_mut()
        .find(|row| row.id == second.id)
        .unwrap() = retrashed.clone();
    drop(submission);

    let response = tokio::time::timeout(std::time::Duration::from_secs(10), request).await??;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&bytes)?;
    let outcomes: Vec<_> = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["id"].as_str().unwrap(), s["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        outcomes,
        [(first.id.as_str(), "deleted"), (second.id.as_str(), "kept")],
        "{body}"
    );
    assert!(body["failures"].as_array().unwrap().is_empty(), "{body}");
    let kept = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == second.id)
        .cloned()
        .expect("the retrashed row survives");
    assert_eq!(kept.title, "edited while the batch ran");
    assert!(kept.is_trashed());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn cli_deferred_creation_runs_create_hooks_once_without_launching() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let marker = tempfile::tempdir().unwrap();
    let created = marker.path().join("created");
    let launched = marker.path().join("launched");
    let project = project_with_on_create_hooks(&[]);
    std::fs::write(
        project.path().join(".agent-of-empires/config.toml"),
        format!(
            "[hooks]\non_create = [{:?}]\non_launch = [{:?}]\n",
            format!("echo created >> '{}'", created.display()),
            format!("touch '{}'; false", launched.display()),
        ),
    )
    .unwrap();
    let review = reviewed_creation_trust("test", project.path());
    let body = serde_json::json!({
        "title": "deferred", "path": project.path(), "tool": "",
        "profile": "test", "view": "terminal", "cli": {},
        "trust_hooks": true, "trust_review": review, "idempotency_key": "deferred",
    });
    let (status, first) = post_create(&state, body.clone()).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{first}");
    let (status, replay) = post_create(&state, body).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{replay}");
    assert_eq!(first["id"], replay["id"]);
    assert_eq!(std::fs::read_to_string(created).unwrap(), "created\n");
    assert!(!launched.exists());
    let rows = state.instances.read().await;
    let row = rows
        .iter()
        .find(|row| row.id == first["id"].as_str().unwrap())
        .unwrap();
    assert_eq!(row.status, Status::Stopped);
    assert!(row.lifecycle_reservation.is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn cli_parent_selection_preserves_prefixes_and_allows_grandchildren() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let body = |title: &str, parent: Option<&str>| {
        serde_json::json!({
            "title": title, "path": project.path(), "tool": "", "profile": "test",
            "group": "aoe", "cli": {"parent": parent},
        })
    };
    let (status, parent) = post_create(&state, body("parent", None)).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{parent}");
    let id = parent["id"].as_str().unwrap();
    let (status, child) = post_create(&state, body("child", Some(&id[..8]))).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{child}");
    assert_eq!(child["parent_session_id"], parent["id"]);
    assert_eq!(child["group_path"], "aoe");
    let (status, grandchild) = post_create(&state, body("grandchild", child["id"].as_str())).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{grandchild}");
    assert_eq!(grandchild["parent_session_id"], child["id"]);
}

#[tokio::test]
#[serial_test::serial]
async fn cli_generated_worktree_avoids_existing_directories_without_renaming_branch() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let (project, repo) = crate::git::test_support::init_repo();
    let root = tempfile::tempdir().unwrap();
    crate::session::config::update_config(|config| {
        config.worktree.path_template = root.path().join("{branch}").to_string_lossy().into_owned();
    })
    .unwrap();
    for title in crate::session::civilizations::CIVILIZATIONS {
        let path = root.path().join(title.to_lowercase());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("owned-by-user"), b"preserve").unwrap();
    }
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let response = review_creation_trust(
        State(state.clone()),
        Ok(Json(
            serde_json::from_value(serde_json::json!({
                "path": project.path(), "profile": "test",
                "generated_worktree_branch": "feature/4466", "create_new_branch": true,
            }))
            .unwrap(),
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let preview: crate::daemon::CreationTrustReview = serde_json::from_slice(&bytes).unwrap();
    assert!(repo.find_reference("refs/heads/feature/4466").is_err());
    let (status, row) = post_create(&state, serde_json::json!({
        "path": project.path(), "tool": "", "profile": "test",
        "title": preview.suggested_title, "title_typed": true,
        "worktree_branch": "feature/4466", "create_new_branch": true,
        "base_branch": repo.head().unwrap().shorthand().unwrap(),
        "cli": {"generated_name": true, "no_submodules": true, "worktree_path_id": preview.worktree_path_id},
    })).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{row}");
    let title = row["title"].as_str().unwrap();
    assert!(!crate::session::civilizations::CIVILIZATIONS.contains(&title));
    let path = std::path::Path::new(row["project_path"].as_str().unwrap());
    assert!(path.join(".git").is_file());
    assert_eq!(
        crate::git::test_support::run_git(path, &["branch", "--show-current"]).trim(),
        "feature/4466"
    );
    assert_eq!(
        repo.find_reference("refs/heads/feature/4466")
            .unwrap()
            .target(),
        repo.head().unwrap().target()
    );
    for title in crate::session::civilizations::CIVILIZATIONS {
        assert_eq!(
            std::fs::read(root.path().join(title.to_lowercase()).join("owned-by-user")).unwrap(),
            b"preserve"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn cli_concurrent_duplicate_creation_runs_hooks_only_for_the_winner() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let marker = tempfile::tempdir().unwrap();
    let calls = marker.path().join("calls");
    let command = format!("echo created >> '{}'", calls.display());
    let project = project_with_on_create_hooks(&[&command]);
    let review = reviewed_creation_trust("test", project.path());
    let request = |key| {
        serde_json::json!({
            "title": "one owner", "path": project.path(), "tool": "", "profile": "test",
            "cli": {}, "trust_hooks": true, "trust_review": review, "idempotency_key": key,
        })
    };
    let (first, second) = tokio::join!(
        post_create(&state, request("first")),
        post_create(&state, request("second")),
    );
    let mut statuses = [first.0.as_u16(), second.0.as_u16()];
    statuses.sort();
    assert_eq!(statuses, [201, 400], "{first:?}, {second:?}");
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "created\n");
    let rows = state.instances.read().await;
    let owner = rows.iter().find(|row| row.title == "one owner").unwrap();
    assert_eq!(owner.status, crate::session::Status::Stopped);
    assert!(owner.lifecycle_reservation.is_none());
    assert_eq!(
        rows.iter().filter(|row| row.title == "one owner").count(),
        1
    );
}

#[tokio::test]
#[serial_test::serial]
async fn creation_boundary_cli_fork_reads_the_pinned_binding_across_agent_accounts() {
    let _home = crate::session::test_support::isolate_app_dir();
    let binding = qualified_parent_binding();
    let mut source = Instance::new("source", "/tmp");
    source.source_profile = "test".into();
    source.tool = "claude".into();
    source.agent_session_id = Some("superseded-conversation".into());
    source.resume_intent = crate::session::ResumeIntent::Cleared;
    source.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test("test", vec![source.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![source.clone()]);
    crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows[0].resume_intent = crate::session::ResumeIntent::Use(binding.session_id.clone());
            rows[0].resume_binding = Some(binding.clone());
            Ok(())
        })
        .unwrap();
    state.instances.write().await[0].status = Status::Running;
    for tool in ["claude", "claude-b"] {
        let body = create_body_from_json(serde_json::json!({
            "path": "/tmp", "profile": "test", "tool": tool, "cli": {},
        }));
        let seed = create::resolve_canonical_fork_seed(&state, &body, &source.id)
            .await
            .unwrap();
        let crate::session::ForkSeed::Terminal { parent, .. } = seed else {
            panic!("terminal creation must fork the native conversation");
        };
        assert_eq!(*parent, binding);
    }
    let other_project = tempfile::tempdir().unwrap();
    let body = create_body_from_json(serde_json::json!({
        "path": other_project.path(), "profile": "test", "tool": "claude", "cli": {},
    }));
    let refusal = create::resolve_canonical_fork_seed(&state, &body, &source.id)
        .await
        .unwrap_err();
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    {
        let canonical = state.instances.read().await;
        assert_eq!(canonical[0].status, Status::Running);
        assert_eq!(
            canonical[0].resume_intent,
            crate::session::ResumeIntent::Cleared
        );
    }
    {
        let mut canonical = state.instances.write().await;
        canonical[0].resume_intent = crate::session::ResumeIntent::Use(binding.session_id.clone());
        canonical[0].resume_binding = Some(binding.clone());
    }
    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows[0].resume_intent = crate::session::ResumeIntent::Cleared;
            rows[0].resume_binding = None;
            Ok(())
        })
        .unwrap();
    let body = create_body_from_json(serde_json::json!({
        "path": "/tmp", "profile": "test", "tool": "claude", "cli": {},
    }));
    let refusal = create::resolve_canonical_fork_seed(&state, &body, &source.id)
        .await
        .unwrap_err();
    assert_eq!(refusal.status(), StatusCode::BAD_REQUEST);
    // The message is the denial's own reason, not a fixed sentence.
    let message = assert_refusal_body(refusal, "fork_unsupported").await;
    assert!(message.starts_with("Nothing to fork:"), "{message}");

    let refusal = create::resolve_canonical_fork_seed(&state, &body, "missing-source")
        .await
        .unwrap_err();
    assert_eq!(refusal.status(), StatusCode::NOT_FOUND);
    assert_refusal_body(refusal, "not_found").await;

    let profile = "fork-after-profile-create";
    let created = crate::server::api::system::create_profile(
        State(state.clone()),
        Ok(Json(crate::daemon::CreateProfileBody {
            name: profile.into(),
        })),
    )
    .await
    .into_response();
    assert_eq!(created.status(), StatusCode::CREATED);
    let mut new_source = Instance::new("new profile parent", "/tmp");
    new_source.source_profile = profile.into();
    new_source.tool = "claude".into();
    new_source.resume_intent = crate::session::ResumeIntent::Use(binding.session_id.clone());
    new_source.resume_binding = Some(binding.clone());
    Storage::open_unwatched(profile)
        .unwrap()
        .update(|rows, _| {
            rows.push(new_source.clone());
            Ok(())
        })
        .unwrap();
    state.instances.write().await.push(new_source.clone());
    let body = create_body_from_json(serde_json::json!({
        "path": "/tmp", "profile": profile, "tool": "claude", "cli": {},
    }));
    let seed = create::resolve_canonical_fork_seed(&state, &body, &new_source.id)
        .await
        .unwrap();
    let crate::session::ForkSeed::Terminal { parent, .. } = seed else {
        panic!("a freshly acknowledged profile must support native forks");
    };
    assert_eq!(*parent, binding);

    let retired = tempfile::tempdir().unwrap();
    std::fs::rename(
        crate::session::get_profile_dir_path(profile).unwrap(),
        retired.path().join("retired"),
    )
    .unwrap();
    Storage::new_unwatched(profile)
        .unwrap()
        .update(|rows, _| {
            rows.push(new_source.clone());
            Ok(())
        })
        .unwrap();
    let refusal = create::resolve_canonical_fork_seed(&state, &body, &new_source.id)
        .await
        .unwrap_err();
    assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_refusal_body(refusal, "fork_source_unavailable").await;
}

async fn assert_refusal_body(response: axum::response::Response, code: &str) -> String {
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], code, "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(!message.is_empty(), "{body}");
    message.to_string()
}

#[tokio::test]
#[serial_test::serial]
async fn cli_cancellation_at_final_commit_removes_provisioned_scratch() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    crate::session::purge_owners::initialize(&app).unwrap();
    crate::tmux::tool_retirement::initialize(&app).unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let mut commits = state.session_service.arm_creation_commit();
    let create =
        tokio::spawn({
            let state = state.clone();
            async move {
                post_create_raw(&state, serde_json::json!({
            "path": "", "tool": "", "profile": "test", "scratch": true,
            "title": "cancel-at-commit", "cli": {}, "idempotency_key": "cancel-at-commit",
        })).await
            }
        });
    let (id, release) = tokio::time::timeout(std::time::Duration::from_secs(10), commits.recv())
        .await
        .unwrap()
        .unwrap();
    let path = {
        let rows = state.instances.read().await;
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.status, Status::Creating);
        std::path::PathBuf::from(&row.project_path)
    };
    assert!(path.is_dir());
    assert!(state.session_service.cancel_creation(&id));
    release.send(()).unwrap();
    let (status, code, body) = create.await.unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code.as_deref(), Some("creation_cancelled"));
    assert!(!path.exists());
    assert!(!state.instances.read().await.iter().any(|row| row.id == id));
    assert!(!Storage::open_unwatched("test")
        .unwrap()
        .load()
        .unwrap()
        .iter()
        .any(|row| row.id == id));
}

#[tokio::test]
#[serial_test::serial]
async fn cli_post_commit_failure_preserves_creation_and_reports_unknown_on_replay() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let project = tempfile::tempdir().unwrap();
    let body = serde_json::json!({
        "path": project.path(), "tool": "", "profile": "test",
        "title": "post-commit-failure", "view": "terminal",
        "cli": {}, "idempotency_key": "post-commit-failure",
    });
    let mut commits = state.session_service.arm_creation_commit();
    let request = tokio::spawn({
        let state = state.clone();
        let body = body.clone();
        async move { post_create_raw(&state, body).await }
    });
    let (id, release) = tokio::time::timeout(std::time::Duration::from_secs(10), commits.recv())
        .await
        .unwrap()
        .unwrap();
    let storage = Storage::open_unwatched("test").unwrap();
    let failure = storage.fail_writes_for_test();
    release.send(()).unwrap();
    let (status, code, response) =
        tokio::time::timeout(std::time::Duration::from_secs(10), request)
            .await
            .unwrap()
            .unwrap();
    drop(failure);
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(
        code.as_deref(),
        Some("create_outcome_unknown"),
        "{response}"
    );
    let rows = storage.load().unwrap();
    let row = rows.iter().find(|row| row.id == id).unwrap();
    assert_eq!(row.idempotency_key.as_deref(), Some("post-commit-failure"));
    assert_eq!(row.status, Status::Creating);
    assert!(row.lifecycle_reservation.is_some());
    let original_response = response;
    let (status, code, response) = post_create_raw(&state, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{response}");
    assert_eq!(
        code.as_deref(),
        Some("create_outcome_unknown"),
        "{response}"
    );
    assert_eq!(response, original_response);
    assert_eq!(response["stage"], "preparing");
    assert!(response["reference"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(
        storage
            .load()
            .unwrap()
            .iter()
            .filter(|row| row.id == id)
            .count(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn cli_shell_validation_preserves_owner_literals_and_remote_word_boundaries() {
    use crate::server::peer::ConnectionPeer;
    use crate::server::test_support as support;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tower::ServiceExt;
    let _home = crate::session::test_support::isolate_app_dir();
    let root = tempfile::tempdir().unwrap();
    let script = root.path().join("agent");
    let observed = root.path().join("arguments");
    let injected = root.path().join("must-not-run");
    let project = root.path().join("project;literal");
    std::fs::create_dir(&project).unwrap();
    let alias = root.path().join("safe-alias");
    symlink(&project, &alias).unwrap();
    let hook_effect = root.path().join("created");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
            shell_words::quote(observed.to_str().unwrap())
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::session::config::update_config(|config| {
        config.session.default_tool = Some("lenovo-claude".into());
        config.session.custom_agents.insert(
            "lenovo-claude".into(),
            script.to_string_lossy().into_owned(),
        );
        config.hooks.on_create = vec![format!(
            "printf x >> {}",
            shell_words::quote(hook_effect.to_str().unwrap())
        )];
    })
    .unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state_with_policy(
        Vec::new(),
        vec!["localhost".into()],
        Vec::new(),
        Some("shell-policy-token".into()),
    );
    support::refresh_canonical_metadata_for_test(&state).await;
    let app = support::build_router_for_test(state.clone());
    let request = |peer, body: serde_json::Value| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/sessions")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("authorization", "Bearer shell-policy-token")
            .extension(axum::extract::ConnectInfo(peer))
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    };
    let literal = format!("$(touch {})", injected.display());
    let args = format!(
        "--append-system-prompt \"hello world\" --model opus[1m] '{}'",
        literal
    );
    for peer in [
        ConnectionPeer::Tcp("127.0.0.1:4521".parse().unwrap()),
        ConnectionPeer::Tcp("192.0.2.1:4521".parse().unwrap()),
    ] {
        for (path, extra_args, scratch, field) in [
            (project.as_path(), "", false, "path"),
            (alias.as_path(), "", false, "path"),
            (root.path(), args.as_str(), false, "extra_args"),
            (
                std::path::Path::new(""),
                "'literal;value'",
                true,
                "extra_args",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(request(
                    peer,
                    serde_json::json!({
                        "path": path, "tool": "", "profile": "test",
                        "extra_args": extra_args, "scratch": scratch, "cli": {},
                    }),
                ))
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{peer:?}: {result}");
            assert_eq!(result["error"], "validation_failed");
            assert!(
                result["message"].as_str().unwrap().contains(field),
                "{result}"
            );
            assert!(Storage::open_unwatched("test")
                .unwrap()
                .load()
                .unwrap()
                .is_empty());
            assert!(state.instances.read().await.is_empty());
            assert!(!hook_effect.exists());
        }
    }
    let safe_args = "--append-system-prompt \"hello world\" ''";
    for (index, (peer, tool, extra_args, expected)) in [
        (
            ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
            "",
            args.as_str(),
            format!("--append-system-prompt\nhello world\n--model\nopus[1m]\n{literal}\n"),
        ),
        (
            ConnectionPeer::UnixOwner {
                uid: nix::unistd::geteuid().as_raw(),
            },
            " lenovo-claude ",
            args.as_str(),
            format!("--append-system-prompt\nhello world\n--model\nopus[1m]\n{literal}\n"),
        ),
        (
            ConnectionPeer::Tcp("127.0.0.1:4521".parse().unwrap()),
            "",
            safe_args,
            "--append-system-prompt\nhello world\n\n".to_owned(),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let owner = matches!(peer, ConnectionPeer::UnixOwner { .. });
        let response = app
            .clone()
            .oneshot(request(
                peer,
                serde_json::json!({
                    "path": if owner { project.as_path() } else { root.path() },
                    "tool": tool, "profile": "test",
                    "title": format!("literal arguments {index}"),
                    "extra_args": extra_args, "cli": {},
                }),
            ))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status, StatusCode::CREATED, "{result}");
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == result["id"].as_str().unwrap())
            .unwrap()
            .clone();
        assert_eq!(row.tool, "lenovo-claude");
        let launched = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("{} {}", row.command, row.extra_args)])
            .status()
            .unwrap();
        assert!(launched.success());
        assert_eq!(std::fs::read_to_string(&observed).unwrap(), expected);
        assert!(!injected.exists());
    }
    for cli in [serde_json::Value::Null, serde_json::json!({})] {
        let response = app
            .clone()
            .oneshot(request(
                ConnectionPeer::UnixOwner { uid: nix::unistd::geteuid().as_raw() },
                serde_json::json!({
                    "path": root.path(), "tool": "", "profile": "test", "extra_args": "'unterminated",
                    "cli": cli,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn cli_fork_inherits_a_custom_identity_instead_of_its_builtin_token() {
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    crate::session::config::update_config(|config| {
        config.session.default_tool = Some("claude".into());
        config
            .session
            .custom_agents
            .insert("claude-personal".into(), "claude".into());
    })
    .unwrap();
    let mut source = Instance::new("source", project.path().to_str().unwrap());
    source.source_profile = "test".into();
    source.tool = "claude-personal".into();
    let state = crate::server::test_support::build_test_app_state(vec![source.clone()]);
    let body = create_body_from_json(serde_json::json!({
        "path": project.path(), "tool": "", "profile": "test", "cli": {"fork_source": source.id},
    }));
    let (body, _) = super::cli_create::resolve_cli_creation(&state, body, "test")
        .await
        .unwrap();
    assert_eq!(body.tool, "claude-personal");
}

#[tokio::test]
#[serial_test::serial]
async fn cli_structured_hook_refusal_comes_before_create_hooks_and_replays() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    crate::session::purge_owners::initialize(&app).unwrap();
    crate::tmux::tool_retirement::initialize(&app).unwrap();
    let project = tempfile::tempdir().unwrap();
    let marker = project.path().join("create-count");
    crate::session::config::update_config(|config| {
        config.session.default_tool = Some("claude".into());
        config
            .session
            .agent_command_override
            .insert("claude".into(), "/bin/true".into());
        config
            .session
            .agent_acp_cmd
            .insert("fake".into(), "/bin/true".into());
        config.hooks.on_create = vec![format!(
            "printf 'x\\n' >> {}",
            shell_words::quote(marker.to_str().unwrap())
        )];
    })
    .unwrap();
    crate::session::config::update_app_state(|app| {
        app.has_acknowledged_agent_hooks = false;
    })
    .unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    state.acp_supervisor.test_insert_worker("occupant").await;
    support::refresh_canonical_metadata_for_test(&state).await;
    let mut body = serde_json::json!({
        "path": project.path(), "tool": "", "profile": "test",
        "title": "consent", "view": "structured", "agent_name": "fake",
        "idempotency_key": "consent-refusal", "cli": {},
    });
    let (status, code, failure) = post_create_raw(&state, body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code.as_deref(), Some("agent_hooks_not_approved"));
    assert!(failure["message"]
        .as_str()
        .unwrap()
        .contains("aoe hooks approve"));
    assert!(!marker.exists(), "setup ran before the refusal");
    assert!(state.instances.read().await.is_empty());

    crate::session::config::update_app_state(|app| {
        app.has_acknowledged_agent_hooks = true;
    })
    .unwrap();
    let (status, code, _) = post_create_raw(&state, body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code.as_deref(), Some("agent_hooks_not_approved"));
    assert!(!marker.exists());
    assert!(state.instances.read().await.is_empty());

    body["idempotency_key"] = serde_json::json!("consent-new-intention");
    let (status, created) = post_create(&state, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "x\n");
}

#[tokio::test]
#[serial_test::serial]
async fn cli_relative_adapter_uses_the_provisioned_directory_and_effective_hooks() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let app = crate::session::get_app_dir().unwrap();
    crate::session::purge_owners::initialize(&app).unwrap();
    crate::tmux::tool_retirement::initialize(&app).unwrap();
    crate::session::config::update_config(|config| {
        config.session.default_tool = Some("fake".into());
        config
            .session
            .custom_agents
            .insert("fake".into(), "/bin/true".into());
        config
            .session
            .agent_acp_cmd
            .insert("fake".into(), "./adapter".into());
        config.acp.acp_defaults.insert(
            "fake".into(),
            crate::session::config::AcpAgentDefaults {
                model: Some("derived-model".into()),
                ..Default::default()
            },
        );
    })
    .unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    state.acp_supervisor.test_insert_worker("occupant").await;
    support::refresh_canonical_metadata_for_test(&state).await;
    let base = serde_json::json!({
        "path": "", "scratch": true, "tool": "", "profile": "test",
        "view": "structured", "cli": {},
    });
    let mut explicit = base.clone();
    explicit["agent_name"] = serde_json::json!("fake");
    let (status, failure) = post_create(&state, explicit).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{failure}");
    assert_eq!(failure["error"], "acp_adapter_missing");
    assert!(state.instances.read().await.is_empty());
    assert!(support::load_instances_from_disk_for_test("test").is_empty());
    assert_eq!(std::fs::read_dir(app.join("scratch")).unwrap().count(), 0);

    for model in [None, Some("explicit-model")] {
        let mut implicit = base.clone();
        implicit["title"] = serde_json::json!(format!("terminal fallback {model:?}"));
        implicit["agent_model"] = serde_json::json!(model);
        let (status, created) = post_create(&state, implicit).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let fallback = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == created["id"].as_str().unwrap())
            .unwrap()
            .clone();
        assert_eq!(fallback.view, crate::session::View::Terminal);
        assert_eq!(fallback.status, crate::session::Status::Stopped);
        assert_eq!(fallback.agent_model.as_deref(), model);
        assert!(fallback.acp_effort.is_none());
    }

    crate::session::config::update_config(|config| {
        config.hooks.on_create =
            vec!["printf '%s\\n' '#!/bin/sh' 'exit 0' > ./adapter && chmod +x ./adapter".into()];
    })
    .unwrap();
    support::refresh_canonical_metadata_for_test(&state).await;
    let mut installed = base;
    installed["title"] = serde_json::json!("installed adapter");
    installed["agent_name"] = serde_json::json!("fake");
    let (status, created) = post_create(&state, installed).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == created["id"].as_str().unwrap())
        .unwrap()
        .clone();
    assert_eq!(row.view, crate::session::View::Structured);
    use std::os::unix::fs::PermissionsExt;
    assert_ne!(
        std::fs::metadata(std::path::Path::new(&row.project_path).join("adapter"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
}

/// A sub-session defaults to its parent's group, an explicit group wins, and any live session
/// in the profile can be a parent, at any depth.
#[tokio::test]
async fn create_with_a_parent_defaults_to_its_group_at_any_depth() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::Storage::new_unwatched("test").unwrap();
    let mut parent = Instance::new("parent", "/tmp/aoe-parent");
    parent.id = "parent".into();
    parent.source_profile = "test".into();
    parent.group_path = "team".into();
    let mut child = Instance::new("child", "/tmp/aoe-child");
    child.id = "child".into();
    child.source_profile = "test".into();
    child.parent_session_id = Some("parent".into());
    child.group_path = "team".into();
    let mut trashed = Instance::new("trashed", "/tmp/aoe-trashed");
    trashed.id = "trashed".into();
    trashed.source_profile = "test".into();
    trashed.trashed_at = Some(crate::time::Timestamp::now());
    crate::session::Storage::new_unwatched("other").unwrap();
    let mut elsewhere = Instance::new("elsewhere", "/tmp/aoe-elsewhere");
    elsewhere.id = "other-parent".into();
    elsewhere.source_profile = "other".into();
    crate::server::test_support::seed_instances_on_disk_for_test(
        "test",
        vec![parent.clone(), child.clone(), trashed.clone()],
    );
    crate::server::test_support::seed_instances_on_disk_for_test("other", vec![elsewhere.clone()]);
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let state = crate::server::test_support::build_test_app_state_impl(
        vec![parent, child, trashed, elsewhere],
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    // (parent, group sent, refusal code or the group the created session lands in)
    let cases = [
        ("missing", "elsewhere", Err("parent_not_found")),
        // Another profile's session can't parent one created in this profile.
        ("other-parent", "elsewhere", Err("parent_not_found")),
        ("trashed", "elsewhere", Err("parent_not_found")),
        ("parent", "elsewhere", Ok("elsewhere")),
        ("parent", "", Ok("team")),
        ("child", "", Ok("team")),
    ];
    for (parent_id, group, outcome) in cases {
        let (status, session) = post_create(
            &state,
            serde_json::json!({
                "title": "sub", "path": "", "tool": "claude", "scratch": true,
                "view": "structured", "group": group, "parent_session_id": parent_id,
            }),
        )
        .await;
        let refusal = outcome.err();
        let expected_group = outcome.unwrap_or_default();
        if let Some(code) = refusal {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{parent_id}: {session}");
            assert_eq!(session["error"], code, "{parent_id}");
            assert_eq!(state.instances.read().await.len(), 4, "{parent_id}");
            continue;
        }
        assert_eq!(status, StatusCode::CREATED, "{parent_id}: {session}");
        let id = session["id"].as_str().unwrap();
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .cloned()
            .unwrap();
        assert_eq!(row.parent_session_id.as_deref(), Some(parent_id));
        assert_eq!(row.group_path, expected_group);
        wait_for("launcher-rejected startup", || {
            state
                .acp_event_store
                .replay_from(id, 0)
                .iter()
                .any(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
        })
        .await;
    }
}

/// A structured spawn starts on the default its Session route reports, so a detect-as Session
/// starts on its base's default and never on an entry saved under its own name.
#[tokio::test]
#[serial_test::serial]
async fn a_structured_spawn_starts_on_the_default_its_session_route_reports() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::config::update_config(|config| {
        config
            .session
            .custom_agents
            .insert("corp-claude".into(), "claude".into());
        config
            .session
            .agent_detect_as
            .insert("corp-claude".into(), "claude".into());
        config.acp.acp_defaults = serde_json::from_value(serde_json::json!({
            "claude": {"model": "base"},
            "corp-claude": {"model": "never-read"},
        }))
        .unwrap();
    })
    .unwrap();
    crate::session::Storage::new_unwatched("test").unwrap();
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let state = crate::server::test_support::build_test_app_state_impl(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        false,
        |_| {},
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    for tool in ["claude", "corp-claude"] {
        let (status, session) = post_create(
            &state,
            serde_json::json!({
                "title": tool, "path": "", "tool": tool, "scratch": true,
                "view": "structured", "profile": "test",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{tool}: {session}");
        let id = session["id"].as_str().unwrap().to_string();
        let row = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .cloned()
            .unwrap();
        assert_eq!(row.view, crate::session::View::Structured, "{tool}");
        let resp = crate::server::api::get_session_agent_default_model(
            axum::extract::State(state.clone()),
            axum::extract::Path(id.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK, "{tool}");
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["agent_key"], "claude", "{tool}");
        assert_eq!(body["model"], "base", "{tool}");
        assert_eq!(row.agent_model.as_deref(), Some("base"), "{tool}");
        wait_for("launcher-rejected startup", || {
            state
                .acp_event_store
                .replay_from(&id, 0)
                .iter()
                .any(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
        })
        .await;
    }
}

/// CityHall answers a Terminal view parent like a missing one, so the mode doesn't reveal which
/// ids exist, and neither refusal writes a child; a Structured view parent still works.
#[tokio::test]
async fn cityhall_create_hides_terminal_parents_like_missing_ones() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .expect("acknowledge the agent hook paths");
    crate::session::Storage::new_unwatched("test").unwrap();
    // CityHall creates only in a configured project.
    let project = tempfile::tempdir().unwrap();
    crate::session::projects::add(
        "test",
        crate::session::ProjectScope::Global,
        crate::session::Project::new(
            "cityhall",
            project.path().to_string_lossy(),
            crate::session::ProjectScope::Global,
        ),
        false,
    )
    .expect("register project");
    let mut structured = Instance::new("structured-parent", "/tmp/aoe-structured-parent");
    structured.id = "structured-parent".into();
    structured.source_profile = "test".into();
    structured.view = crate::session::View::Structured;
    structured.group_path = "team".into();
    let mut terminal = Instance::new("terminal-parent", "/tmp/aoe-terminal-parent");
    terminal.id = "terminal-parent".into();
    terminal.source_profile = "test".into();
    crate::server::test_support::seed_instances_on_disk_for_test(
        "test",
        vec![structured.clone(), terminal.clone()],
    );
    let (launcher, _launches) = crate::server::test_support::counting_failing_launcher();
    let state = crate::server::test_support::build_test_app_state_impl(
        vec![structured, terminal],
        Vec::new(),
        Vec::new(),
        None,
        true,
        |_| {},
        |supervisor| supervisor.with_launcher(launcher),
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    for parent_id in ["terminal-parent", "missing"] {
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "sub", "path": "", "tool": "claude", "parent_session_id": parent_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{parent_id}: {body}");
        assert_eq!(body["error"], "parent_not_found", "{parent_id}");
        assert_eq!(state.instances.read().await.len(), 2, "{parent_id}");
    }

    let (status, session) = post_create(
        &state,
        serde_json::json!({
            "title": "sub", "path": "", "tool": "claude", "parent_session_id": "structured-parent",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let id = session["id"].as_str().unwrap();
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .unwrap();
    assert_eq!(row.parent_session_id.as_deref(), Some("structured-parent"));
    assert_eq!(row.group_path, "team");
    assert!(row.is_structured());
    wait_for("launcher-rejected startup", || {
        state
            .acp_event_store
            .replay_from(id, 0)
            .iter()
            .any(|(_, event)| matches!(event, crate::acp::Event::AgentStartupError { .. }))
    })
    .await;
}

/// `aoe add --parent` refuses a trashed parent as HTTP's create does, with
/// `parent_not_found`, and says why.
#[tokio::test]
#[serial_test::serial]
async fn cli_create_refuses_a_trashed_parent() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let mut trashed = Instance::new("old", project.path().to_str().unwrap());
    trashed.id = "trashed-id".into();
    trashed.source_profile = "test".into();
    trashed.trashed_at = Some(crate::time::Timestamp::now());
    support::seed_instances_on_disk_for_test("test", vec![trashed.clone()]);
    let state = support::build_test_app_state(vec![trashed]);
    support::refresh_canonical_metadata_for_test(&state).await;
    let (status, refused) = post_create(
        &state,
        serde_json::json!({
            "title": "child", "path": project.path(), "tool": "", "profile": "test",
            "cli": {"parent": "trashed-id"},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"], "parent_not_found", "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("in the trash"),
        "{refused}"
    );
    assert_eq!(state.instances.read().await.len(), 1);
}

/// A fresh create that sets a level asks its caller's check once it holds the key lock, and is
/// refused with `out_of_scope` when the caller no longer covers that level.
#[tokio::test]
#[serial_test::serial]
async fn a_fresh_create_is_refused_when_the_callers_level_check_fails() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let body: crate::daemon::CreateSessionBody = serde_json::from_value(serde_json::json!({
        "title": "child", "path": project.path(), "tool": "claude", "profile": "test",
        "mcp_access": "full", "idempotency_key": "level-check-key",
    }))
    .unwrap();
    let check: create::LevelCheck =
        Box::new(|level, _| Box::pin(async move { level != aoe_daemon_client::McpAccess::Full }));
    let response = create::create_session_with(
        state.clone(),
        false,
        "test",
        false,
        body,
        create::CreateOrigin {
            level_check: Some(check),
            ..create::CreateOrigin::wizard(crate::daemon::PromptOrigin::Unknown)
        },
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let refused: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refused["error"], "out_of_scope", "{refused}");
    assert!(state.instances.read().await.is_empty());
}

/// `aoe add --parent` under a sandboxed parent without `--sandbox` is refused as HTTP's create
/// refuses it, so a host session never lands in a sandboxed session's tree.
#[tokio::test]
#[serial_test::serial]
async fn cli_create_refuses_a_host_child_under_a_sandboxed_parent() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let mut boxed = Instance::new("boxed", project.path().to_str().unwrap());
    boxed.id = "boxed-id".into();
    boxed.source_profile = "test".into();
    boxed.sandbox_info = Some(
        serde_json::from_value(
            serde_json::json!({"enabled": true, "image": "img", "container_name": "boxed"}),
        )
        .unwrap(),
    );
    support::seed_instances_on_disk_for_test("test", vec![boxed.clone()]);
    let state = support::build_test_app_state(vec![boxed]);
    support::refresh_canonical_metadata_for_test(&state).await;
    let (status, refused) = post_create(
        &state,
        serde_json::json!({
            "title": "child", "path": project.path(), "tool": "", "profile": "test",
            "cli": {"parent": "boxed-id"},
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"], "parent_sandboxed", "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("--sandbox"),
        "{refused}"
    );
    assert_eq!(state.instances.read().await.len(), 1);
}

/// A refused `--parent` is decided before anything is provisioned, so `-b` with a fresh
/// worktree leaves no worktree, branch or session behind.
#[tokio::test]
#[serial_test::serial]
async fn cli_refused_parent_leaves_no_worktree_branch_or_session() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let (project, repo) = crate::git::test_support::init_repo();
    let root = tempfile::tempdir().unwrap();
    crate::session::config::update_config(|config| {
        config.worktree.path_template = root.path().join("{branch}").to_string_lossy().into_owned();
    })
    .unwrap();
    let seeded = |id: &str| {
        let mut row = Instance::new(id, project.path().to_str().unwrap());
        row.id = id.into();
        row.source_profile = "test".into();
        row
    };
    let mut trashed = seeded("trashed-id");
    trashed.trashed_at = Some(crate::time::Timestamp::now());
    let mut boxed = seeded("boxed-id");
    boxed.sandbox_info = Some(
        serde_json::from_value(
            serde_json::json!({"enabled": true, "image": "img", "container_name": "boxed"}),
        )
        .unwrap(),
    );

    support::seed_instances_on_disk_for_test("test", vec![trashed.clone(), boxed.clone()]);
    let state = support::build_test_app_state(vec![trashed, boxed]);
    support::refresh_canonical_metadata_for_test(&state).await;
    let base = repo.head().unwrap().shorthand().unwrap().to_string();

    // (parent, branch the create would have made, HTTP's code, message contains)
    let cases = [
        (
            "trashed-id",
            "feat/under-trashed",
            "parent_not_found",
            "in the trash",
        ),
        (
            "missing-id",
            "feat/under-missing",
            "parent_not_found",
            "missing-id",
        ),
        (
            "boxed-id",
            "feat/under-boxed",
            "parent_sandboxed",
            "--sandbox",
        ),
    ];
    for (parent, branch, code, message) in cases {
        let (status, refused) = post_create(
            &state,
            serde_json::json!({
                "title": "child", "path": project.path(), "tool": "", "profile": "test",
                "worktree_branch": branch, "create_new_branch": true, "base_branch": base,
                "cli": {"parent": parent, "no_submodules": true},
            }),
        )
        .await;
        // What was provisioned is checked first, so a late refusal fails on what it left behind.
        assert!(
            repo.find_branch(branch, git2::BranchType::Local).is_err(),
            "{parent}: branch {branch} was created"
        );
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "{parent}: a worktree was created"
        );
        assert_eq!(
            state.instances.read().await.len(),
            2,
            "{parent}: a session was written"
        );
        assert_eq!(status, StatusCode::BAD_REQUEST, "{parent}: {refused}");
        assert_eq!(refused["error"], code, "{parent}");
        assert!(
            refused["message"].as_str().unwrap().contains(message),
            "{parent}: {refused}"
        );
    }
}

/// The sandbox login admission of a recreate (and of any restart) runs before the old agent is
/// stopped and before its container is discarded, hook resolution included: a session that
/// needs a login is refused with 409, a failing `before_start` hook with 502, and the runtime
/// is never asked to remove anything; a hook or key that supplies the login lets it through.
#[tokio::test]
#[serial_test::serial]
async fn recreate_container_checks_the_sandbox_login_before_discarding_anything(
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let _unset = crate::session::test_support::EnvGuard::unset(&[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ]);
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })?;
    let root = home.path().join(".claude").join("sandbox-v2");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join(".credentials.json"), "{}")?;
    let bin = tempfile::tempdir()?;
    let calls = bin.path().join("runtime-calls");
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = rm ]; then exit 0; fi\n\
                 case \"$*\" in \"image inspect\"*) exit 0;; *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;; esac\n\
                 echo 'permission denied' >&2\nexit 1\n",
                calls.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let project = tempfile::tempdir()?;
    let message = crate::session::test_support::login_required("claude").to_string();

    // (hook, expected status, expected error code); no code means admitted.
    let hooks: [(Option<&str>, StatusCode, Option<&str>); 4] = [
        (None, StatusCode::CONFLICT, Some("sandbox_login_required")),
        (
            Some("echo FOO=bar"),
            StatusCode::CONFLICT,
            Some("sandbox_login_required"),
        ),
        (
            Some("echo token=sekret >&2; exit 3"),
            StatusCode::BAD_GATEWAY,
            Some("before_start_hook_failed"),
        ),
        (Some("echo ANTHROPIC_API_KEY=sk-hook"), StatusCode::OK, None),
    ];
    for structured in [false, true] {
        for (hook, expected, code) in hooks {
            let case = format!("structured={structured} hook={hook:?}");
            let _ = std::fs::remove_file(&calls);
            crate::session::config::update_config(|c| {
                c.host_hooks.before_start = hook.map(str::to_string).into_iter().collect();
            })?;
            let mut row = Instance::new("recreate-login", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.status = Status::Stopped;
            if structured {
                row.view = crate::session::View::Structured;
                row.agent_name = Some("claude".into());
                row.mark_idle_dormant();
            }
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: "recreate-login-test".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let response = recreate_container(State(state.clone()), Path(row.id.clone())).await;
            let status = response.status();
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8192).await?)
                    .unwrap_or_default();
            let log = std::fs::read_to_string(&calls).unwrap_or_default();
            let removed = log.lines().any(|line| line.starts_with("rm "));
            match code {
                Some(code) => {
                    assert_eq!(status, expected, "{case}: {body}");
                    assert_eq!(body["error"], code, "{case}");
                    if code == "sandbox_login_required" {
                        assert_eq!(body["message"], message, "{case}");
                    } else {
                        assert_eq!(body["message"], "the before_start hook failed", "{case}");
                    }
                    assert!(!removed, "{case}: the container was discarded:\n{log}");
                    let stored = crate::session::Storage::open_unwatched("default")?.load()?;
                    assert_eq!(stored[0].status, Status::Stopped, "{case}");
                    assert!(
                        !stored[0].has_fresh_lifecycle_reservation(crate::time::Timestamp::now()),
                        "{case}: nothing was reserved"
                    );
                }
                None => {
                    // The fake runtime fails the create, so the relaunch itself fails, but
                    // only after the old container was removed.
                    assert!(!status.is_success(), "{case}: {status} {body}");
                    assert_ne!(body["error"], "sandbox_login_required", "{case}");
                    assert!(removed, "{case}: no removal:\n{log}");
                }
            }
        }
    }
    Ok(())
}

/// The cheaper refusals of a restart answer first: an archived session gets its own code and
/// the `before_start` hook is never run for it.
#[tokio::test]
#[serial_test::serial]
async fn restart_of_a_shelved_sandbox_session_runs_no_before_start_hook() -> anyhow::Result<()> {
    let home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })?;
    let root = home.path().join(".claude").join("sandbox-v2");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join(".credentials.json"), "{}")?;
    let counter = home.path().join("hook-runs");
    let hook = format!(
        "echo run >> {}",
        crate::session::environment::shell_escape(&counter.to_string_lossy())
    );
    crate::session::config::update_config(|c| c.host_hooks.before_start = vec![hook])?;
    let project = tempfile::tempdir()?;
    let mut row = Instance::new("shelved", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.status = Status::Stopped;
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "ubuntu:latest".to_string(),
        container_name: "shelved-test".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    row.archive();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let response = recreate_container(State(state.clone()), Path(row.id.clone())).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8192).await?)?;
    assert_eq!(body["error"], "session_archived");
    assert!(!counter.exists(), "the hook ran for a shelved session");
    Ok(())
}

/// A restart that changes the tool is admitted on the launch it makes, not on the row it
/// leaves: the hook runs for the incoming tool, and a restart into a tool without a sandbox
/// login is not held by the outgoing tool's login.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn restart_admission_decides_on_the_incoming_tool() -> anyhow::Result<()> {
    let home = crate::session::test_support::isolate_app_dir();
    let (_runtime, _calls) = crate::session::test_support::probing_container_runtime(home.path());
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let _unset = crate::session::test_support::EnvGuard::unset(&[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ]);
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })?;
    let root = home.path().join(".claude").join("sandbox-v2");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join(".credentials.json"), "{}")?;
    let project = tempfile::tempdir()?;

    // (outgoing tool, incoming tool, hook, refused)
    let cases = [
        ("codex", "claude", "echo ANTHROPIC_API_KEY=sk-hook", false),
        ("codex", "claude", "echo FOO=bar", true),
        ("claude", "codex", "echo FOO=bar", false),
    ];
    for structured in [false, true] {
        for (outgoing, incoming, hook, refused) in cases {
            let case = format!("structured={structured} {outgoing}->{incoming} {hook}");
            crate::session::config::update_config(|c| {
                c.host_hooks.before_start = vec![hook.to_string()];
            })?;
            let mut row = Instance::new("restart-tool", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = outgoing.into();
            row.status = Status::Stopped;
            if structured {
                row.view = crate::session::View::Structured;
                row.agent_name = Some(outgoing.into());
                row.mark_idle_dormant();
            }
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: "restart-tool-test".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let response = restart_session(
                State(state.clone()),
                Path(row.id.clone()),
                Ok(Some(Json(crate::daemon::RestartSessionBody {
                    tool: Some(incoming.into()),
                    command_override: Some(incoming.into()),
                    ..Default::default()
                }))),
            )
            .await;
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8192).await?)
                    .unwrap_or_default();
            assert_eq!(
                body["error"] == "sandbox_login_required",
                refused,
                "{case}: {body}"
            );
            assert_ne!(body["error"], "before_start_hook_failed", "{case}: {body}");
            crate::session::forget_before_start_resolution(&row.id);
        }
    }
    Ok(())
}

/// The pre-lock admission of a restart applies the tool the way the restart does. Another
/// account of the same agent keeps the conversation (`swap_account`); any other tool parks it
/// (`swap_tool`). A regression that always parked would drop the carried session id before the
/// login admission. The admitted or refused outcome is the same on both branches, so this
/// asserts the branch taken, on a host row: the branch is `classify`'s, not the sandbox's.
#[test]
#[serial_test::serial]
fn restart_admission_keeps_the_conversation_of_an_account_swap() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _registry =
        crate::session::install_aliases("default", &[("claude-2", "claude"), ("codex-2", "codex")]);
    let project = tempfile::tempdir().unwrap();
    let row = || {
        let mut row = Instance::new("account-swap", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.agent_session_id = Some("session-1".into());
        row
    };

    // Another account of the same agent: the session id stays, nothing is parked.
    let mut account = row();
    lifecycle::apply_restart_settings(&mut account, None, Some("claude-2"), None);
    assert_eq!(account.tool, "claude-2");
    assert_eq!(account.agent_session_id.as_deref(), Some("session-1"));
    assert!(account.prior_tool_session_ids.is_empty());

    // Another agent: the session id is parked under the outgoing tool.
    let mut other = row();
    lifecycle::apply_restart_settings(&mut other, None, Some("codex-2"), None);
    assert_eq!(other.tool, "codex-2");
    assert_eq!(other.agent_session_id, None);
    assert!(other.prior_tool_session_ids.contains_key("claude"));
}

/// The restart into another account of the same agent is admitted on that launch: hook-only
/// authentication admits it, a hook without any refuses it, as the restart itself decides.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn restart_admission_decides_an_account_swap_on_the_incoming_account() -> anyhow::Result<()> {
    let home = crate::session::test_support::isolate_app_dir();
    let (_runtime, _calls) = crate::session::test_support::probing_container_runtime(home.path());
    let _registry = crate::session::install_aliases("default", &[("claude-2", "claude")]);
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let _unset = crate::session::test_support::EnvGuard::unset(&[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ]);
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })?;
    let root = home.path().join(".claude").join("sandbox-v2");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join(".credentials.json"), "{}")?;
    let project = tempfile::tempdir()?;

    // (hook, refused)
    let cases = [
        ("echo ANTHROPIC_API_KEY=sk-hook", false),
        ("echo FOO=bar", true),
    ];
    for structured in [false, true] {
        for (hook, refused) in cases {
            let case = format!("structured={structured} claude->claude-2 {hook}");
            crate::session::config::update_config(|c| {
                c.host_hooks.before_start = vec![hook.to_string()];
            })?;
            let mut row = Instance::new("restart-account", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.status = Status::Stopped;
            if structured {
                row.view = crate::session::View::Structured;
                row.agent_name = Some("claude".into());
                row.mark_idle_dormant();
            }
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: "restart-account-test".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            let response = restart_session(
                State(state.clone()),
                Path(row.id.clone()),
                Ok(Some(Json(crate::daemon::RestartSessionBody {
                    tool: Some("claude-2".into()),
                    command_override: Some("claude".into()),
                    ..Default::default()
                }))),
            )
            .await;
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 8192).await?)
                    .unwrap_or_default();
            assert_eq!(
                body["error"] == "sandbox_login_required",
                refused,
                "{case}: {body}"
            );
            assert_ne!(body["error"], "before_start_hook_failed", "{case}: {body}");
            crate::session::forget_before_start_resolution(&row.id);
        }
    }
    Ok(())
}

fn account_swap_body(tool: Option<&str>) -> crate::daemon::RestartSessionBody {
    crate::daemon::RestartSessionBody {
        tool: tool.map(str::to_owned),
        require_account_carry: true,
        ..Default::default()
    }
}

#[test]
fn a_required_account_swap_refuses_what_would_start_a_fresh_conversation() {
    let mut row = Instance::new("claude-row", "/tmp/claude-row");
    row.tool = "claude".into();
    let refusal = |row: &Instance, body: &crate::daemon::RestartSessionBody| {
        lifecycle::account_swap_refusal(row, body)
    };

    let mut plain = account_swap_body(Some("claude-b"));
    plain.require_account_carry = false;
    assert_eq!(
        refusal(&row, &plain),
        None,
        "a plain restart keeps park semantics"
    );

    assert!(refusal(&row, &account_swap_body(None))
        .unwrap()
        .contains("needs the tool"));
    assert!(refusal(&row, &account_swap_body(Some("claude")))
        .unwrap()
        .contains("already runs as 'claude'"));
    // No recorded conversation: the swap would park and start fresh.
    assert!(refusal(&row, &account_swap_body(Some("claude-b")))
        .unwrap()
        .contains("without losing the conversation"));

    let mut command = account_swap_body(Some("claude-b"));
    command.command_override = Some("codex".into());
    assert!(refusal(&row, &command).unwrap().contains("launch command"));
    assert!(
        !serde_json::to_string(&crate::daemon::RestartSessionBody::default())
            .unwrap()
            .contains("require_account_carry"),
        "an older daemon rejects the field, so a plain restart must not send it"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_start_refused_for_unapproved_hooks_names_the_command_not_the_create_button() {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|app| app.has_acknowledged_agent_hooks = false)
        .unwrap();
    let mut inst = Instance::new("hooks-start", "/tmp/hooks-start");
    inst.id = "hooks-start".to_string();
    inst.source_profile = "default".into();
    inst.tool = "claude".into();
    inst.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let response = lifecycle::prepare_agent_session(
        state,
        "hooks-start".to_string(),
        Ok(None),
        lifecycle::AgentPreparation::Start,
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "agent_hooks_not_approved");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("aoe hooks approve"), "{message}");
    assert!(!message.contains("Allow and launch"), "{message}");
}

#[tokio::test]
#[serial_test::serial]
async fn a_refused_account_swap_leaves_every_kind_of_session_untouched() {
    for (label, status, dormant) in [
        ("idle", Status::Idle, false),
        ("stopped", Status::Stopped, false),
        ("dormant", Status::Idle, true),
    ] {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("swap-refused", "/tmp/swap-refused");
        inst.id = "swap-refused".to_string();
        inst.source_profile = "default".into();
        inst.tool = "claude".into();
        inst.view = crate::session::View::Structured;
        inst.status = status;
        inst.idle_dormant_since = dormant.then(crate::time::Timestamp::now);
        let before = inst.clone();
        let intent_before = crate::process::worker_registry::stop_intent(&inst.id)
            .unwrap()
            .map(|intent| serde_json::to_value(intent).unwrap());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let response = lifecycle::prepare_agent_session(
            state.clone(),
            "swap-refused".to_string(),
            Ok(None),
            lifecycle::AgentPreparation::Restart,
            Some(Arc::new(account_swap_body(Some("claude-b")))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{label}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "account_swap_unavailable", "{label}");
        let stored = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let live = state.instances.read().await[0].clone();
        for row in [&stored, &live] {
            assert_eq!(row.status, before.status, "{label}");
            assert_eq!(row.tool, "claude", "{label}");
            assert_eq!(
                row.lifecycle_generation, before.lifecycle_generation,
                "{label}"
            );
            assert_eq!(
                row.idle_dormant_since.is_some(),
                dormant,
                "{label}: dormancy"
            );
        }
        let intent_after = crate::process::worker_registry::stop_intent("swap-refused")
            .unwrap()
            .map(|intent| serde_json::to_value(intent).unwrap());
        assert_eq!(intent_after, intent_before, "{label}: stop intent");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn an_account_swap_out_of_a_rate_limit_park_continues_the_interrupted_prompt() {
    use crate::acp::Event;

    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let mut rows = Vec::new();
    for id in [
        "parked",
        "superseded",
        "nothing-to-replay",
        "pending-only",
        "unparked",
    ] {
        let mut row = Instance::new(id, project.path().to_str().unwrap());
        row.id = id.into();
        row.source_profile = "default".into();
        row.view = crate::session::View::Structured;
        row.tool = "claude".into();
        row.agent_name = Some("claude".into());
        rows.push(row);
    }
    crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
    let state = crate::server::test_support::build_test_app_state(rows);
    let resets_at = crate::time::Timestamp::now() + crate::time::Duration::hours(1);
    let prompt = || Event::UserPromptSent {
        text: "finish the migration".into(),
        attachments: Vec::new(),
        merged_prompt_ids: Vec::new(),
        prompt_id: None,
        synthesized: false,
        origin_plugin: None,
        origin_session: None,
        origin: crate::daemon::PromptOrigin::Unknown,
    };
    let limit = || Event::RateLimit {
        info: crate::acp::state::RateLimitInfo {
            status: "limited".into(),
            resets_at: Some(resets_at),
            kind: "usage".into(),
        },
    };
    let stopped = || Event::Stopped {
        reason: "rate_limited".into(),
        initiator: None,
    };
    for id in ["parked", "superseded"] {
        for (seq, event) in [prompt(), limit(), stopped()].iter().enumerate() {
            state
                .acp_event_store
                .record(id, u64::try_from(seq).unwrap() + 1, event)
                .unwrap();
        }
    }
    for id in ["nothing-to-replay", "pending-only"] {
        for (seq, event) in [limit(), stopped()].iter().enumerate() {
            state
                .acp_event_store
                .record(id, u64::try_from(seq).unwrap() + 1, event)
                .unwrap();
        }
    }
    state
        .session_service
        .set_pending_initial_turn(
            "pending-only",
            "earlier continuation".into(),
            Vec::new(),
            crate::daemon::PromptOrigin::Unknown,
        )
        .await;
    state.acp_supervisor.hydrate_seqs(
        ["parked", "superseded", "nothing-to-replay", "pending-only"]
            .map(|id| (id.to_string(), state.acp_event_store.highest_seq(id))),
    );

    let probe = |id: &'static str| {
        let state = state.clone();
        async move { crate::server::api::acp::rate_limit_resume_probe(&state, id).await }
    };
    assert!(probe("parked").await.is_some());
    assert_eq!(
        probe("unparked").await,
        None,
        "not parked: nothing to continue"
    );

    let generations: std::collections::HashMap<String, u64> = state
        .instances
        .read()
        .await
        .iter()
        .map(|row| (row.id.clone(), row.lifecycle_generation))
        .collect();
    let generation = |id: &str| generations[id];
    let pending = |id: &str| {
        crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
            .pending_initial_turn
            .map(|turn| turn.text)
    };
    let breadcrumbs = |id: &str| {
        state
            .acp_event_store
            .replay_from(id, 1)
            .into_iter()
            .filter(|(_, event)| matches!(event, Event::RateLimitAutoResumed { manual: true, .. }))
            .count()
    };

    let g = generation("parked");
    lifecycle::continue_interrupted_prompt(&state, "parked", g, resets_at).await;
    assert_eq!(pending("parked").as_deref(), Some("finish the migration"));
    assert_eq!(breadcrumbs("parked"), 1);

    let g = generation("superseded") + 1;
    lifecycle::continue_interrupted_prompt(&state, "superseded", g, resets_at).await;
    assert_eq!(
        pending("superseded"),
        None,
        "a superseded restart installs nothing"
    );
    assert_eq!(breadcrumbs("superseded"), 0);

    let g = generation("nothing-to-replay");
    lifecycle::continue_interrupted_prompt(&state, "nothing-to-replay", g, resets_at).await;
    assert_eq!(pending("nothing-to-replay"), None);
    assert_eq!(breadcrumbs("nothing-to-replay"), 1);

    let g = generation("pending-only");
    lifecycle::continue_interrupted_prompt(&state, "pending-only", g, resets_at).await;
    assert_eq!(
        pending("pending-only").as_deref(),
        Some("earlier continuation")
    );
}

/// A Claude row on account `a` with a recorded conversation, swappable to account `b`. `b` has
/// its own config root unless `shared_root`; `bound` records the conversation's execution, which
/// a legacy row lacks. Returns the guards that keep the isolated home (which holds the stub
/// `claude` and its login profile) and the registry alive.
fn carry_ready_row(
    command: &str,
    view: crate::session::View,
    shared_root: bool,
    bound: bool,
) -> (Instance, impl Sized, impl Sized, tempfile::TempDir) {
    let app = crate::session::test_support::isolate_app_dir();
    // The login shell that prepares the launch PATH reads `$HOME/.profile`, so the stub lives in
    // the isolated home; a host `claude` must not be what makes this pass.
    let home = dirs::home_dir().unwrap();
    let claude = crate::session::test_support::install_login_shell_path_command(
        &home,
        "claude",
        "#!/bin/sh\nexit 1\n",
    );
    let app_dir = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        app_dir.join("config.toml"),
        format!(
            "[session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\n\
             [session.agent_config_dir]\na = \"~/a\"\nb = \"~/{}\"\n",
            if shared_root { "a" } else { "b" }
        ),
    )
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);
    let project = tempfile::tempdir().unwrap();
    let sid = "11111111-2222-3333-4444-555555555555";
    let mut row = Instance::new("carry-ready", project.path().to_str().unwrap());
    row.id = "carry-ready".into();
    row.source_profile = profile;
    row.tool = "a".into();
    row.command = command.into();
    row.detect_as = "claude".into();
    row.view = view;
    row.status = Status::Idle;
    row.agent_session_id = Some(sid.into());
    row.agent_session_binding = bound.then(|| crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![home.join("a")],
            configuration: vec![],
            cwd: project.path().to_path_buf(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
    });
    (row, (app, claude), registry, project)
}

#[test]
#[serial_test::serial]
fn a_required_carry_is_refused_where_the_launch_cannot_attest_it() {
    let body = account_swap_body(Some("b"));
    let mut with_args = account_swap_body(Some("b"));
    with_args.extra_args = Some("--resume abc".into());
    // Another config root (a carry is planned) and the same root with a legacy, unbound row.
    for (shared_root, bound) in [(false, true), (true, false)] {
        let label = format!("shared_root={shared_root} bound={bound}");
        let (row, _a, _b, _c) = carry_ready_row(
            "claude",
            crate::session::View::Structured,
            shared_root,
            bound,
        );
        assert_eq!(
            lifecycle::account_swap_refusal(&row, &body),
            None,
            "{label}"
        );
        assert!(
            lifecycle::account_swap_refusal(&row, &with_args)
                .expect("requested arguments are attested before anything stops")
                .contains("cannot carry the conversation"),
            "{label}"
        );
        drop((_a, _b, _c));
        let (row, _a, _b, _c) = carry_ready_row(
            "codex",
            crate::session::View::Structured,
            shared_root,
            bound,
        );
        assert!(
            lifecycle::account_swap_refusal(&row, &body)
                .expect("a retained command naming another agent is refused up front")
                .contains("cannot carry the conversation"),
            "{label}"
        );
    }
}

#[test]
fn a_terminal_swap_needs_the_target_profile_to_resume() {
    let required = account_swap_body(Some("b"));
    let mut plain = account_swap_body(Some("b"));
    plain.require_account_carry = false;
    for (body, structured, resumes, refused) in [
        (&required, false, false, true),
        (&required, false, true, false),
        (&required, true, false, false),
        (&plain, false, false, false),
    ] {
        assert_eq!(
            lifecycle::terminal_resume_refusal(body, structured, resumes).is_some(),
            refused,
            "structured={structured} resumes={resumes}"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_required_terminal_swap_reads_the_target_profiles_resume_setting() {
    let (row, _a, _b, _c) = carry_ready_row("claude", crate::session::View::Terminal, false, true);
    // The outgoing profile resumes (the default); only the target turns it off.
    crate::session::config::profile_config::update_profile_config("other", |config| {
        config.overrides.insert(
            "session".into(),
            serde_json::json!({ "auto_resume_on_restart": false }),
        );
        Ok(())
    })
    .unwrap();
    crate::server::test_support::seed_instances_on_disk_for_test(
        &row.source_profile,
        vec![row.clone()],
    );
    crate::server::test_support::seed_instances_on_disk_for_test("other", Vec::new());
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let mut body = account_swap_body(Some("b"));
    body.profile = Some("other".into());
    let response = lifecycle::prepare_agent_session(
        state.clone(),
        row.id.clone(),
        Ok(None),
        lifecycle::AgentPreparation::Restart,
        Some(Arc::new(body)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "account_swap_unavailable");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("auto_resume_on_restart"));
    let live = state.instances.read().await[0].clone();
    assert_eq!(live.tool, "a");
    assert_eq!(live.source_profile, row.source_profile);
}

#[tokio::test]
#[serial_test::serial]
async fn account_targets_list_only_names_that_keep_the_conversation() {
    let _app = crate::session::test_support::isolate_app_dir();
    let stub = tempfile::tempdir().unwrap();
    let _claude = crate::session::test_support::install_login_shell_path_command(
        stub.path(),
        "claude",
        "#!/bin/sh\nexit 1\n",
    );
    let home = dirs::home_dir().unwrap();
    let app = crate::session::get_app_dir().unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("config.toml"),
        "[session.custom_agents]\na = \"claude\"\nb = \"claude\"\nother = \"opaque-wrapper\"\n\
         [session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\nc = \"claude\"\n\
         [session.agent_config_dir]\na = \"~/dir-a\"\nb = \"~/dir-b\"\nc = \"~/dir-c\"\n",
    )
    .unwrap();
    let profile = crate::session::config::effective_profile("");
    let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
    crate::session::config::profile_config::resolve_config_or_warn(&profile);

    let project = home.join("project");
    let sid = "11111111-2222-3333-4444-555555555555";
    let transcript = home
        .join("dir-a/projects")
        .join(crate::session::capture::encode_claude_project_path(
            &project.to_string_lossy(),
        ))
        .join(format!("{sid}.jsonl"));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, "conversation\n").unwrap();

    let mut row = Instance::new("accounts", project.to_str().unwrap());
    row.id = "accounts".into();
    row.source_profile = profile;
    row.tool = "a".into();
    row.command = "claude".into();
    row.detect_as = "claude".into();
    row.view = crate::session::View::Structured;
    row.agent_session_id = Some(sid.into());
    row.agent_session_binding = Some(crate::session::ConversationBinding {
        session_id: sid.into(),
        provenance: crate::session::ConversationProvenance::Asserted,
        transcript_path: None,
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![home.join("dir-a")],
            configuration: vec![],
            cwd: project,
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        }),
    });

    // The other claude accounts and the built-in qualify, `c` having no `custom_agents` entry;
    // the opaque wrapper and the session's own tool do not.
    assert_eq!(lifecycle::account_targets(&row), ["b", "c", "claude"]);

    let mut plain = row.clone();
    plain.view = crate::session::View::Terminal;
    assert!(lifecycle::account_targets(&plain).is_empty());
    let mut fresh = row;
    fresh.agent_session_id = None;
    fresh.agent_session_binding = None;
    assert!(lifecycle::account_targets(&fresh).is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn account_targets_route_honours_the_guards() {
    let _app = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let mut inst = Instance::new("targets-guard", project.path().to_str().unwrap());
    inst.id = "targets-guard".into();
    inst.view = crate::session::View::Structured;
    let read_only =
        crate::server::test_support::build_test_app_state_configured(vec![inst.clone()], |state| {
            state.read_only = true
        });
    let cityhall = crate::server::test_support::build_test_app_state_cityhall(vec![inst.clone()]);
    let open = crate::server::test_support::build_test_app_state(vec![inst]);
    for (state, id, expected) in [
        (read_only, "targets-guard", StatusCode::FORBIDDEN),
        (cityhall, "targets-guard", StatusCode::FORBIDDEN),
        (open.clone(), "missing", StatusCode::NOT_FOUND),
        (open, "targets-guard", StatusCode::OK),
    ] {
        let response =
            session_account_targets(axum::extract::State(state), axum::extract::Path(id.into()))
                .await;
        assert_eq!(response.status(), expected, "{id}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_failover_swap_refuses_once_the_park_moved_on() {
    use crate::acp::Event;

    let _home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::tempdir().unwrap();
    let mut row = Instance::new("failover-cas", project.path().to_str().unwrap());
    row.id = "failover-cas".into();
    row.source_profile = "default".into();
    row.view = crate::session::View::Structured;
    row.tool = "claude".into();
    row.status = Status::Idle;
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for (seq, event) in [
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::hours(1)),
                kind: "usage".into(),
            },
        },
        Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        },
    ]
    .iter()
    .enumerate()
    {
        state
            .acp_event_store
            .record("failover-cas", u64::try_from(seq).unwrap() + 1, event)
            .unwrap();
    }
    let head = state.acp_event_store.highest_seq("failover-cas");

    // The decision was made on an older head: a prompt landed since.
    let error = lifecycle::failover_account_swap(&state, "failover-cas", "claude-b", head - 1, 0)
        .await
        .unwrap_err();
    assert!(error.message.contains("moved on"), "{error:?}");
    assert!(
        !error.permanent,
        "a log head that moved without ending the park may clear"
    );

    // On the current head the guard passes and the swap's own refusal answers
    // (no recorded conversation), still before anything stops.
    let error = lifecycle::failover_account_swap(&state, "failover-cas", "claude-b", head, 0)
        .await
        .unwrap_err();
    assert!(
        error.message.contains("without losing the conversation"),
        "{error:?}"
    );
    assert!(error.permanent, "a refused swap is not retried");
    let rows = state.instances.read().await;
    assert_eq!(
        (rows[0].tool.as_str(), rows[0].status),
        ("claude", Status::Idle)
    );
    assert!(
        !rows[0].is_idle_dormant(),
        "a refusal before the tool flipped must not leave the restart's dormant marker"
    );
}

/// A failover swap that fails after the row took the new account must not leave it there: the
/// next park on the old account would be recorded against the new one (the limit table is keyed
/// by the account the row's tool resolves to).
#[tokio::test]
#[serial_test::serial]
async fn a_failed_failover_swap_leaves_the_row_on_its_account() {
    use crate::acp::Event;

    let (mut row, _a, _b, _c) =
        carry_ready_row("claude", crate::session::View::Structured, false, true);
    row.agent_name = Some("a".into());
    crate::server::test_support::seed_instances_on_disk_for_test(
        &row.source_profile,
        vec![row.clone()],
    );
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for (seq, event) in [
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(2)),
                kind: "weekly".into(),
            },
        },
        Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        },
    ]
    .iter()
    .enumerate()
    {
        state
            .acp_event_store
            .record(&row.id, u64::try_from(seq).unwrap() + 1, event)
            .unwrap();
    }
    let head = state.acp_event_store.highest_seq(&row.id);

    // The source account holds no transcript, so the carry fails once the row has moved.
    let error =
        lifecycle::failover_account_swap(&state, &row.id, "b", head, row.lifecycle_generation)
            .await
            .expect_err("the carry has nothing to copy");
    assert!(
        !error.permanent,
        "a failed carry may clear by itself: {error:?}"
    );

    let on_disk = crate::session::Storage::open_unwatched(&row.source_profile)
        .unwrap()
        .load()
        .unwrap()
        .into_iter()
        .find(|stored| stored.id == row.id)
        .unwrap();
    let live = state.instances.read().await[0].clone();
    for (place, tool, detect_as) in [
        ("disk", &on_disk.tool, &on_disk.detect_as),
        ("memory", &live.tool, &live.detect_as),
    ] {
        assert_eq!(
            (tool.as_str(), detect_as.as_str()),
            ("a", "claude"),
            "{place}"
        );
    }
    assert_eq!(
        (on_disk.agent_name.as_deref(), live.agent_name.as_deref()),
        (Some("a"), Some("a"))
    );
    assert!(
        !on_disk.is_idle_dormant() && !live.is_idle_dormant(),
        "the reaper skips dormant rows, so a failed swap must not leave the restart's marker"
    );
}

/// A parked structured row on account `a` whose swap to `b` fails after the row took `b`.
async fn failing_failover_swap_fixture(
    launcher: Option<crate::acp::supervisor::Launcher>,
) -> (
    Arc<AppState>,
    Instance,
    u64,
    impl Sized,
    impl Sized,
    impl Sized,
) {
    use crate::acp::Event;

    let (row, a, b, c) = carry_ready_row("claude", crate::session::View::Structured, false, true);
    crate::server::test_support::seed_instances_on_disk_for_test(
        &row.source_profile,
        vec![row.clone()],
    );
    let state = match launcher {
        Some(launcher) => {
            // The conversation has a transcript on `a`, so the carry succeeds and the swap
            // reaches the launch.
            let transcript = dirs::home_dir()
                .unwrap()
                .join("a/projects")
                .join(crate::session::capture::encode_claude_project_path(
                    &row.project_path,
                ))
                .join(format!(
                    "{}.jsonl",
                    row.agent_session_id.as_deref().unwrap()
                ));
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            std::fs::write(transcript, "conversation\n").unwrap();
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })
            .unwrap();
            crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                launcher,
            )
        }
        None => crate::server::test_support::build_test_app_state(vec![row.clone()]),
    };
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for (seq, event) in [
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(2)),
                kind: "weekly".into(),
            },
        },
        Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        },
    ]
    .iter()
    .enumerate()
    {
        state
            .acp_event_store
            .record(&row.id, u64::try_from(seq).unwrap() + 1, event)
            .unwrap();
    }
    let head = state.acp_event_store.highest_seq(&row.id);
    (state, row, head, a, b, c)
}

/// What another lifecycle operation leaves durably: a newer generation, `edit` applied.
async fn another_operation_completes(
    state: &Arc<AppState>,
    row: &Instance,
    edit: impl FnOnce(&mut Instance) + Send + 'static,
) {
    use crate::session::SessionStore;

    let worker_state = state.clone();
    let profile = row.source_profile.clone();
    let id = row.id.clone();
    tokio::task::spawn_blocking(move || {
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state,
            &profile,
            Some(id.clone()),
        )
        .unwrap();
        (&native as &dyn SessionStore)
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.lifecycle_reservation = None;
                row.lifecycle_generation += 1;
                edit(row);
                Ok(())
            })
            .unwrap();
    })
    .await
    .unwrap();
}

/// A user stop that completes after the failed swap released its locks but before the rollback
/// runs keeps its dormant marker: the rollback only undoes what the swap itself wrote.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_failover_rollback_leaves_a_newer_stop_alone() {
    let (state, row, head, _a, _b, _c) = failing_failover_swap_fixture(None).await;
    let newer = {
        let state = state.clone();
        let row = row.clone();
        async move {
            another_operation_completes(&state, &row, |row| {
                row.status = Status::Stopped;
                row.idle_dormant_since = Some(crate::time::Timestamp::now());
            })
            .await;
        }
    };

    lifecycle::failover_account_swap_with(
        &state,
        &row.id,
        "b",
        head,
        row.lifecycle_generation,
        newer,
    )
    .await
    .expect_err("the carry has nothing to copy");

    let live = state.instances.read().await[0].clone();
    assert!(
        live.is_idle_dormant(),
        "the newer stop's marker must survive the rollback"
    );
}

/// A newer restart that completes in the same window keeps the account it chose.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_failover_rollback_leaves_a_newer_restart_alone() {
    let (state, row, head, _a, _b, _c) = failing_failover_swap_fixture(None).await;
    let newer = {
        let state = state.clone();
        let row = row.clone();
        async move {
            another_operation_completes(&state, &row, |row| {
                row.tool = "b".into();
                row.detect_as = "claude".into();
                row.status = Status::Idle;
                row.idle_dormant_since = None;
            })
            .await;
        }
    };

    lifecycle::failover_account_swap_with(
        &state,
        &row.id,
        "b",
        head,
        row.lifecycle_generation,
        newer,
    )
    .await
    .expect_err("the carry has nothing to copy");

    let live = state.instances.read().await[0].clone();
    assert_eq!(live.tool, "b", "the newer restart's account stands");
}

/// A restart to another account that completes after the failover was decided but before the
/// failover takes its locks moved the row on: when the failover then fails, the rollback returns
/// the row to the account it found under its locks, not the one the decision saw.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_failover_rolls_back_to_the_account_it_found_under_its_locks() {
    let (state, row, head, _a, _b, _c) = failing_failover_swap_fixture(None).await;
    let generation = row.lifecycle_generation;
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeLocks);
    let swap = tokio::spawn({
        let state = state.clone();
        let id = row.id.clone();
        async move { lifecycle::failover_account_swap(&state, &id, "b", head, generation).await }
    });
    entered.await.expect("the failover waits for its locks");

    // A manual restart to `c` ran meanwhile and failed without appending an event.
    another_operation_completes(&state, &row, |row| {
        row.tool = "c".into();
        row.detect_as = "claude".into();
    })
    .await;
    {
        let mut rows = state.instances.write().await;
        rows[0].tool = "c".into();
        rows[0].detect_as = "claude".into();
    }

    release.send(()).unwrap();
    swap.await
        .unwrap()
        .expect_err("the carry from `c` has nothing to copy");

    let live = state.instances.read().await[0].clone();
    assert_eq!(live.tool, "c", "the rollback must not write `a` back");
    let on_disk = crate::session::Storage::open_unwatched(&row.source_profile)
        .unwrap()
        .load()
        .unwrap()
        .into_iter()
        .find(|stored| stored.id == row.id)
        .unwrap();
    assert_eq!(on_disk.tool, "c");
}

/// An agent that rejects `initialize` for want of a login fails the launch on the ready
/// channel, which publishes no startup error. The failure still names the login as the cause, so
/// the failover can take the target out of the pool before the rollback.
#[tokio::test]
#[serial_test::serial]
async fn a_login_failure_at_initialize_is_reported_by_the_failed_swap() {
    let (state, row, head, _a, _b, _c) = failing_failover_swap_fixture(Some(
        crate::server::test_support::unauthenticated_launcher(),
    ))
    .await;

    let error =
        lifecycle::failover_account_swap(&state, &row.id, "b", head, row.lifecycle_generation)
            .await
            .expect_err("the target cannot log in");

    assert!(
        error.message.to_lowercase().contains("authentic"),
        "the cause is kept: {error:?}"
    );
    assert!(
        error.target_auth_failed,
        "the failover learns the target could not log in: {error:?}"
    );
    assert!(!error.permanent, "a login may be repaired: {error:?}");
    let live = state.instances.read().await[0].clone();
    assert_eq!(live.tool, "a", "the row is back on its own account");
}

/// A launcher that rejects its first `limited` launches for a rate limit, as the connection task
/// reports a limit hit at `initialize`, and starts a fake worker for every later one.
fn rate_limited_then_working_launcher(
    limited: usize,
) -> (
    crate::acp::supervisor::Launcher,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&launches);
    let working = crate::server::test_support::succeeding_launcher();
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, id| {
        let call = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call < limited {
            Box::pin(async {
                Err::<crate::acp::acp_client::AcpClient, _>(
                    crate::acp::acp_client::AcpError::RateLimited(Box::new(
                        crate::acp::state::RateLimitInfo {
                            status: "limited".into(),
                            resets_at: Some(
                                crate::time::Timestamp::now() + crate::time::Duration::hours(3),
                            ),
                            kind: "usage".into(),
                        },
                    )),
                )
            })
        } else {
            working(config, id)
        }
    });
    (launcher, launches)
}

/// A parked row on account `a` with failover over `a`, `b` and `c`, a transcript on `a` so a swap
/// carries, and `launcher` deciding how each launch ends.
async fn failover_pool_fixture(
    launcher: crate::acp::supervisor::Launcher,
) -> (
    Arc<AppState>,
    Instance,
    std::path::PathBuf,
    impl Sized,
    impl Sized,
    impl Sized,
) {
    use crate::acp::Event;

    let (row, guard_a, guard_b, guard_c) =
        carry_ready_row("claude", crate::session::View::Structured, false, true);
    // Account keys are resolved paths, so the expected keys must be resolved the same way.
    let home = std::fs::canonicalize(dirs::home_dir().unwrap()).unwrap();
    std::fs::write(
        crate::session::get_app_dir().unwrap().join("config.toml"),
        "[acp]\nrate_limit_failover = true\n\
         rate_limit_failover_accounts = [\"a\", \"b\", \"c\"]\n\
         [session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\nc = \"claude\"\n\
         [session.agent_config_dir]\na = \"~/a\"\nb = \"~/b\"\nc = \"~/c\"\n",
    )
    .unwrap();
    crate::session::config::profile_config::resolve_config_or_warn(&row.source_profile);
    let transcript = home
        .join("a/projects")
        .join(crate::session::capture::encode_claude_project_path(
            &row.project_path,
        ))
        .join(format!(
            "{}.jsonl",
            row.agent_session_id.as_deref().unwrap()
        ));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(transcript, "conversation\n").unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .unwrap();
    crate::server::test_support::seed_instances_on_disk_for_test(
        &row.source_profile,
        vec![row.clone()],
    );
    let state = crate::server::test_support::build_test_app_state_with_launcher(
        vec![row.clone()],
        launcher,
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for (seq, event) in [
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(2)),
                kind: "weekly".into(),
            },
        },
        Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        },
    ]
    .iter()
    .enumerate()
    {
        state
            .acp_event_store
            .record(&row.id, u64::try_from(seq).unwrap() + 1, event)
            .unwrap();
    }
    state
        .acp_supervisor
        .hydrate_seqs([(row.id.clone(), state.acp_event_store.highest_seq(&row.id))]);
    (state, row, home, guard_a, guard_b, guard_c)
}

/// One reaper pass, then the failover it started has finished.
async fn reaper_pass(state: &Arc<AppState>, id: &str) {
    let mut attempted: std::collections::HashSet<String> = [id.to_string()].into();
    crate::server::acp_reconciler::reap_rate_limit_resumes(
        state,
        &mut attempted,
        &std::collections::HashSet::new(),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while crate::server::acp_reconciler::failover_in_flight(id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the failover task must finish");
}

/// B rejects `initialize` for a rate limit. The limit is B's: it is recorded against B, stays out
/// of A's state and of the session's log, and the next pass moves on to C.
#[tokio::test]
#[serial_test::serial]
async fn a_target_limited_at_initialize_is_skipped_by_the_next_pass() {
    let (launcher, launches) = rate_limited_then_working_launcher(1);
    let (state, row, home, _a, _b, _c) = failover_pool_fixture(launcher).await;
    let head = state.acp_event_store.highest_seq(&row.id);
    let key = |account: &str| home.join(account).to_string_lossy().into_owned();

    reaper_pass(&state, &row.id).await;

    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        state.acp_event_store.highest_seq(&row.id),
        head,
        "B's rejection parks nothing: the log still holds A's park"
    );
    let on_b = state.acp_event_store.account_state(&key("b")).unwrap();
    let usage = on_b.window("usage").expect("B's limit is B's");
    assert!(usage.until_ms > crate::time::Timestamp::now().as_millis());
    let on_a = state.acp_event_store.account_state(&key("a")).unwrap();
    assert!(on_a.window("usage").is_none(), "A never saw B's window");
    assert!(on_a.window("weekly").is_some(), "A keeps its own park");
    assert_eq!(state.instances.read().await[0].tool, "a");

    reaper_pass(&state, &row.id).await;

    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        state.instances.read().await[0].tool,
        "c",
        "B is limited, so the next pass takes C"
    );
}

/// A failover held before its pre-launch hooks has released its locks, so a user stop and a
/// newer restart can launch meanwhile. A limit rejecting that newer launch is the session's own:
/// it parks the session and wakes the reaper, and the obsolete failover, which never launched,
/// leaves the newer row alone.
#[tokio::test]
#[serial_test::serial]
async fn a_newer_launch_limited_during_an_old_failover_hook_still_parks() {
    let (launcher, launches) = rate_limited_then_working_launcher(1);
    let (state, row, _home, _a, _b, _c) = failover_pool_fixture(launcher).await;
    let head = state.acp_event_store.highest_seq(&row.id);
    let generation = row.lifecycle_generation;
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeHooks);

    let old = tokio::spawn({
        let state = state.clone();
        let id = row.id.clone();
        async move { lifecycle::failover_account_swap(&state, &id, "b", head, generation).await }
    });
    entered.await.expect("the failover reached its hook");

    let stopped = super::stop_session(
        axum::extract::State(state.clone()),
        axum::extract::Path(row.id.clone()),
        axum::body::Bytes::new(),
    )
    .await
    .into_response();
    assert!(
        stopped.status().is_success(),
        "the user stops the pending launch: {}",
        stopped.status()
    );
    let response = lifecycle::prepare_agent_session(
        state.clone(),
        row.id.clone(),
        Ok(None),
        lifecycle::AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            tool: Some("c".into()),
            skip_on_launch: true,
            ..Default::default()
        })),
    )
    .await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the newer restart launched, and the limit rejected it: {status} {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        state.acp_event_store.highest_seq(&row.id) > head,
        "the newer launch's limit is published as the session's park"
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.acp_supervisor.rate_limit_parked(),
    )
    .await
    .expect("the reaper is woken for the newer park");

    release.send(()).unwrap();
    old.await
        .unwrap()
        .expect_err("the obsolete failover was superseded");
    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the obsolete failover never launched"
    );
    assert_eq!(
        state.instances.read().await[0].tool,
        "c",
        "the obsolete failover must not restore its row over the newer restart"
    );
}

/// An owner stop of the workerless parked row that completes before the failover takes its
/// locks leaves a newer stopped, dormant row. The failover decided on the row before it, so it
/// neither launches nor consumes that stop.
#[tokio::test]
#[serial_test::serial]
async fn a_failover_leaves_an_owner_stop_that_landed_before_its_locks() {
    let (launcher, launches) = rate_limited_then_working_launcher(0);
    let (state, row, _home, _a, _b, _c) = failover_pool_fixture(launcher).await;
    let head = state.acp_event_store.highest_seq(&row.id);
    let generation = row.lifecycle_generation;
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeLocks);
    let swap = tokio::spawn({
        let state = state.clone();
        let id = row.id.clone();
        async move { lifecycle::failover_account_swap(&state, &id, "b", head, generation).await }
    });
    entered.await.expect("the failover waits for its locks");

    let stopped = super::stop_session(
        axum::extract::State(state.clone()),
        axum::extract::Path(row.id.clone()),
        axum::body::Bytes::new(),
    )
    .await
    .into_response();
    assert!(stopped.status().is_success(), "{}", stopped.status());
    let stop = state.instances.read().await[0].clone();
    assert!(stop.is_idle_dormant(), "a stop leaves the row dormant");

    release.send(()).unwrap();
    swap.await
        .unwrap()
        .expect_err("the failover decided before the stop");

    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    let live = state.instances.read().await[0].clone();
    let on_disk = crate::session::Storage::open_unwatched(&row.source_profile)
        .unwrap()
        .load()
        .unwrap()
        .remove(0);
    for (place, found) in [("memory", &live), ("disk", &on_disk)] {
        assert_eq!(
            (found.lifecycle_generation, found.is_idle_dormant()),
            (stop.lifecycle_generation, true),
            "{place}: the owner's stop stands"
        );
        assert_eq!(found.tool, "a", "{place}");
    }
}

/// The control for the stop above: with nothing in between, the same failover launches.
#[tokio::test]
#[serial_test::serial]
async fn a_failover_with_no_stop_in_between_launches() {
    let (launcher, launches) = rate_limited_then_working_launcher(0);
    let (state, row, _home, _a, _b, _c) = failover_pool_fixture(launcher).await;
    let head = state.acp_event_store.highest_seq(&row.id);
    another_operation_completes(&state, &row, |row| row.agent_name = Some("a".into())).await;
    state.instances.write().await[0].agent_name = Some("a".into());
    let generation = state.instances.read().await[0].lifecycle_generation;

    lifecycle::failover_account_swap(&state, &row.id, "b", head, generation)
        .await
        .expect("nothing moved the row");

    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(state.instances.read().await[0].tool, "b");
    let on_disk = crate::session::Storage::open_unwatched(&row.source_profile)
        .unwrap()
        .load()
        .unwrap()
        .remove(0);
    assert_eq!(on_disk.agent_name, None);
}

/// A rate-limit park drops its worker handle but leaves the runner alive. Retiring that runner
/// during the swap must not end the park before the interrupted prompt is continued.
#[tokio::test]
#[serial_test::serial]
async fn a_failover_over_a_leftover_runner_continues_the_interrupted_prompt() {
    use crate::acp::Event;
    use crate::process::worker_registry::{self, WorkerRecord};

    let (launcher, _launches) = rate_limited_then_working_launcher(0);
    let (state, row, _home, _a, _b, _c) = failover_pool_fixture(launcher).await;
    let events = [
        Event::UserPromptSent {
            text: "finish the migration".into(),
            attachments: Vec::new(),
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        },
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(crate::time::Timestamp::now() + crate::time::Duration::days(2)),
                kind: "weekly".into(),
            },
        },
        Event::Stopped {
            reason: "rate_limited".into(),
            initiator: None,
        },
    ];
    let mut head = state.acp_event_store.highest_seq(&row.id);
    for event in &events {
        head += 1;
        state.acp_event_store.record(&row.id, head, event).unwrap();
    }
    state.acp_supervisor.hydrate_seqs([(row.id.clone(), head)]);
    let mut runner = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let record = WorkerRecord::new(
        row.id.clone(),
        runner.id(),
        worker_registry::socket_path_for(&row.id).unwrap(),
        "claude-agent-acp".into(),
        "claude".into(),
        std::env::temp_dir(),
        None,
        vec![],
        vec![],
        None,
        None,
    );
    runner.kill().unwrap();
    runner.wait().unwrap();
    worker_registry::save(&record).unwrap();

    lifecycle::failover_account_swap(&state, &row.id, "b", head, row.lifecycle_generation)
        .await
        .expect("nothing moved the row");

    assert!(
        state
            .acp_event_store
            .replay_from(&row.id, head + 1)
            .iter()
            .any(|(_, event)| matches!(event, Event::RateLimitAutoResumed { manual: true, .. })),
        "the swap must continue the parked turn"
    );
    let turn = state.instances.read().await[0].pending_initial_turn.clone();
    assert_eq!(
        turn.map(|turn| turn.text).as_deref(),
        Some("finish the migration"),
        "the interrupted prompt is the next turn"
    );
}

/// Every other account limited at `initialize`: attempts stop, and the session stays on A's park.
#[tokio::test]
#[serial_test::serial]
async fn an_entirely_limited_pool_is_attempted_once_per_account() {
    let (launcher, launches) = rate_limited_then_working_launcher(usize::MAX);
    let (state, row, _home, _a, _b, _c) = failover_pool_fixture(launcher).await;
    let head = state.acp_event_store.highest_seq(&row.id);

    for _ in 0..4 {
        reaper_pass(&state, &row.id).await;
    }

    assert_eq!(
        launches.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "B and C were each tried once, then nothing is left"
    );
    assert_eq!(state.acp_event_store.highest_seq(&row.id), head);
    let live = state.instances.read().await[0].clone();
    assert_eq!(live.tool, "a");
    assert!(!live.is_idle_dormant());
}

async fn project_current(state: &Arc<AppState>) -> Vec<SessionResponse> {
    let workers = state.acp_supervisor.worker_states_snapshot().await;
    project_sessions(state, &workers).await
}

/// A new Structured session's worker comes up as its first start, which the sidebar reads as
/// Starting rather than Resuming.
#[tokio::test]
#[serial_test::serial]
async fn a_created_structured_session_lists_its_worker_as_a_first_start() {
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| state.has_acknowledged_agent_hooks = true)
        .unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let launcher: crate::acp::supervisor::Launcher = {
        let (entered, release) = (entered.clone(), release.clone());
        Arc::new(move |_config, _id| {
            let (entered, release) = (entered.clone(), release.clone());
            Box::pin(async move {
                entered.notify_one();
                release.notified().await;
                Err(crate::acp::acp_client::AcpError::Spawn("released".into()))
            })
        })
    };
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    let (status, created) = post_create(
        &state,
        serde_json::json!({
            "title": "first", "path": "", "tool": "claude",
            "scratch": true, "view": "structured", "profile": "test",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the worker start reaches the launcher");
    let listed = project_current(&state).await;
    let row = listed
        .iter()
        .find(|session| session.id == created["id"])
        .unwrap();
    let row = serde_json::to_value(row).unwrap();
    assert_eq!(row["acp_worker_start"]["kind"], "first_start", "{row}");
    release.notify_one();
}

// The projection reports the caller's worker snapshot, not a fresh read, so a
// recorded snapshot always matches what was published.
#[tokio::test]
#[serial_test::serial]
async fn project_sessions_reports_the_supplied_worker_snapshot() {
    let _home = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state(vec![Instance::new(
        "w",
        "/tmp/projection-worker",
    )]);
    let id = state.instances.read().await[0].id.clone();
    assert!(state
        .acp_supervisor
        .worker_states_snapshot()
        .await
        .is_empty());
    let resuming =
        std::collections::HashMap::from([(id, (crate::daemon::AcpWorkerState::Resuming, None))]);
    let response = project_sessions(&state, &resuming).await;
    assert_eq!(
        response[0].acp_worker_state,
        crate::daemon::AcpWorkerState::Resuming
    );
}

// A projection must resolve each profile's config once, not once per row (#5665).
#[tokio::test]
#[serial_test::serial]
async fn project_sessions_resolves_profile_config_once_per_profile() {
    let _home = crate::session::test_support::isolate_app_dir();
    let terminal_rows = |count: usize| -> Vec<Instance> {
        (0..count)
            .map(|i| {
                let mut inst = Instance::new(&format!("row-{i}"), "/tmp/projection-resolves");
                inst.id = format!("row-{i}");
                inst.tool = "claude".to_string();
                inst.source_profile = "projection-resolves".to_string();
                inst
            })
            .collect()
    };
    let resolves_for = |rows: Vec<Instance>| async move {
        let state = crate::server::test_support::build_test_app_state(rows);
        crate::session::config::profile_config::RESOLVES.with(|n| n.set(0));
        project_current(&state).await;
        crate::session::config::profile_config::RESOLVES.with(|n| n.get())
    };
    let one = resolves_for(terminal_rows(1)).await;
    let five = resolves_for(terminal_rows(5)).await;
    assert!(one >= 1, "the projection must resolve the row's profile");
    assert_eq!(one, five, "config resolves grew with row count");
}

// Archived and trashed rows render stopped, so they skip resume availability (#5665).
#[tokio::test]
#[serial_test::serial]
async fn project_sessions_omits_context_resume_for_archived_and_trashed_rows() {
    let _home = crate::session::test_support::isolate_app_dir();
    let row = |id: &str| {
        let mut inst = Instance::new(id, "/tmp/projection-sunk");
        inst.id = id.to_string();
        inst.tool = "claude".to_string();
        inst
    };
    let live = row("live");
    let mut archived = row("archived");
    archived.archived_at = Some(crate::time::Timestamp::now());
    let mut trashed = row("trashed");
    trashed.trashed_at = Some(crate::time::Timestamp::now());
    let state = crate::server::test_support::build_test_app_state(vec![live, archived, trashed]);
    let response = project_current(&state).await;
    let resume = |id: &str| {
        response
            .iter()
            .find(|s| s.id == id)
            .expect("projected row")
            .context_resume
    };
    assert!(resume("live").is_some());
    assert_eq!(resume("archived"), None);
    assert_eq!(resume("trashed"), None);
}

/// The list says how many messages each daemon queue holds and what it waits on, as a prompt
/// sent now would be told, so a sidebar row shows both without the session being opened.
#[tokio::test]
async fn the_list_projects_each_queues_count_and_what_it_waits_on() {
    use crate::acp::dispatch::QueueReason;
    use crate::acp::Event;
    use crate::daemon::QueuedPromptEntry;

    let entry = |seq: u64, text: &str| QueuedPromptEntry {
        id: format!("prompt-{seq}"),
        seq,
        text: text.into(),
        attachments: Vec::new(),
        created_at: "2026-01-01T00:00:00Z".into(),
        origin_device: None,
        origin_plugin: None,
        origin_session: None,
        origin: crate::daemon::PromptOrigin::Unknown,
    };
    // (id, queued texts, worker running, turn running, steerable, expected reason).
    // "parked" has no worker but a rate-limit park, so a prompt sent now would go out.
    // "resuming" has its worker mid-respawn, which a prompt counts as running.
    let cases: [(&str, &[&str], bool, bool, bool, Option<QueueReason>); 7] = [
        (
            "busy",
            &["next"],
            true,
            true,
            false,
            Some(QueueReason::TurnActive),
        ),
        (
            "solo-first",
            &["/compact", "then this"],
            true,
            true,
            true,
            Some(QueueReason::TurnActive),
        ),
        ("steerable", &["next"], true, true, true, None),
        (
            "no-worker",
            &["next"],
            false,
            false,
            false,
            Some(QueueReason::WorkerDown),
        ),
        ("empty", &[], true, true, false, None),
        ("parked", &["next"], false, false, false, None),
        (
            "resuming",
            &["next"],
            true,
            true,
            false,
            Some(QueueReason::TurnActive),
        ),
    ];
    let rows: Vec<Instance> = cases
        .iter()
        .map(|(id, texts, ..)| {
            let mut inst = Instance::new(id, "/tmp/queued");
            inst.id = (*id).into();
            inst.view = crate::session::View::Structured;
            inst.tool = "claude".into();
            inst.agent_name = Some("claude".into());
            inst.queued_prompts = texts
                .iter()
                .zip(1..)
                .map(|(t, seq)| entry(seq, t))
                .collect();
            inst
        })
        .collect();
    let state = crate::server::test_support::build_test_app_state(rows);
    for (id, _, running, turn, steerable, _) in &cases {
        if *running {
            state.acp_supervisor.test_insert_worker(id).await;
        }
        if *id == "resuming" {
            state.acp_supervisor.test_begin_respawn(id).await;
        }
        let capabilities = Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering: *steerable,
        };
        state.acp_event_store.record(id, 1, &capabilities).unwrap();
        if *turn {
            let prompt = Event::UserPromptSent {
                text: "working".into(),
                attachments: Vec::new(),
                merged_prompt_ids: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            };
            state.acp_event_store.record(id, 2, &prompt).unwrap();
        }
        if *id == "parked" {
            let limit = Event::RateLimit {
                info: crate::acp::state::RateLimitInfo {
                    status: "limited".into(),
                    resets_at: Some(
                        crate::time::Timestamp::now() + crate::time::Duration::hours(1),
                    ),
                    kind: "usage".into(),
                },
            };
            let stopped = Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
            };
            state.acp_event_store.record(id, 2, &limit).unwrap();
            state.acp_event_store.record(id, 3, &stopped).unwrap();
        }
        // The fold is the one seeded here, so a reason below is the projection's own.
        let fold = state.session_service.fold_control_state(id).await;
        assert_eq!(
            (fold.turn_active, fold.steering),
            (*turn, *steerable),
            "{id}"
        );
    }

    let response = project_current(&state).await;
    assert!(response[5].rate_limit.is_some(), "the park is projected");
    assert_eq!(
        response[6].acp_worker_state,
        crate::daemon::AcpWorkerState::Resuming
    );
    for ((id, texts, .., expected), row) in cases.iter().zip(&response) {
        assert_eq!(row.id, *id);
        assert_eq!(row.queued_count, texts.len(), "{id}");
        assert_eq!(row.queue_reason, *expected, "{id}");
    }
    let json = serde_json::to_value(&response[4]).unwrap();
    assert!(json.get("queued_count").is_none() && json.get("queue_reason").is_none());
    let json = serde_json::to_value(&response[0]).unwrap();
    assert_eq!(
        (json["queued_count"].as_u64(), json["queue_reason"].as_str()),
        (Some(1), Some("turn_active"))
    );
    // A daemon client decodes what the list sends, absent fields included.
    for row in &response {
        let decoded: crate::daemon::SessionResponse =
            serde_json::from_value(serde_json::to_value(row).unwrap()).unwrap();
        assert_eq!(
            (decoded.queued_count, decoded.queue_reason),
            (row.queued_count, row.queue_reason),
            "{}",
            row.id
        );
    }
}

/// A missing project path and a missing worktree branch carry their code header, so a
/// client that does not read error bodies can still say what was wrong.
#[tokio::test]
#[serial_test::serial]
async fn missing_path_and_branch_refusals_carry_their_code() {
    use crate::daemon::ApiErrorCode;
    use crate::server::test_support as support;
    let _home = crate::session::test_support::isolate_app_dir();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state(Vec::new());
    support::refresh_canonical_metadata_for_test(&state).await;
    let missing = tempfile::tempdir().unwrap().path().join("missing");
    let response = review_creation_trust(
        State(state.clone()),
        Ok(Json(
            serde_json::from_value(serde_json::json!({"path": missing, "profile": "test"}))
                .unwrap(),
        )),
    )
    .await;
    let code = |response: &axum::response::Response| {
        ApiErrorCode::from_headers(response.status(), response.headers(), false)
    };
    assert_eq!(code(&response), Some(ApiErrorCode::WorkingDirMissing));

    // `aoe add . -w ws/one -b --repo <missing>` names the repository it could not find.
    let (project, _repo) = crate::git::test_support::init_repo();
    let response = {
        use axum::response::IntoResponse;
        create_session(
            State(state),
            axum::extract::Query(CreateSessionQuery { wait: None }),
            None,
            None,
            None,
            axum::http::HeaderMap::new(),
            Ok(Json(
                serde_json::from_value(serde_json::json!({
                    "path": project.path(), "tool": "", "profile": "test",
                    "worktree_branch": "ws/one", "create_new_branch": true,
                    "extra_repo_paths": [missing], "cli": {"no_submodules": true},
                }))
                .unwrap(),
            )),
        )
        .await
        .into_response()
    };
    assert_eq!(code(&response), Some(ApiErrorCode::WorkingDirMissing));
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains(&*missing.to_string_lossy()), "{body}");

    for (error, expected) in [
        (
            anyhow::Error::from(crate::git::error::GitError::BranchNotFound("feat/x".into())),
            ApiErrorCode::BranchNotFound,
        ),
        (
            crate::session::builder::BuildRefusal::WorkingDirMissing("/nope".into()).into(),
            ApiErrorCode::WorkingDirMissing,
        ),
    ] {
        let failure = create_failure(
            &error,
            crate::server::create_progress::CreateStage::Preparing,
            "ref",
        )
        .unwrap();
        assert_eq!(code(&create_failure_response(failure)), Some(expected));
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn snooze_use_default_resolves_profile_config_on_the_daemon() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| c.session.snooze_duration_minutes = 7)?;
    let mut row = Instance::new("snooze-default", "/tmp/snooze-default");
    row.source_profile = "receipt".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let conflict = update_session_snooze(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(UpdateSnoozeBody {
            minutes: Some(5),
            use_default: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(conflict.status(), StatusCode::BAD_REQUEST);
    assert!(storage
        .load()?
        .iter()
        .all(|row| row.snoozed_until.is_none()));

    let response = update_session_snooze(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(UpdateSnoozeBody {
            minutes: None,
            use_default: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let stored = storage.load()?;
    let until = stored
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .snoozed_until;
    let remaining = until.unwrap() - crate::time::Timestamp::now();
    assert!(
        remaining > crate::time::Duration::minutes(6)
            && remaining <= crate::time::Duration::minutes(7)
    );
    Ok(())
}

#[tokio::test]
async fn snooze_use_default_names_an_out_of_range_profile_default() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_config(|c| c.session.snooze_duration_minutes = 0)?;
    let mut row = Instance::new("snooze-bad-default", "/tmp/snooze-bad-default");
    row.source_profile = "receipt".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;

    let response = update_session_snooze(
        State(state),
        Path(id),
        Ok(Json(UpdateSnoozeBody {
            minutes: None,
            use_default: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()["AoE-Error-Code"],
        "invalid_snooze_duration"
    );
    assert!(storage
        .load()?
        .iter()
        .all(|row| row.snoozed_until.is_none()));
    Ok(())
}

#[tokio::test]
async fn snooze_use_default_refuses_an_unreadable_profile_config() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("snooze-bad-toml", "/tmp/snooze-bad-toml");
    row.source_profile = "receipt".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    std::fs::write(
        crate::session::config::profile_config::get_profile_config_path("receipt")?,
        "[session\nsnooze_duration_minutes = ",
    )?;

    let response = update_session_snooze(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(UpdateSnoozeBody {
            minutes: None,
            use_default: true,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()["AoE-Error-Code"],
        "invalid_snooze_duration"
    );
    assert!(storage
        .load()?
        .iter()
        .all(|row| row.snoozed_until.is_none()));

    let explicit = update_session_snooze(
        State(state),
        Path(id.clone()),
        Ok(Json(UpdateSnoozeBody {
            minutes: Some(5),
            use_default: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(explicit.status(), StatusCode::OK);
    assert!(storage
        .load()?
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .snoozed_until
        .is_some());
    Ok(())
}

#[tokio::test]
async fn snooze_rechecks_the_reservation_on_the_persisted_row() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("snooze-stored-busy", "/tmp/snooze-stored-busy");
    row.source_profile = "receipt".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    let mut stored = row;
    stored.try_acquire_lifecycle_reservation(
        crate::session::LifecycleOperation::Purge,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;
    storage.update(|rows, _| {
        rows.push(stored);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    assert!(state.instances.read().await[0]
        .lifecycle_reservation
        .is_none());

    let response = update_session_snooze(
        State(state),
        Path(id),
        Ok(Json(UpdateSnoozeBody {
            minutes: Some(5),
            use_default: false,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::LifecycleLocked)
    );
    assert!(storage
        .load()?
        .iter()
        .all(|row| row.snoozed_until.is_none()));
    Ok(())
}

#[tokio::test]
async fn snooze_refuses_while_a_lifecycle_reservation_is_held() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("snooze-busy", "/tmp/snooze-busy");
    row.source_profile = "receipt".into();
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    let storage = Storage::new("receipt", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(row);
        Ok(())
    })?;
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
    state.runtime.publish(&state).await?;
    state.instances.write().await[0].try_acquire_lifecycle_reservation(
        crate::session::LifecycleOperation::Purge,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now(),
    )?;

    let snooze = |state: Arc<AppState>, id: String| async move {
        update_session_snooze(
            State(state),
            Path(id),
            Ok(Json(UpdateSnoozeBody {
                minutes: Some(5),
                use_default: false,
            })),
        )
        .await
        .into_response()
    };
    let response = snooze(state.clone(), id.clone()).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::LifecycleLocked)
    );
    assert!(storage
        .load()?
        .iter()
        .all(|row| row.snoozed_until.is_none()));

    state.instances.write().await[0].lifecycle_reservation = None;
    let response = snooze(state.clone(), id).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(storage
        .load()?
        .iter()
        .all(|row| row.snoozed_until.is_some()));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_sandboxed_restart_onto_a_host_only_agent_is_refused_before_anything_changes() {
    use std::os::unix::fs::PermissionsExt;
    let home = crate::session::test_support::isolate_app_dir();
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    crate::session::test_support::install_host_only_agent_plugin();
    let _unset = crate::session::test_support::EnvGuard::unset(&[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
    ]);
    let root = home.path().join(".claude").join("sandbox-v2");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".credentials.json"), "{}").unwrap();
    let project = tempfile::tempdir().unwrap();
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
        // A login-bound target makes the sandbox admission resolve the hook for it.
        c.session
            .agent_detect_as
            .insert("hostplug".into(), "claude".into());
    })
    .unwrap();
    let bin = tempfile::tempdir().unwrap();
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let marker = project.path().join("hook-ran");
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec![format!("touch '{}'", marker.display())];
    })
    .unwrap();
    let mut row = Instance::new("host-only-swap", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.status = Status::Stopped;
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "ubuntu:latest".to_string(),
        container_name: "host-only-swap-test".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let response = lifecycle::prepare_agent_session(
        state.clone(),
        row.id.clone(),
        Ok(None),
        lifecycle::AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            tool: Some("hostplug".into()),
            ..Default::default()
        })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "host_only_agent_in_sandbox");
    assert!(body["message"].as_str().unwrap().contains("hostplug"));
    assert!(
        !marker.exists(),
        "the before_start hook ran before the refusal"
    );
    assert_eq!(state.instances.read().await[0].tool, "claude");
    let stored = crate::session::Storage::open_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    assert_eq!(stored[0].tool, "claude");
    assert_eq!(stored[0].status, Status::Stopped);

    let mut unsandboxed = row.clone();
    unsandboxed.sandbox_info = None;
    let body = crate::daemon::RestartSessionBody {
        tool: Some("hostplug".into()),
        ..Default::default()
    };
    assert!(lifecycle::host_only_refusal(&row, &body).is_some());
    assert!(lifecycle::host_only_refusal(&unsandboxed, &body).is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn a_worktree_restart_onto_a_host_only_agent_is_refused_before_anything_changes() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    crate::session::test_support::install_host_only_agent_plugin();
    let project = tempfile::tempdir().unwrap();
    let marker = project.path().join("hook-ran");
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec![format!("touch '{}'", marker.display())];
    })
    .unwrap();
    let mut row = Instance::new("host-only-worktree", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.status = Status::Stopped;
    row.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature".into(),
        main_repo_path: project.path().to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let response = lifecycle::prepare_agent_session(
        state.clone(),
        row.id.clone(),
        Ok(None),
        lifecycle::AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            tool: Some("hostplug".into()),
            ..Default::default()
        })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "host_only_agent_in_sandbox");
    assert!(body["message"].as_str().unwrap().contains("worktree"));
    assert!(
        !marker.exists(),
        "the before_start hook ran before the refusal"
    );
    assert_eq!(state.instances.read().await[0].tool, "claude");
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_shelved_row_restarted_onto_a_host_only_agent_gets_the_shelved_refusal() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    crate::session::test_support::install_host_only_agent_plugin();
    let project = tempfile::tempdir().unwrap();
    for (shelve, sandboxed, code) in [
        (
            Instance::archive as fn(&mut Instance),
            true,
            "session_archived",
        ),
        (Instance::trash, false, "session_trashed"),
    ] {
        let mut row = Instance::new("shelved-host-only", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.status = Status::Stopped;
        if sandboxed {
            row.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: "shelved-host-only-test".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
        } else {
            row.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature".into(),
                main_repo_path: project.path().to_string_lossy().into_owned(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
        }
        shelve(&mut row);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let response = lifecycle::prepare_agent_session(
            state.clone(),
            row.id.clone(),
            Ok(None),
            lifecycle::AgentPreparation::Restart,
            Some(Arc::new(crate::daemon::RestartSessionBody {
                tool: Some("hostplug".into()),
                ..Default::default()
            })),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{code}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], code, "{body}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_host_only_agent_declared_after_the_early_check_is_refused_under_the_locks() {
    use std::os::unix::fs::PermissionsExt;
    let home = crate::session::test_support::isolate_app_dir();
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let project = tempfile::tempdir().unwrap();
    crate::session::test_support::install_host_only_agent_plugin();
    // The early check sees an override, so `hostplug` is not host-only yet.
    crate::session::config::update_config(|c| {
        c.session
            .agent_command_override
            .insert("hostplug".into(), "true".into());
    })
    .unwrap();
    let bin = tempfile::tempdir().unwrap();
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let marker = project.path().join("hook-ran");
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec![format!("touch '{}'", marker.display())];
    })
    .unwrap();
    let mut row = Instance::new("host-only-locked", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.status = Status::Stopped;
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: Some("host-only-locked-container".into()),
        image: "ubuntu:latest".to_string(),
        container_name: "host-only-locked-test".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeLocks);
    let restart = tokio::spawn({
        let state = state.clone();
        let id = row.id.clone();
        async move {
            lifecycle::prepare_agent_session(
                state,
                id,
                Ok(None),
                lifecycle::AgentPreparation::Restart,
                Some(Arc::new(crate::daemon::RestartSessionBody {
                    tool: Some("hostplug".into()),
                    ..Default::default()
                })),
            )
            .await
        }
    });
    entered.await.expect("the restart waits for its locks");
    crate::session::config::update_config(|c| {
        c.session.agent_command_override.remove("hostplug");
    })
    .unwrap();
    release.send(()).unwrap();

    let response = restart.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "host_only_agent_in_sandbox");
    assert!(!marker.exists(), "the before_start hook ran");
    assert_eq!(state.instances.read().await[0].tool, "claude");
    let stored = crate::session::Storage::open_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    assert_eq!(stored[0].tool, "claude");
    assert_eq!(stored[0].status, Status::Stopped);
    assert_eq!(
        stored[0]
            .sandbox_info
            .as_ref()
            .and_then(|info| info.container_id.as_deref()),
        Some("host-only-locked-container"),
        "the container was discarded"
    );
    drop(home);
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_host_only_agent_declared_after_the_early_check_leaves_a_structured_worker_running() {
    use std::os::unix::fs::PermissionsExt;
    let home = crate::session::test_support::isolate_app_dir();
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let project = tempfile::tempdir().unwrap();
    crate::session::test_support::install_host_only_agent_plugin();
    // The early check sees an override, so `hostplug` is not host-only yet.
    crate::session::config::update_config(|c| {
        c.session
            .agent_command_override
            .insert("hostplug".into(), "true".into());
    })
    .unwrap();
    let bin = tempfile::tempdir().unwrap();
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let marker = project.path().join("hook-ran");
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec![format!("touch '{}'", marker.display())];
    })
    .unwrap();
    let mut row = Instance::new("host-only-structured", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.view = crate::session::View::Structured;
    row.status = Status::Idle;
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: Some("host-only-structured-container".into()),
        image: "ubuntu:latest".to_string(),
        container_name: "host-only-structured-test".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    state.acp_supervisor.test_insert_worker(&row.id).await;
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeLocks);
    let restart = tokio::spawn({
        let state = state.clone();
        let id = row.id.clone();
        async move {
            lifecycle::prepare_agent_session(
                state,
                id,
                Ok(None),
                lifecycle::AgentPreparation::Restart,
                Some(Arc::new(crate::daemon::RestartSessionBody {
                    tool: Some("hostplug".into()),
                    ..Default::default()
                })),
            )
            .await
        }
    });
    entered.await.expect("the restart waits for its locks");
    crate::session::config::update_config(|c| {
        c.session.agent_command_override.remove("hostplug");
    })
    .unwrap();
    release.send(()).unwrap();

    let response = restart.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "host_only_agent_in_sandbox");
    assert_eq!(
        state.acp_supervisor.worker_state(&row.id).await,
        crate::daemon::AcpWorkerState::Running,
        "the worker was stopped before the refusal"
    );
    assert!(!marker.exists(), "the before_start hook ran");
    assert_eq!(state.instances.read().await[0].tool, "claude");
    let stored = crate::session::Storage::open_unwatched("default")
        .unwrap()
        .load()
        .unwrap();
    assert_eq!(stored[0].tool, "claude");
    assert_eq!(stored[0].status, Status::Idle);
    assert_eq!(
        stored[0]
            .sandbox_info
            .as_ref()
            .and_then(|info| info.container_id.as_deref()),
        Some("host-only-structured-container"),
        "the container was discarded"
    );
    drop(home);
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_host_only_agent_declared_after_a_structured_teardown_reports_the_stopped_worker() {
    use std::os::unix::fs::PermissionsExt;
    let home = crate::session::test_support::isolate_app_dir();
    let _reload = crate::plugin::ReloadRegistryOnDrop;
    let project = tempfile::tempdir().unwrap();
    crate::session::test_support::install_host_only_agent_plugin();
    // The early check sees an override, so `hostplug` is not host-only yet.
    crate::session::config::update_config(|c| {
        c.session
            .agent_command_override
            .insert("hostplug".into(), "true".into());
    })
    .unwrap();
    let bin = tempfile::tempdir().unwrap();
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let marker = project.path().join("hook-ran");
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start = vec![format!("touch '{}'", marker.display())];
    })
    .unwrap();
    let mut row = Instance::new("host-only-structured", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.view = crate::session::View::Structured;
    row.status = Status::Idle;
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: Some("host-only-structured-container".into()),
        image: "ubuntu:latest".to_string(),
        container_name: "host-only-structured-test".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    state.acp_supervisor.test_insert_worker(&row.id).await;
    let (entered, release) = lifecycle::launch_hook_gate::arm(
        &row.id,
        lifecycle::launch_hook_gate::Stage::AfterTeardown,
    );
    let restart = tokio::spawn({
        let state = state.clone();
        let id = row.id.clone();
        async move {
            lifecycle::prepare_agent_session(
                state,
                id,
                Ok(None),
                lifecycle::AgentPreparation::Restart,
                Some(Arc::new(crate::daemon::RestartSessionBody {
                    tool: Some("hostplug".into()),
                    ..Default::default()
                })),
            )
            .await
        }
    });
    entered
        .await
        .expect("the restart waits after stopping its worker");
    crate::session::config::update_config(|c| {
        c.session.agent_command_override.remove("hostplug");
    })
    .unwrap();
    release.send(()).unwrap();

    let response = restart.await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"], "host_only_agent_worker_stopped");
    let message = body["message"].as_str().unwrap();
    assert!(!message.contains("Nothing changed"), "{message}");
    assert_ne!(
        state.acp_supervisor.worker_state(&row.id).await,
        crate::daemon::AcpWorkerState::Running,
        "the worker should have been stopped"
    );
    assert!(!marker.exists(), "the before_start hook ran");
    assert_eq!(state.instances.read().await[0].tool, "claude");
    drop(home);
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_host_only_agent_declared_after_the_early_check_keeps_a_structured_stop() {
    use std::os::unix::fs::PermissionsExt;
    for (label, status, dormant) in [
        ("stopped", Status::Stopped, false),
        ("dormant", Status::Idle, true),
    ] {
        let home = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let project = tempfile::tempdir().unwrap();
        crate::session::test_support::install_host_only_agent_plugin();
        // The early check sees an override, so `hostplug` is not host-only yet.
        crate::session::config::update_config(|c| {
            c.session
                .agent_command_override
                .insert("hostplug".into(), "true".into());
        })
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        for binary in ["docker", "podman", "container"] {
            let script = bin.path().join(binary);
            std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(bin.path());
        let mut row = Instance::new("host-only-stop", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.view = crate::session::View::Structured;
        row.status = status;
        row.idle_dormant_since = dormant.then(crate::time::Timestamp::now);
        row.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("host-only-stop-container".into()),
            image: "ubuntu:latest".to_string(),
            container_name: "host-only-stop-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        std::fs::write(
            crate::process::worker_registry::workers_dir()
                .unwrap()
                .join(format!("{}.stop", row.id)),
            br#"{"pid":1,"generation":1,"token":"stop-token"}"#,
        )
        .unwrap();
        let intent_before = crate::process::worker_registry::stop_intent(&row.id)
            .unwrap()
            .expect("the seeded stop intent");

        let (entered, release) = lifecycle::launch_hook_gate::arm(
            &row.id,
            lifecycle::launch_hook_gate::Stage::BeforeLocks,
        );
        let restart = tokio::spawn({
            let state = state.clone();
            let id = row.id.clone();
            async move {
                lifecycle::prepare_agent_session(
                    state,
                    id,
                    Ok(None),
                    lifecycle::AgentPreparation::Restart,
                    Some(Arc::new(crate::daemon::RestartSessionBody {
                        tool: Some("hostplug".into()),
                        ..Default::default()
                    })),
                )
                .await
            }
        });
        entered.await.expect("the restart waits for its locks");
        crate::session::config::update_config(|c| {
            c.session.agent_command_override.remove("hostplug");
        })
        .unwrap();
        release.send(()).unwrap();

        let response = restart.await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{label}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "host_only_agent_in_sandbox", "{label}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("Nothing changed"),
            "{label}: {body}"
        );
        assert_eq!(
            crate::process::worker_registry::stop_intent(&row.id)
                .unwrap()
                .as_ref(),
            Some(&intent_before),
            "{label}: the stop was consumed"
        );
        let stored = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap();
        assert_eq!(stored[0].status, status, "{label}");
        assert_eq!(stored[0].idle_dormant_since.is_some(), dormant, "{label}");
        assert_eq!(stored[0].tool, "claude", "{label}");
        drop(home);
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_host_only_agent_declared_after_the_early_check_keeps_a_stop_after_retirement() {
    use lifecycle::launch_hook_gate::Stage;
    use std::os::unix::fs::PermissionsExt;
    for (label, stage, status, dormant) in [
        (
            "stopped after retirement",
            Stage::AfterResumeRetirement,
            Status::Stopped,
            false,
        ),
        (
            "dormant after retirement",
            Stage::AfterResumeRetirement,
            Status::Idle,
            true,
        ),
        (
            "stopped before reservation",
            Stage::BeforeReservation,
            Status::Stopped,
            false,
        ),
        (
            "dormant before reservation",
            Stage::BeforeReservation,
            Status::Idle,
            true,
        ),
    ] {
        let home = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let project = tempfile::tempdir().unwrap();
        crate::session::test_support::install_host_only_agent_plugin();
        // The early check sees an override, so `hostplug` is not host-only yet.
        crate::session::config::update_config(|c| {
            c.session
                .agent_command_override
                .insert("hostplug".into(), "true".into());
        })
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        for binary in ["docker", "podman", "container"] {
            let script = bin.path().join(binary);
            std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(bin.path());
        let mut row = Instance::new("host-only-wait", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.view = crate::session::View::Structured;
        row.status = status;
        row.idle_dormant_since = dormant.then(crate::time::Timestamp::now);
        row.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("host-only-wait-container".into()),
            image: "ubuntu:latest".to_string(),
            container_name: "host-only-wait-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        std::fs::write(
            crate::process::worker_registry::workers_dir()
                .unwrap()
                .join(format!("{}.stop", row.id)),
            br#"{"pid":1,"generation":1,"token":"stop-token"}"#,
        )
        .unwrap();
        let intent_before = crate::process::worker_registry::stop_intent(&row.id)
            .unwrap()
            .expect("the seeded stop intent");

        let (entered, release) = lifecycle::launch_hook_gate::arm(&row.id, stage);
        let restart = tokio::spawn({
            let state = state.clone();
            let id = row.id.clone();
            async move {
                lifecycle::prepare_agent_session(
                    state,
                    id,
                    Ok(None),
                    lifecycle::AgentPreparation::Restart,
                    Some(Arc::new(crate::daemon::RestartSessionBody {
                        tool: Some("hostplug".into()),
                        ..Default::default()
                    })),
                )
                .await
            }
        });
        entered.await.expect("the restart waits at the stage");
        crate::session::config::update_config(|c| {
            c.session.agent_command_override.remove("hostplug");
        })
        .unwrap();
        release.send(()).unwrap();

        let response = restart.await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{label}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "host_only_agent_in_sandbox", "{label}");
        assert!(
            body["message"]
                .as_str()
                .unwrap()
                .contains("Nothing changed"),
            "{label}: {body}"
        );
        assert_eq!(
            crate::process::worker_registry::stop_intent(&row.id)
                .unwrap()
                .as_ref(),
            Some(&intent_before),
            "{label}: the stop was consumed"
        );
        let stored = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap();
        assert_eq!(stored[0].status, status, "{label}");
        assert_eq!(stored[0].idle_dormant_since.is_some(), dormant, "{label}");
        assert_eq!(stored[0].tool, "claude", "{label}");
        drop(home);
    }
}

/// A peer shelves the stored row after the early check, while the restart waits for its locks.
#[cfg(unix)]
async fn shelved_after_the_early_check_gets_the_shelved_refusal(structured: bool) {
    use std::os::unix::fs::PermissionsExt;
    for (shelve, code) in [
        (Instance::archive as fn(&mut Instance), "session_archived"),
        (Instance::trash, "session_trashed"),
    ] {
        let home = crate::session::test_support::isolate_app_dir();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let project = tempfile::tempdir().unwrap();
        crate::session::test_support::install_host_only_agent_plugin();
        // The early check sees an override, so `hostplug` is not host-only yet.
        crate::session::config::update_config(|c| {
            c.session
                .agent_command_override
                .insert("hostplug".into(), "true".into());
        })
        .unwrap();
        let bin = tempfile::tempdir().unwrap();
        for binary in ["docker", "podman", "container"] {
            let script = bin.path().join(binary);
            std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(bin.path());
        let mut row = Instance::new("shelved-locked", project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        if structured {
            row.view = crate::session::View::Structured;
            row.status = Status::Idle;
        } else {
            row.status = Status::Stopped;
        }
        row.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("shelved-locked-container".into()),
            image: "ubuntu:latest".to_string(),
            container_name: "shelved-locked-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let (entered, release) = lifecycle::launch_hook_gate::arm(
            &row.id,
            lifecycle::launch_hook_gate::Stage::BeforeLocks,
        );
        let restart = tokio::spawn({
            let state = state.clone();
            let id = row.id.clone();
            async move {
                lifecycle::prepare_agent_session(
                    state,
                    id,
                    Ok(None),
                    lifecycle::AgentPreparation::Restart,
                    Some(Arc::new(crate::daemon::RestartSessionBody {
                        tool: Some("hostplug".into()),
                        ..Default::default()
                    })),
                )
                .await
            }
        });
        entered.await.expect("the restart waits for its locks");
        let mut shelved = row.clone();
        shelve(&mut shelved);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![shelved]);
        crate::session::config::update_config(|c| {
            c.session.agent_command_override.remove("hostplug");
        })
        .unwrap();
        release.send(()).unwrap();

        let response = restart.await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{code}");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], code, "{body}");
        drop(home);
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_structured_row_shelved_after_the_early_check_gets_the_shelved_refusal() {
    shelved_after_the_early_check_gets_the_shelved_refusal(true).await;
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_terminal_row_shelved_after_the_early_check_gets_the_shelved_refusal() {
    shelved_after_the_early_check_gets_the_shelved_refusal(false).await;
}

/// A restart that replaces the arguments supplies a startup prompt only its launch can
/// deliver. When the pre-launch hook fails the launch never starts, so the replacement is
/// not recorded as delivered: the row keeps the arguments its conversation last ran with and
/// retrying the same body still owes the prompt.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_restart_that_fails_before_its_launch_keeps_a_replaced_command_owed() -> anyhow::Result<()>
{
    let _home = crate::session::test_support::isolate_app_dir();
    let _shell = crate::session::test_support::EnvGuard::set(&[("SHELL", which::which("sh")?)]);
    crate::session::config::update_config(|c| {
        c.host_hooks.before_session = vec!["exit 7".into()];
    })?;
    let project = tempfile::tempdir()?;
    let profile = crate::session::config::effective_profile("");
    let bin = tempfile::tempdir()?;
    let _path = crate::session::test_support::install_login_shell_path_command(
        bin.path(),
        "omp",
        "#!/bin/sh\nexit 0\n",
    );
    let mut row = Instance::new("owed command", project.path().to_str().unwrap());
    row.id = "owed-command".into();
    row.source_profile = profile.clone();
    row.tool = "omp".into();
    row.command = "omp --model haiku".into();
    row.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    for attempt in 1..=2 {
        let body = crate::daemon::RestartSessionBody {
            command_override: Some("omp --model haiku fix-the-parser".into()),
            ..Default::default()
        };
        let response = restart_session(
            State(state.clone()),
            Path(row.id.clone()),
            Ok(Some(Json(body))),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "attempt {attempt}: the failing pre-launch hook fails the launch: {body}"
        );
        assert_eq!(body["error"], "start_failed", "attempt {attempt}: {body}");
        let stored = crate::session::Storage::open_unwatched(&profile)?.load()?;
        let stored = stored.iter().find(|row| row.id == "owed-command").unwrap();
        assert_eq!(
            stored.command, "omp --model haiku",
            "attempt {attempt} recorded a prompt no launch delivered"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_restart_that_fails_before_its_launch_keeps_the_prompt_owed() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _shell = crate::session::test_support::EnvGuard::set(&[("SHELL", which::which("sh")?)]);
    crate::session::config::update_config(|c| {
        c.host_hooks.before_session = vec!["exit 7".into()];
    })?;
    let project = tempfile::tempdir()?;
    let profile = crate::session::config::effective_profile("");
    let bin = tempfile::tempdir()?;
    let _path = crate::session::test_support::install_login_shell_path_command(
        bin.path(),
        "omp",
        "#!/bin/sh\nexit 0\n",
    );
    let mut row = Instance::new("owed prompt", project.path().to_str().unwrap());
    row.id = "owed-prompt".into();
    row.source_profile = profile.clone();
    row.tool = "omp".into();
    row.extra_args = "--model haiku".into();
    row.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    for attempt in 1..=2 {
        let body = crate::daemon::RestartSessionBody {
            extra_args: Some("--model haiku fix-the-parser".into()),
            ..Default::default()
        };
        let response = restart_session(
            State(state.clone()),
            Path(row.id.clone()),
            Ok(Some(Json(body))),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "attempt {attempt}: the failing pre-launch hook fails the launch: {body}"
        );
        assert_eq!(body["error"], "start_failed", "attempt {attempt}: {body}");
        let stored = crate::session::Storage::open_unwatched(&profile)?.load()?;
        let stored = stored.iter().find(|row| row.id == "owed-prompt").unwrap();
        assert_eq!(
            stored.extra_args, "--model haiku",
            "attempt {attempt} recorded a prompt no launch delivered"
        );
    }
    Ok(())
}

/// Only an OMP launch reads a positional word as a turn, so a restart of another agent keeps
/// the arguments it admitted: its option values are not startup prompts, and a launch that
/// never starts must not put the previous setting back.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_failed_restart_of_another_agent_keeps_its_admitted_arguments() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _shell = crate::session::test_support::EnvGuard::set(&[("SHELL", which::which("sh")?)]);
    crate::session::config::update_config(|c| {
        c.host_hooks.before_session = vec!["exit 7".into()];
    })?;
    let project = tempfile::tempdir()?;
    let profile = crate::session::config::effective_profile("");
    let bin = tempfile::tempdir()?;
    let _path = crate::session::test_support::install_login_shell_path_command(
        bin.path(),
        "codex",
        "#!/bin/sh\nexit 0\n",
    );
    let mut row = Instance::new("codex sandbox", project.path().to_str().unwrap());
    row.id = "codex-sandbox".into();
    row.source_profile = profile.clone();
    row.tool = "codex".into();
    row.extra_args = "-s read-only".into();
    row.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let body = crate::daemon::RestartSessionBody {
        extra_args: Some("-s workspace-write".into()),
        ..Default::default()
    };
    let response = restart_session(
        State(state.clone()),
        Path(row.id.clone()),
        Ok(Some(Json(body))),
    )
    .await
    .into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "the failing pre-launch hook fails the launch: {body}"
    );
    assert_eq!(body["error"], "start_failed", "{body}");
    let stored = crate::session::Storage::open_unwatched(&profile)?.load()?;
    let stored = stored.iter().find(|row| row.id == "codex-sandbox").unwrap();
    assert_eq!(
        stored.extra_args, "-s workspace-write",
        "a failed launch put back an option value as if it were an undelivered turn"
    );
    Ok(())
}

/// A restart that replaces the arguments records them before discarding the old sandbox
/// container, so a failed discard also never ran the OMP prompt: the replacement must be put
/// back and a retry of the same body must still owe it.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_restart_whose_container_discard_fails_keeps_the_prompt_owed() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let _home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let bin = tempfile::tempdir()?;
    let calls = bin.path().join("runtime-calls");
    // Removal fails for a reason other than the container being absent, so the restart stops
    // before it launches anything.
    for binary in ["docker", "podman", "container"] {
        let script = bin.path().join(binary);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = rm ]; then echo 'permission denied' >&2; exit 1; fi\n\
                 case \"$*\" in \"image inspect\"*) exit 0;; *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;; esac\n\
                 exit 0\n",
                calls.display()
            ),
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }
    let _path = crate::session::test_support::path_prepended(bin.path());
    let _omp = crate::session::test_support::install_login_shell_path_command(
        bin.path(),
        "omp",
        "#!/bin/sh\nexit 0\n",
    );
    let project = tempfile::tempdir()?;
    let profile = crate::session::config::effective_profile("");
    let mut row = Instance::new("owed discard", project.path().to_str().unwrap());
    row.id = "owed-discard".into();
    row.source_profile = profile.clone();
    row.tool = "omp".into();
    row.extra_args = "--model haiku".into();
    row.status = Status::Stopped;
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "ubuntu:latest".to_string(),
        container_name: "owed-discard".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
    });
    crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let container = crate::containers::DockerContainer::from_session_id(&row.id).name;
    for attempt in 1..=2 {
        let _ = std::fs::remove_file(&calls);
        let body = crate::daemon::RestartSessionBody {
            extra_args: Some("--model haiku fix-the-parser".into()),
            discard_sandbox_container: true,
            ..Default::default()
        };
        let response = restart_session(
            State(state.clone()),
            Path(row.id.clone()),
            Ok(Some(Json(body))),
        )
        .await
        .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "attempt {attempt}: the failed discard fails the restart: {body}"
        );
        assert_eq!(body["error"], "start_failed", "attempt {attempt}: {body}");
        let log = std::fs::read_to_string(&calls).unwrap_or_default();
        assert!(
            log.lines()
                .any(|line| line.starts_with("rm ") && line.ends_with(&container)),
            "attempt {attempt}: the restart reached the failing container discard: {log}"
        );
        let stored = crate::session::Storage::open_unwatched(&profile)?.load()?;
        let stored = stored.iter().find(|row| row.id == "owed-discard").unwrap();
        assert_eq!(
            stored.extra_args, "--model haiku",
            "attempt {attempt} recorded a prompt no launch delivered"
        );
    }
    Ok(())
}

/// A cross-profile restart records the replacement as it moves the row, before it takes the
/// destination's lifecycle lock. A launch that stops there delivered no turn, so the
/// destination row must keep the arguments its conversation last ran with.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_restart_whose_destination_lock_fails_keeps_the_prompt_owed() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _shell = crate::session::test_support::EnvGuard::set(&[("SHELL", which::which("sh")?)]);
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    // Before the second profile exists: creating one makes it the default profile.
    let profile = crate::session::config::effective_profile("");
    crate::session::create_profile("destination")?;
    crate::server::test_support::seed_instances_on_disk_for_test("destination", Vec::new());
    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    let _path = crate::session::test_support::install_login_shell_path_command(
        bin.path(),
        "omp",
        "#!/bin/sh\nexit 0\n",
    );
    let mut row = Instance::new("owed move", project.path().to_str().unwrap());
    row.id = "owed-move".into();
    row.source_profile = profile.clone();
    row.tool = "omp".into();
    row.extra_args = "--model haiku".into();
    row.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test(&profile, vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    // A directory where the destination's lifecycle lock belongs makes opening it fail, so
    // the restart stops after the move and before anything could deliver the turn.
    let blocked = crate::session::get_profile_dir_path("destination")?
        .join(".instance-lifecycle-owed-move.lock");
    std::fs::create_dir(&blocked)?;

    let body = crate::daemon::RestartSessionBody {
        profile: Some("destination".into()),
        extra_args: Some("--model haiku fix-the-parser".into()),
        ..Default::default()
    };
    let response = restart_session(
        State(state.clone()),
        Path(row.id.clone()),
        Ok(Some(Json(body))),
    )
    .await
    .into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "the blocked destination lock fails the restart: {body}"
    );
    let stored = crate::session::Storage::open_unwatched("destination")?.load()?;
    let stored = stored
        .iter()
        .find(|row| row.id == "owed-move")
        .expect("the restart moved the row");
    assert_eq!(
        stored.extra_args, "--model haiku",
        "the restart recorded a prompt no launch delivered"
    );
    Ok(())
}

async fn surfaces_body(
    state: &std::sync::Arc<AppState>,
    id: String,
) -> (StatusCode, serde_json::Value) {
    let response = session_surfaces(State(state.clone()), Path(id))
        .await
        .into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (status, value)
}

#[tokio::test]
#[serial_test::serial]
async fn surfaces_follow_the_runtime_and_refuse_an_unknown_id() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut pane = Instance::new("surfaces pane", "/tmp");
    pane.source_profile = "default".into();
    let mut worker = Instance::new("surfaces worker", "/tmp");
    worker.view = crate::session::View::Structured;
    worker.source_profile = "default".into();
    let state =
        crate::server::test_support::build_test_app_state(vec![pane.clone(), worker.clone()]);

    let (status, body) = surfaces_body(&state, pane.id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runtime"], "pane", "{body}");
    assert_eq!(body["terminal"]["keys"], true, "{body}");
    // No integration in this fixture owns replies, so the pane offers none.
    assert_eq!(body["structured"]["approvals"], "none", "{body}");
    assert_eq!(body["structured"]["transcript"], "none", "{body}");

    let (status, body) = surfaces_body(&state, worker.id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runtime"], "worker", "{body}");
    assert_eq!(body["terminal"], serde_json::Value::Null, "{body}");
    assert_eq!(body["structured"]["approvals"], "control", "{body}");

    let (status, _) = surfaces_body(&state, "missing".into()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn stop_session_if_highest_seq_and_initiator() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = Instance::new("stop-if-6765", "/tmp/stop-if-6765");
    inst.view = crate::session::View::Structured;
    inst.status = Status::Idle;
    inst.source_profile = "stop-if-6765".into();
    let id = inst.id.clone();
    let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
    let storage = Storage::new("stop-if-6765", state.file_watch.clone()).expect("storage");
    storage
        .update(|rows, _| {
            rows.push(inst);
            Ok(())
        })
        .expect("seed committed row");
    *state.canonical_metadata.write().await =
        crate::server::reload::load_all_profiles(&state.file_watch)
            .expect("load profiles")
            .metadata;
    state
        .runtime
        .publish(&state)
        .await
        .expect("publish runtime");
    // Seed two events so highest_seq == 2.
    state
        .acp_event_store
        .record(&id, 1, &crate::acp::state::test_support::prompt("hello"))
        .expect("record 1");
    state
        .acp_event_store
        .record(
            &id,
            2,
            &crate::acp::Event::Stopped {
                reason: "prompt_complete".into(),
                initiator: None,
            },
        )
        .expect("record 2");
    state
        .acp_supervisor
        .hydrate_seqs(state.acp_event_store.all_session_seqs());

    // 1. Both if_turn_seq and if_highest_seq -> 400 invalid_body.
    let resp = stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::from_static(br#"{"if_turn_seq":1,"if_highest_seq":2}"#),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 2. Empty initiator -> 400 invalid_body.
    let resp = stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::from_static(br#"{"initiator":"   "}"#),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // 3. Stale if_highest_seq -> 409 stale_target, session unchanged.
    let resp = stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::from_static(br#"{"if_highest_seq":1}"#),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read stale body");
    let json: serde_json::Value = serde_json::from_slice(&body).expect("parse stale json");
    assert_eq!(json["error"], "stale_target");
    assert_eq!(json["highest_seq"], 2);

    // A seq allocated but not persisted must also refuse the stop.
    state.acp_supervisor.hydrate_seqs([(id.clone(), 3)]);
    let resp = stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::from_static(br#"{"if_highest_seq":2}"#),
    )
    .await
    .into_response();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(storage.load().unwrap()[0].status, Status::Idle);
    state.acp_supervisor.hydrate_seqs([(id.clone(), 2)]);
    state
        .acp_supervisor
        .test_install_attached_without_runner(&id)
        .await;

    // Matching if_highest_seq + initiator -> 200 with outcome.stopped_at_seq == 2.
    let resp = stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::from_static(br#"{"if_highest_seq":2,"initiator":"cos-reaper"}"#),
    )
    .await
    .into_response();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read ok body");
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected status {status}: {}",
        String::from_utf8_lossy(&body)
    );
    let json: serde_json::Value = serde_json::from_slice(&body).expect("parse ok json");
    assert_eq!(json["outcome"]["stopped_at_seq"], 2);

    let events = state.acp_event_store.replay_from(&id, 2);
    assert!(
        events.iter().any(|(_, event)| {
            matches!(event, crate::acp::Event::Stopped { reason, initiator }
            if reason == "user_stopped" && initiator.as_deref() == Some("cos-reaper"))
        }),
        "{events:?}"
    );
}
