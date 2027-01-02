use super::*;
use crate::server::test_support::run_with_large_stack;

mod mcp_trust_tests;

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
async fn permanent_delete_reaps_a_refused_owned_constructor_before_removing_its_scratch() {
    use crate::acp::runner_lifecycle::ProcessControl as _;
    use crate::acp::supervisor::test_support::{refused_owned_constructor, ObservedProcessControl};
    use futures_util::FutureExt as _;
    for stop_before_drop in [false, true] {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let mut row = Instance::new("refused owned constructor", "");
        let scratch = crate::session::scratch::provision_scratch_dir(&row.id).unwrap();
        std::fs::write(scratch.join("retained-until-stop"), b"original scratch").unwrap();
        row.project_path = scratch.to_str().unwrap().into();
        row.scratch = true;
        row.runtime = crate::session::View::Structured;
        row.source_profile = "default".into();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let control = std::sync::Arc::new(ObservedProcessControl::default());
        let state = crate::server::test_support::build_test_app_state_impl(
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            None,
            false,
            |_| {},
            |supervisor| supervisor.with_process_control(control.clone()),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let (reservation, mut runner) =
            refused_owned_constructor(&state.acp_supervisor, &row).await;
        let lease = reservation.lease().clone();
        let retirement = state.acp_supervisor.capture_retirement(&row.id).unwrap();
        assert_eq!(retirement.identity, Some(runner.identity));
        assert_eq!(retirement.lease.as_ref(), Some(&lease));
        let original_wait = lease.test_child_wait_completed();
        let journal_path = crate::session::get_app_dir()
            .unwrap()
            .join(crate::session::purge_owners::FILE_NAME);
        let pending_owner = || {
            let journal: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
            journal["owners"]
                .as_array()
                .unwrap()
                .iter()
                .find(|owner| owner["session_id"] == row.id)
                .cloned()
        };
        let mut reservation = Some(reservation);
        let mut deleting = None;
        let checked = std::panic::AssertUnwindSafe(async {
            assert!(!lease.constructor_finished());
            assert!(!lease.original_constructor_completed());
            assert_eq!(*original_wait.borrow(), None);
            assert_eq!(
                crate::process::process_birth_identity(runner.identity.pid)
                    .unwrap()
                    .map(|birth| crate::process::process_birth_fingerprint(&birth)),
                runner.identity.birth_fingerprint,
                "the held refusal still belongs to the exact born original"
            );
            assert!(
                lease
                    .retirement()
                    .establishment_projection()
                    .is_some_and(|projection| projection.receipt_snapshot().is_none()),
                "incompatible Hello must never manufacture a Native receipt"
            );
            assert!(control.is_alive(runner.identity));
            assert!(
                control.signals().is_empty(),
                "admission refusal is not physical loss"
            );
            assert!(scratch.join("retained-until-stop").exists());
            if !stop_before_drop {
                drop(reservation.take());
                assert!(lease.constructor_finished());
                assert!(control.is_alive(runner.identity));
                assert!(
                    control.signals().is_empty(),
                    "producer completion is not actor retirement"
                );
            }
            let deleting_state = state.clone();
            let deleting_id = row.id.clone();
            deleting = Some(tokio::spawn(async move {
                super::delete::delete_session(
                    State(deleting_state),
                    Path(deleting_id),
                    Some(Json(DeleteSessionBody {
                        force_delete: true,
                        ..Default::default()
                    })),
                )
                .await
                .into_response()
            }));
            if stop_before_drop {
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    lease.cancellation().cancelled(),
                )
                .await
                .expect("permanent deletion requests Stop from the original constructor");
                assert!(!lease.constructor_finished());
                assert!(!lease.original_constructor_completed());
                assert_eq!(*original_wait.borrow(), None);
                assert!(control.is_alive(runner.identity));
                assert!(control.signals().is_empty());
                let record = crate::process::worker_registry::load_strict(&row.id)
                    .unwrap()
                    .expect("pending producer retains its original registry route");
                assert!(runner.identity.owns_record(&record));
                assert!(scratch.join("retained-until-stop").exists());
                let owner = pending_owner().expect("committed purge retains durable owner debt");
                assert!(matches!(
                    serde_json::from_value::<crate::session::purge_owners::RunnerCapture>(
                        owner["runner"].clone()
                    )
                    .unwrap(),
                    crate::session::purge_owners::RunnerCapture::Captured {
                        pid,
                        generation,
                        birth_fingerprint,
                        ..
                    } if pid == runner.identity.pid
                        && generation == runner.identity.generation
                        && birth_fingerprint == runner.identity.birth_fingerprint
                ));
                assert!(matches!(
                    state.acp_supervisor.acknowledge_retirement(&retirement),
                    Err(crate::acp::supervisor::SupervisorError::TeardownPending(_))
                ));
                assert!(matches!(
                    state.acp_supervisor.forget_session(&row.id),
                    Err(crate::acp::supervisor::SupervisorError::TeardownPending(_))
                ));
                assert!(
                    !deleting.as_ref().unwrap().is_finished(),
                    "Stop cannot acknowledge before the producer's Drop"
                );
                drop(reservation.take());
            }
            let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                runner.wait_for_constructor(&lease).await;
                deleting.as_mut().unwrap().await
            })
            .await
            .expect("the exact retired constructor must not strand permanent deletion");
            drop(deleting.take());
            let response = response.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["status"], "deleted", "{body}");
            assert_eq!(body["cleanup_errors"], serde_json::json!([]), "{body}");
            assert!(!control.is_alive(runner.identity));
            assert_eq!(*original_wait.borrow(), Some(true));
            assert!(lease.original_constructor_completed());
            assert_ne!(
                crate::process::process_birth_identity(runner.identity.pid)
                    .unwrap()
                    .map(|birth| crate::process::process_birth_fingerprint(&birth)),
                runner.identity.birth_fingerprint,
                "the original child was reaped, not replaced by an absent registry route"
            );
            assert!(
                pending_owner().is_none(),
                "successful purge settles durable owner debt"
            );
            assert!(!control.signals().is_empty());
            assert!(control
                .signals()
                .iter()
                .all(|(identity, _)| *identity == runner.identity));
            assert!(crate::process::worker_registry::load(&row.id)
                .unwrap()
                .is_none());
            assert!(!state.acp_supervisor.is_owned(&row.id).await);
            assert!(!scratch.exists());
            assert!(state
                .instances
                .read()
                .await
                .iter()
                .all(|current| current.id != row.id));
            let stored = crate::session::Storage::open_reference("default")
                .unwrap()
                .load_complete_with_groups()
                .unwrap()
                .0;
            assert!(stored.iter().all(|current| current.id != row.id));
        })
        .catch_unwind()
        .await;
        drop(reservation.take());
        if checked.is_err() {
            runner.cleanup_constructor(&lease).await;
            if let Some(task) = deleting.take() {
                _ = task.await;
            }
        }
        state.shutdown.cancel();
        if let Err(panic) = checked {
            std::panic::resume_unwind(panic);
        }
    }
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
        row.runtime = crate::session::View::Structured;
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
        state.acp_event_store.record(
            &row.id,
            17,
            &sentinel,
            &crate::acp::event_sender::EventMetadata::history(),
        )?;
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
            state.acp_event_store.highest_seq(&row.id).unwrap(),
            17,
            "original purge erased replacement event counter"
        );
        assert!(state.acp_event_store.replay_from(&row.id, 0).expect("read retained events").iter().any(|stored| {
                    matches!(stored.event.as_ref(), crate::acp::Event::Stopped { reason, .. } if reason == "replacement transcript sentinel")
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
        row.runtime = crate::session::View::Structured;
        row.source_profile = "default".into();
        row.acp_session_id = Some("native-purge-admission".into());
        row.resume_intent = crate::session::ResumeIntent::Use("native-purge-admission".into());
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
        committed = committed.complete_retirement(retirement.clone()).await?;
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
    for (row, raw, tool, expected, error) in [
        (
            Some("missing-parent"),
            None,
            "claude",
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            Some(id.as_str()),
            None,
            "codex",
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            Some(id.as_str()),
            Some("parent-id"),
            "codex",
            StatusCode::BAD_REQUEST,
            Some("invalid_request"),
        ),
        (
            None,
            Some("../escape"),
            "codex",
            StatusCode::BAD_REQUEST,
            Some("fork_invalid"),
        ),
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
        if let Some(error) = error {
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            let json: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(json["error"], error);
        }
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
async fn auxiliary_ensure_returns_the_pane_it_prepared() -> anyhow::Result<()> {
    use axum::body::to_bytes;
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    crate::session::config::update_config(|config| {
        config.tools.insert(
            "proof".into(),
            crate::session::config::ToolSessionConfig {
                command: "exec cat".into(),
                ..Default::default()
            },
        );
    })?;
    let mut row = Instance::new("aux prepared pane", "/tmp");
    row.source_profile = "default".into();
    let id = row.id.clone();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let ensure = async |tool: bool, only_if_running: bool| {
        if tool {
            ensure_tool(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(crate::daemon::EnsureToolBody {
                    tool_name: "proof".into(),
                    size: None,
                    adoption: None,
                    only_if_running,
                })),
            )
            .await
            .into_response()
        } else {
            ensure_terminal(
                State(state.clone()),
                Path(id.clone()),
                axum::extract::Query(crate::server::live_ws::TerminalIndexQuery { index: 0 }),
                Ok(Some(Json(crate::daemon::StartSessionBody {
                    size: None,
                    only_if_running,
                }))),
            )
            .await
            .into_response()
        }
    };
    for tool in [false, true] {
        let refused = ensure(tool, true).await;
        assert_eq!(
            refused.headers()[crate::daemon::ERROR_CODE_HEADER],
            "session_not_running"
        );
        let response = ensure(tool, false).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 16_384).await?;
        assert!(status.is_success(), "{tool}: {status} {body:?}");
        let prepared: crate::daemon::TerminalTarget = serde_json::from_slice(&body)?;
        let _owned = crate::tmux::test_helpers::TmuxTestSession::from_name(&prepared.tmux_session);
        assert!(
            matches!(
                prepared.status,
                crate::daemon::TerminalTargetStatus::Created
            ),
            "the refusal started it"
        );
        let body = to_bytes(ensure(tool, true).await.into_body(), 16_384).await?;
        let guarded: crate::daemon::TerminalTarget = serde_json::from_slice(&body)?;
        assert_eq!(guarded.input_pane, prepared.input_pane);
        let receipt = prepared
            .input_pane
            .expect("auxiliary Ensure must return its proof");
        let session = crate::tmux::Session::from_name(&prepared.tmux_session);
        assert_eq!(
            session.observe_input_pane(&receipt.identity.pane_id)?,
            receipt
        );

        // The pane ends between the running check and its receipt.
        session.kill()?;
        for only_if_running in [true, false] {
            let worker_state = state.clone();
            let mut row = state.instances.read().await[0].clone();
            let name = prepared.tmux_session.clone();
            let target = if tool {
                crate::session::AuxiliaryTarget::Tool {
                    tool_name: "proof".into(),
                }
            } else {
                crate::session::AuxiliaryTarget::Host { index: 0 }
            };
            let receipt = tokio::task::spawn_blocking(move || {
                let native = crate::server::session_store::NativeSessionStore::open(
                    worker_state,
                    "default",
                    None,
                )?;
                crate::server::pane::auxiliary_receipt(
                    &native,
                    &mut row,
                    target,
                    &name,
                    only_if_running,
                )
            });
            let error = receipt.await?.unwrap_err();
            assert_eq!(
                error.is::<crate::session::PaneNotRunning>(),
                only_if_running,
                "{error:#}"
            );
        }
    }
    Ok(())
}

/// The refusal comes before the container, which this row doesn't have.
#[tokio::test]
#[serial_test::serial]
async fn only_if_running_starts_no_container_for_its_terminal() {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return;
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = make_test_instance();
    row.source_profile = "default".into();
    row.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "ubuntu:latest".to_string(),
        container_name: "aoe-7528-never-started".to_string(),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
        container_runtime: None,
    });
    let id = row.id.clone();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row]);
    let response = ensure_container_terminal(
        State(state),
        Path(id),
        axum::extract::Query(crate::server::live_ws::TerminalIndexQuery { index: 0 }),
        Ok(Some(Json(crate::daemon::StartSessionBody {
            size: None,
            only_if_running: true,
        }))),
    )
    .await
    .into_response();
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        "session_not_running"
    );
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
                only_if_running: false,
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
        row.runtime = crate::session::View::Terminal;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        let storage = Storage::new("receipt", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        let name = crate::server::pane::respawn_paired_if_dead(&state, &id, &row, 0)
            .await?
            .name;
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
    row.runtime = crate::session::View::Terminal;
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
    let name = crate::server::pane::respawn_paired_if_dead(&state, &id, &row, 0)
        .await?
        .name;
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
            let name = crate::server::pane::respawn_paired_if_dead(&state, &id, &row, 0)
                .await?
                .name;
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
            HeaderMap::new(),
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
    row.runtime = crate::session::View::Terminal;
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
        rows[0].runtime = crate::session::View::Structured;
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
        rows[0].runtime = crate::session::View::Terminal;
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
async fn failed_probe_refuses_terminal_revival_without_replacing_history() -> anyhow::Result<()> {
    use crate::session::ManagedResumeCause;

    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("failed probe", home.path().to_str().unwrap());
    row.runtime = crate::session::View::Terminal;
    row.status = Status::Stopped;
    row.source_profile = "receipt".into();
    row.tool = "claude".into();
    row.command = "sleep 60".into();
    let binding = qualified_parent_binding();
    row.agent_session_id = Some(binding.session_id.clone());
    row.resume_probe_failed_sid = Some(binding.session_id.clone());
    row.agent_session_binding = Some(binding);
    let id = row.id.clone();
    let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
        crate::tmux::Session::generate_name(&id, &row.title),
    );
    let (state, storage) = terminal_start_fixture(row.clone()).await?;
    let before = std::fs::read(storage.sessions_path())?;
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
    let ensure = ensure_session(State(state.clone()), Path(id.clone()), Ok(None))
        .await
        .into_response();
    let send = send_message(
        State(state.clone()),
        Path(id.clone()),
        Ok(Json(send::SendMessageRequest {
            message: "do not replay".into(),
            revive: true,
            recovery_expected: None,
        })),
    )
    .await
    .into_response();
    let start = start_session(
        State(state.clone()),
        Path(id.clone()),
        headers.clone(),
        None,
        Ok(Some(Json(crate::daemon::StartSessionRequest {
            expected_terminal_profile: Some(row.source_profile.clone()),
            ..Default::default()
        }))),
    )
    .await
    .into_response();
    let restart = restart_session(
        State(state.clone()),
        Path(id.clone()),
        headers,
        Ok(Some(Json(crate::daemon::RestartSessionBody {
            expected_terminal_profile: Some(row.source_profile.clone()),
            ..Default::default()
        }))),
    )
    .await
    .into_response();
    let recovery = lifecycle::recovery_restart(state, id.clone(), row.lifecycle_generation).await;

    for (name, response) in [
        ("ensure", ensure),
        ("send", send),
        ("start", start),
        ("restart", restart),
        ("startup recovery", recovery),
    ] {
        assert_terminal_resume_refusal(response, ManagedResumeCause::PreviousProbeFailed, name)
            .await;
    }
    assert!(crate::tmux::unique_agent_session_name(&id)?.is_none());
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn terminal_ensure_and_recovery_refuse_automatic_resume_opt_out() -> anyhow::Result<()> {
    use crate::session::ManagedResumeCause;

    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("opted out", home.path().to_str().unwrap());
    row.runtime = crate::session::View::Terminal;
    row.status = Status::Stopped;
    row.source_profile = "receipt".into();
    row.tool = "claude".into();
    row.command = "sleep 60".into();
    let binding = qualified_parent_binding();
    row.agent_session_id = Some(binding.session_id.clone());
    row.agent_session_binding = Some(binding);
    let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
        crate::tmux::Session::generate_name(&row.id, &row.title),
    );
    let (state, storage) = terminal_start_fixture(row.clone()).await?;
    crate::session::config::profile_config::update_profile_config(&row.source_profile, |config| {
        config.overrides.insert(
            "session".into(),
            serde_json::json!({ "auto_resume_on_restart": false }),
        );
        Ok(())
    })?;
    let before = std::fs::read(storage.sessions_path())?;
    let ensure = ensure_session(State(state.clone()), Path(row.id.clone()), Ok(None))
        .await
        .into_response();
    assert_terminal_resume_refusal(
        ensure,
        ManagedResumeCause::AutomaticResumeDisabled,
        "ensure",
    )
    .await;
    let recovery =
        lifecycle::recovery_restart(state, row.id.clone(), row.lifecycle_generation).await;
    assert_terminal_resume_refusal(
        recovery,
        ManagedResumeCause::AutomaticResumeDisabled,
        "startup recovery",
    )
    .await;
    assert!(crate::tmux::unique_agent_session_name(&row.id)?.is_none());
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    Ok(())
}

async fn assert_terminal_resume_refusal(
    response: axum::response::Response,
    cause: crate::session::ManagedResumeCause,
    context: &str,
) {
    let response = assert_response_status(response, StatusCode::CONFLICT, context).await;
    assert_eq!(
        crate::daemon::ApiErrorCode::from_headers(response.status(), response.headers(), false),
        Some(crate::daemon::ApiErrorCode::ManagedResumeRefused(cause)),
        "{context}"
    );
    assert!(!response
        .headers()
        .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
    let body = start_response_json(response).await;
    assert_eq!(body["error"], "managed_resume_refused");
    assert!(body.get("sent").is_none());
    assert!(body.get("outcome").is_none());
    assert!(body.get("resume_outcome").is_none());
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
        assert_eq!(
            response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER],
            headers[crate::daemon::RUNTIME_EPOCH_HEADER],
        );
        assert!(response
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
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
    for (view, expected, request_epoch, code, status) in [
        (
            crate::session::View::Terminal,
            "previous-profile",
            Some("current"),
            "stale_target",
            StatusCode::CONFLICT,
        ),
        (
            crate::session::View::Structured,
            "receipt",
            Some("current"),
            "surface_unavailable",
            StatusCode::BAD_REQUEST,
        ),
        (
            crate::session::View::Terminal,
            "receipt",
            Some("old-epoch"),
            "runtime_epoch_mismatch",
            StatusCode::CONFLICT,
        ),
        (
            crate::session::View::Terminal,
            "receipt",
            None,
            "runtime_epoch_mismatch",
            StatusCode::CONFLICT,
        ),
    ] {
        let mut row = Instance::new("selected before change", home.path().to_str().unwrap());
        row.source_profile = "receipt".into();
        row.status = Status::Stopped;
        row.runtime = view;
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
        assert_eq!(response.status(), status);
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
    assert!(crate::tmux::tmux_command()
        .args(["set-option", "-t", pane.name(), "@aoe_kind", "agent"])
        .status()?
        .success());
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
        "restored_shell_collision"
    );
    let body = start_response_json(response).await;
    assert!(body.to_string().contains("Restart"), "{body}");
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
        "restored_shell_collision"
    );
    let body = start_response_json(response).await;
    assert!(body.to_string().contains("Restart"), "{body}");
    assert_eq!(pane_field(&pane_id, "#{pane_id}:#{pane_pid}"), identity);
    drop(no_write);
    let saved = storage.load()?.remove(0);
    assert_eq!(saved.lifecycle_generation, generation);
    assert!(saved.lifecycle_reservation.is_none());
    Ok(())
}

mod restored_shell_recovery {
    use super::*;
    use crate::session::{test_support::AppDirGuard, ResumeAttemptPolicy};
    use crate::tmux::test_helpers::{
        only_pane_id, pane_field, settle_server, wait_for_pane_shell, TmuxTestSession,
    };
    use anyhow::Context;

    fn tmux(args: &[&str]) -> anyhow::Result<String> {
        let output = crate::tmux::tmux_command().args(args).output()?;
        anyhow::ensure!(output.status.success(), "{args:?}: {output:?}");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    struct Fixture {
        state: Arc<AppState>,
        storage: Storage,
        row: Instance,
        pane: String,
        target: TmuxTestSession,
        home: AppDirGuard,
    }

    fn session_row(home: &std::path::Path) -> Instance {
        let mut row = Instance::new("restored shell", home.to_str().unwrap());
        row.runtime = crate::session::View::Terminal;
        row.source_profile = "receipt".into();
        row.tool = "omp".into();
        row.command = "omp".into();
        row.status = Status::Running;
        let binding = qualified_parent_binding();
        row.agent_session_id = Some(binding.session_id.clone());
        row.agent_session_binding = Some(binding);
        row.queued_prompts.push(crate::daemon::QueuedPromptEntry {
            id: "synthetic-queue".into(),
            seq: 1,
            text: "do not send".into(),
            attachments: Vec::new(),
            created_at: "2026-01-01T00:00:00Z".into(),
            origin_device: None,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        });
        row
    }

    impl Fixture {
        async fn new() -> anyhow::Result<Option<Self>> {
            Self::with_default_command("").await
        }

        async fn with_default_command(command: &str) -> anyhow::Result<Option<Self>> {
            if !crate::tmux::is_tmux_available() {
                crate::test_require::skip_or_fail("tmux not available");
                return Ok(None);
            }
            let home = crate::session::test_support::isolate_app_dir();
            let mut row = session_row(home.path());
            let target = TmuxTestSession::from_name(crate::tmux::Session::generate_name(
                &row.id, &row.title,
            ));
            let name = target.name();
            row.title = "Renamed after shell restoration".into();
            settle_server();
            tmux(&["new-session", "-d", "-s", name])?;
            let original = only_pane_id(name);
            tmux(&["set-option", "-t", name, "default-shell", "/bin/sh"])?;
            tmux(&["set-option", "-t", name, "default-command", command])?;
            // Respawn reuses the shell recorded when tmux created the pane.
            let pane = tmux(&[
                "new-window",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                &format!("={name}:"),
            ])?;
            tmux(&["kill-pane", "-t", &original])?;
            tmux(&["set-window-option", "-t", &pane, "pane-base-index", "1"])?;
            wait_for_pane_shell(&pane);
            assert_eq!(pane_field(&pane, "#{pane_index}"), "1");
            if !crate::tmux::tmux_shell_move_version_supported(&pane_field(&pane, "#{version}")) {
                assert!(crate::tmux::utils::RestoredShell::observe(name)?.is_none());
                return Ok(None);
            }
            let (state, storage) = terminal_start_fixture(row.clone()).await?;
            Ok(Some(Self {
                state,
                storage,
                row,
                pane,
                target,
                home,
            }))
        }

        fn identity(&self) -> String {
            pane_field(&self.pane, "#{session_id}|#{pane_id}|#{pane_pid}")
        }

        async fn observe(&self) -> anyhow::Result<crate::tmux::utils::RestoredShell> {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(shell) =
                        crate::tmux::utils::RestoredShell::observe(self.target.name())?
                    {
                        return anyhow::Ok(shell);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .with_context(|| {
                format!(
                    "shell not ready for observation: {:?}",
                    tmux(&["capture-pane", "-pt", &self.pane])
                )
            })?
        }

        async fn refuse_ensure(&self, code: &str) {
            self.refuse_ensure_with(Default::default(), code).await;
        }

        async fn refuse_ensure_with(&self, body: crate::daemon::StartSessionBody, code: &str) {
            let response = ensure_session(
                State(self.state.clone()),
                Path(self.row.id.clone()),
                Ok(Some(Json(body))),
            )
            .await
            .into_response();
            let response = assert_response_status(
                response,
                StatusCode::CONFLICT,
                "ensure with restored shell",
            )
            .await;
            assert_eq!(response.headers()[crate::daemon::ERROR_CODE_HEADER], code);
            if code == "restored_shell_collision" {
                let body = start_response_json(response).await;
                assert!(body.to_string().contains("Restart"), "{body}");
            }
        }

        fn send_command(&self, command: &str) -> anyhow::Result<()> {
            tmux(&["send-keys", "-t", &self.pane, "-l", command])?;
            tmux(&["send-keys", "-t", &self.pane, "Enter"])?;
            Ok(())
        }

        async fn background_child(&self) -> anyhow::Result<nix::unistd::Pid> {
            let ack = self.home.path().join("restored-shell-child");
            let start = format!(
                "set -m; sleep 60 </dev/null >/dev/null 2>&1 & eval 'printf \"%s\\n\" \"$!\"' > {}",
                shell_words::quote(ack.to_str().context("fixture path must be UTF-8")?)
            );
            self.send_command(&start)?;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(pid) = std::fs::read_to_string(&ack)
                        .ok()
                        .and_then(|value| value.trim().parse::<i32>().ok())
                        .filter(|pid| *pid > 0)
                    {
                        return nix::unistd::Pid::from_raw(pid);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .with_context(|| {
                format!(
                    "shell did not acknowledge a background child: {:?}",
                    tmux(&["capture-pane", "-pt", &self.pane])
                )
            })
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn moves_renamed_row_shell_only_to_a_free_destination() -> anyhow::Result<()> {
        let Some(fixture) = Fixture::with_default_command("exec /bin/sh -i").await? else {
            return Ok(());
        };
        assert!(!pane_field(&fixture.pane, "#{pane_start_command}").is_empty());
        let identity = fixture.identity();
        let pid = pane_field(&fixture.pane, "#{pane_pid}").parse::<i32>()?;
        let child = fixture.background_child().await?;
        assert_ne!(nix::unistd::getpgid(Some(child))?.as_raw(), pid);
        assert_eq!(nix::unistd::getsid(Some(child))?.as_raw(), pid);
        let before = std::fs::read(fixture.storage.sessions_path())?;
        let captured = fixture.observe().await?;
        let destination = captured.destination();

        for shell in [true, false] {
            let mut args = vec!["new-session", "-d", "-s", &destination];
            if !shell {
                args.extend(["sleep", "60"]);
            }
            tmux(&args)?;
            let foreign_pane = only_pane_id(&destination);
            let foreign = TmuxTestSession::from_name(pane_field(&foreign_pane, "#{session_id}"));
            if shell {
                wait_for_pane_shell(&foreign_pane);
            }
            let foreign_pid = pane_field(&foreign_pane, "#{pane_pid}");
            fixture.refuse_ensure("restored_shell_collision").await;
            assert_eq!(pane_field(&foreign_pane, "#{pane_pid}"), foreign_pid);
            assert_eq!(pane_field(&foreign_pane, "#{session_name}"), destination);
            drop(foreign);
        }
        assert_eq!(fixture.identity(), identity);
        assert_eq!(
            pane_field(&fixture.pane, "#{session_name}"),
            fixture.target.name()
        );

        let neighbor_name = format!("{destination}-other");
        tmux(&["new-session", "-d", "-s", &neighbor_name])?;
        let neighbor_pane = only_pane_id(&neighbor_name);
        let _neighbor = TmuxTestSession::from_name(pane_field(&neighbor_pane, "#{session_id}"));
        let _aside = TmuxTestSession::from_name(pane_field(&fixture.pane, "#{session_id}"));
        let mut configured = fixture.row.clone();
        configured.command = "OMP_PROFILE=fixture omp".into();
        assert!(ensure::move_restored_shell_aside(
            &configured,
            &fixture.state,
            captured.observation(),
            ResumeAttemptPolicy::Automatic,
        )?);
        assert_eq!(pane_field(&fixture.pane, "#{session_name}"), destination);
        assert_eq!(fixture.identity(), identity);
        assert_eq!(nix::unistd::getsid(Some(child))?.as_raw(), pid);
        fixture.send_command(&format!("kill {child}; wait {child}"))?;
        assert_eq!(only_pane_id(&neighbor_name), neighbor_pane);
        assert!(crate::tmux::unique_agent_session_name(&fixture.row.id)?.is_none());
        assert_eq!(std::fs::read(fixture.storage.sessions_path())?, before);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_resume_refusal_does_not_move_a_restored_shell() -> anyhow::Result<()> {
        let Some(fixture) = Fixture::new().await? else {
            return Ok(());
        };
        fixture.storage.update(|rows, _| {
            rows[0].resume_probe_failed_sid = rows[0].agent_session_id.clone();
            Ok(())
        })?;
        let before = std::fs::read(fixture.storage.sessions_path())?;
        let identity = fixture.identity();
        fixture.refuse_ensure("managed_resume_refused").await;
        assert_eq!(fixture.identity(), identity);
        assert_eq!(
            pane_field(&fixture.pane, "#{session_name}"),
            fixture.target.name()
        );
        assert_eq!(std::fs::read(fixture.storage.sessions_path())?, before);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn only_if_running_leaves_a_restored_shell_and_a_gone_agent_alone() -> anyhow::Result<()>
    {
        let Some(fixture) = Fixture::new().await? else {
            return Ok(());
        };
        let before = std::fs::read(fixture.storage.sessions_path())?;
        let shell = fixture.identity();
        for gone in [false, true] {
            if gone {
                tmux(&["kill-session", "-t", fixture.target.name()])?;
            }
            let body = crate::daemon::StartSessionBody {
                only_if_running: true,
                ..Default::default()
            };
            fixture
                .refuse_ensure_with(body, "session_not_running")
                .await;
            let name = crate::tmux::unique_agent_session_name(&fixture.row.id)?;
            assert_eq!(name.is_none(), gone);
            if !gone {
                assert_eq!(fixture.identity(), shell);
            }
            assert_eq!(std::fs::read(fixture.storage.sessions_path())?, before);
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn refuses_stale_shell_ambiguous_rows_and_contention() -> anyhow::Result<()> {
        let Some(fixture) = Fixture::new().await? else {
            return Ok(());
        };
        let captured = fixture.observe().await?;
        let original = fixture.identity();
        tmux(&["respawn-pane", "-k", "-t", &fixture.pane])?;
        wait_for_pane_shell(&fixture.pane);
        let replacement = fixture.identity();
        assert_ne!(replacement, original);
        fixture.observe().await?;
        assert!(captured
            .move_aside(fixture.target.name(), &captured.destination())
            .unwrap_err()
            .is::<crate::tmux::InputTargetChanged>());
        let mut peer = fixture.row.clone();
        peer.id = format!("{}-other-row", crate::util::truncate_id(&fixture.row.id, 8));
        fixture.storage.update(|rows, _| {
            rows.push(peer.clone());
            Ok(())
        })?;
        fixture.refuse_ensure("restored_shell_collision").await;
        fixture.storage.update(|rows, _| {
            rows.retain(|row| row.id != peer.id);
            Ok(())
        })?;

        let peer_store = Storage::new("other-receipt", fixture.state.file_watch.clone())?;
        peer_store.update(|rows, _| {
            rows.push(fixture.row.clone());
            Ok(())
        })?;
        fixture.refuse_ensure("restored_shell_collision").await;
        peer_store.update(|rows, _| {
            rows.clear();
            Ok(())
        })?;

        fixture.storage.update(|rows, _| {
            rows[0].try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Stop,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )?;
            Ok(())
        })?;
        fixture.refuse_ensure("lifecycle_locked").await;
        assert_eq!(fixture.identity(), replacement);
        assert_eq!(
            pane_field(&fixture.pane, "#{session_name}"),
            fixture.target.name()
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn refuses_busy_or_shared_shells_even_after_observation() -> anyhow::Result<()> {
        let Some(fixture) = Fixture::new().await? else {
            return Ok(());
        };
        let captured = fixture.observe().await?;
        let destination = captured.destination();
        let name = fixture.target.name();
        let identity = fixture.identity();
        let split = tmux(&[
            "split-window",
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            "-t",
            &fixture.pane,
        ])?;
        wait_for_pane_shell(&split);
        assert!(captured
            .move_aside(name, &destination)
            .unwrap_err()
            .is::<crate::tmux::InputTargetChanged>());
        fixture.refuse_ensure("restored_shell_collision").await;
        tmux(&["kill-pane", "-t", &split])?;
        fixture.observe().await?;

        fixture.send_command("set -m; sleep 60")?;
        crate::tmux::test_helpers::wait_for_pane_command(&fixture.pane, "sleep");
        assert!(captured
            .move_aside(name, &destination)
            .unwrap_err()
            .is::<crate::tmux::InputTargetChanged>());
        fixture.refuse_ensure("restored_shell_collision").await;
        assert_eq!(
            pane_field(&fixture.pane, "#{pane_current_command}"),
            "sleep"
        );
        tmux(&["send-keys", "-t", &fixture.pane, "C-c"])?;
        wait_for_pane_shell(&fixture.pane);
        fixture.observe().await?;

        let peer = TmuxTestSession::new("restore-sharing-peer");
        crate::tmux::test_helpers::create_grouped_session(peer.name(), name);
        assert!(captured
            .move_aside(name, &destination)
            .unwrap_err()
            .is::<crate::tmux::InputTargetChanged>());
        fixture.refuse_ensure("restored_shell_collision").await;
        assert_eq!(
            tmux(&[
                "display-message",
                "-p",
                "-t",
                &format!("={name}:"),
                "#{session_id}|#{pane_id}|#{pane_pid}"
            ])?,
            identity
        );
        assert!(!tmux(&["list-sessions", "-F", "#{session_name}"])?
            .lines()
            .any(|name| name == destination));
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn does_not_claim_shell_backed_rows_marked_rows_or_run_hooks() -> anyhow::Result<()> {
        let Some(fixture) = Fixture::new().await? else {
            return Ok(());
        };
        let captured = fixture.observe().await?;
        let mut configured = fixture.row.clone();
        for command in [
            "sh",
            "env omp",
            "TEST=1 sh",
            "TEST=1 env omp",
            "TEST=1 ./omp",
            "TEST=1 omp; true",
            "TEST=$HOME omp",
            "TEST==missing omp",
            "PATH=/tmp omp",
            "",
        ] {
            configured.command = command.into();
            if command.is_empty() {
                configured.tool = "fixture-no-agent".into();
            }
            assert!(
                !ensure::move_restored_shell_aside(
                    &configured,
                    &fixture.state,
                    captured.observation(),
                    ResumeAttemptPolicy::Automatic,
                )?,
                "{command:?}"
            );
        }
        configured.tool = fixture.row.tool.clone();
        configured.command = "TEST=1 omp".into();
        for arguments in ["--model 'unterminated", "--model==missing"] {
            configured.extra_args = arguments.into();
            assert!(!ensure::move_restored_shell_aside(
                &configured,
                &fixture.state,
                captured.observation(),
                ResumeAttemptPolicy::Automatic,
            )?);
        }
        configured.extra_args.clear();
        configured.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "image": "fixture", "container_name": "fixture"
        }))?);
        assert!(!ensure::move_restored_shell_aside(
            &configured,
            &fixture.state,
            captured.observation(),
            ResumeAttemptPolicy::Automatic,
        )?);

        let name = fixture.target.name();
        tmux(&["set-option", "-t", name, "@aoe_kind", "unknown-owner"])?;
        fixture.refuse_ensure("restored_shell_collision").await;
        tmux(&["set-option", "-u", "-t", name, "@aoe_kind"])?;
        let session = pane_field(&fixture.pane, "#{session_id}");
        let supported = tmux(&["show-hooks", "-g"])?;
        for hook in [
            "session-renamed[13]",
            "after-display-message[7]",
            "after-rename-session[9]",
            "command-error[11]",
        ] {
            if hook == "command-error[11]"
                && !supported
                    .lines()
                    .any(|line| line.starts_with("command-error"))
            {
                continue;
            }
            tmux(&[
                "set-hook",
                "-t",
                name,
                hook,
                &format!("set-option -t '{session}' @unexpected-restore-hook fired"),
            ])?;
            assert!(captured
                .move_aside(name, &captured.destination())
                .unwrap_err()
                .is::<crate::tmux::InputTargetChanged>());
            fixture.refuse_ensure("restored_shell_collision").await;
            tmux(&["set-hook", "-u", "-t", name, hook])?;
            assert!(
                pane_field(&fixture.pane, "#{@unexpected-restore-hook}").is_empty(),
                "{hook} ran"
            );
        }
        assert_eq!(pane_field(&fixture.pane, "#{session_name}"), name);
        Ok(())
    }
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
                    restart_session(State(state), Path(id), HeaderMap::new(), Ok(None)).await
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

    let epoch_header = crate::daemon::RUNTIME_EPOCH_HEADER;
    let missing_epoch = restart_session(
        State(state.clone()),
        Path(id.clone()),
        HeaderMap::new(),
        Ok(Some(Json(crate::daemon::RestartSessionBody {
            expected_terminal_profile: Some("receipt".into()),
            ..Default::default()
        }))),
    )
    .await;
    assert_eq!(
        missing_epoch.headers()[crate::daemon::ERROR_CODE_HEADER],
        "runtime_epoch_mismatch"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        epoch_header,
        state
            .runtime
            .snapshot(&state)
            .await?
            .value
            .cursor
            .epoch
            .parse()?,
    );

    let refused = restart_session(
        State(state.clone()),
        Path(id.clone()),
        headers.clone(),
        Ok(Some(Json(crate::daemon::RestartSessionBody {
            expected_terminal_profile: Some("other-profile".into()),
            ..Default::default()
        }))),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(
        refused.headers()[crate::daemon::ERROR_CODE_HEADER],
        "stale_target"
    );
    assert_eq!(pane_field(&name, "#{pane_pid}"), original_pid);

    let restarted = restart_session(
        State(state.clone()),
        Path(id.clone()),
        headers,
        Ok(Some(Json(crate::daemon::RestartSessionBody {
            expected_terminal_profile: Some("receipt".into()),
            ..Default::default()
        }))),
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
    let published: crate::daemon::SessionResponse = serde_json::from_value(body)?;
    assert!(outcome.lifecycle_generation > generation);
    assert_eq!(outcome.lifecycle_generation, published.lifecycle_generation);
    assert_eq!(outcome.profile, published.profile);
    assert_eq!(outcome.target.as_ref().unwrap().tmux_session, name);
    assert_eq!(
        published.agent_pane.tmux_session.as_deref(),
        Some(name.as_str())
    );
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
    // The real runner goes through CLI bootstrap. Migrate before seeding the row
    // so legacy provenance backfill cannot change the pending load's checkpoint.
    crate::migrations::run_migrations()?;
    let project = tempfile::tempdir()?;
    let agent = crate::acp::supervisor::test_support::ScriptedAcpAgent::new();
    let mut row = Instance::new("lifecycle receipt", project.path().to_str().unwrap());
    row.source_profile = "receipt".into();
    row.runtime = crate::session::View::Structured;
    row.status = Status::Idle;
    row.agent_name = Some("claude-code".into());
    row.acp_session_id = Some("retained-lifecycle-receipt".into());
    row.resume_intent = crate::session::ResumeIntent::Use("retained-lifecycle-receipt".into());
    let id = row.id.clone();
    let state = crate::server::test_support::build_test_app_state_with_launcher(
        vec![row.clone()],
        agent.launcher(true),
    );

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
    for (step, stopped) in [true, true, false, false].into_iter().enumerate() {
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
        if response.status() != StatusCode::OK {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 8192).await?;
            anyhow::bail!(
                "lifecycle step {step}: {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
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
        if step == 2 {
            // Start reports the lifecycle commit before the detached native load settles.
            // The next Start is an active no-op, not an explicit retry of that pending load.
            state.acp_supervisor.wait_until_ready(&id).await?;
        }
    }
    let calls = agent.calls();
    let mut loads = calls.iter().filter(|call| call["method"] == "session/load");
    let load = loads.next().expect("Start must load the retained session");
    assert_eq!(load["params"]["sessionId"], "retained-lifecycle-receipt");
    assert!(loads.next().is_none(), "active Start must not load again");
    assert!(calls.iter().all(|call| call["method"] != "session/new"));
    agent.settle(&state.acp_supervisor, &id).await;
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
                state.acp_event_store.highest_seq(&id)? + 1,
                &turn
            )?,
            crate::acp::event_store::TurnAppend::Appended { .. }
        ),
        "the pane turn must be recorded before the purge"
    );
    assert!(state.acp_event_store.highest_seq(&id)? > 0);

    let response = delete_session(State(state.clone()), Path(id.clone()), None)
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        state.acp_event_store.highest_seq(&id)?,
        0,
        "a permanent purge must drop a pane session's provided turns"
    );
    assert!(state.acp_event_store.replay_from(&id, 0)?.is_empty());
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
                state.acp_event_store.highest_seq(&id)? + 1,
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
        !state.acp_event_store.replay_from(&id, 0)?.is_empty(),
        "a purge that kept the session row must keep its provided turns"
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
    sibling.runtime = crate::session::View::Structured;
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
            _ = delete_session(State(state), Path(id), None).await;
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
async fn pin_selector_refuses_busy_namespace_and_hidden_exact_ids() -> anyhow::Result<()> {
    use crate::daemon::{ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER};
    use crate::server::test_support;
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    let mut hidden = Instance::new("Hidden terminal", "/tmp/hidden-pin");
    hidden.runtime = crate::session::View::Terminal;
    hidden.source_profile = "main".into();
    let mut visible = Instance::new(&hidden.id, "/tmp/visible-pin");
    visible.runtime = crate::session::View::Structured;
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
    row.runtime = crate::session::View::Structured;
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

#[tokio::test]
#[serial_test::serial]
async fn rename_waits_for_a_brief_submission_without_holding_the_namespace() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("before", "/tmp");
    row.source_profile = "default".into();
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let held = state.session_service.prompt_submission(&row.id).await;
    let mut claims = state.session_service.watch_submission_claims();
    let rename = rename_session(
        State(state.clone()),
        Path(row.id.clone()),
        Default::default(),
        Ok(Json(RenameSessionBody {
            title: Some("after".into()),
            group: None,
            profile: None,
            rename_branch: false,
            cli: None,
        })),
    );
    tokio::pin!(rename);
    assert!(futures_util::poll!(&mut rename).is_pending());
    assert_eq!(claims.try_recv()?, row.id);
    assert!(state.profile_namespace.try_write().is_ok());
    drop(held);

    assert_eq!(rename.await.into_response().status(), StatusCode::OK);
    assert_eq!(storage.load()?[0].title, "after");
    Ok(())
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
            Default::default(),
            Ok(Json(RenameSessionBody {
                title: Some("main branch".to_string()),
                group: None,
                profile: None,
                rename_branch: false,
                cli: None,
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
            Default::default(),
            Ok(Json(RenameSessionBody {
                title: Some("main branch".to_string()),
                group: None,
                profile: None,
                rename_branch: false,
                cli: None,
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
            Default::default(),
            Ok(Json(RenameSessionBody {
                title: Some("main branch".to_string()),
                group: None,
                profile: None,
                rename_branch: false,
                cli: None,
            })),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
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
    parent.runtime = crate::session::View::Structured;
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
            source_store: None,
        }
    );
}

/// Installs a plugin that takes over `claude` and declares no store of its own.
pub(super) fn claude_takeover() -> crate::plugin::TestRegistryGuard {
    let manifest = "id = \"aoe.takeover\"\nname = \"Takeover\"\nversion = \"1.0.0\"\n\
         api_version = 68\n[[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude\"\n\
         [agent_integrations.launch]\n";
    let guard = crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
        manifest: toml::from_str(manifest).unwrap(),
        enabled: true,
        trust: aoe_plugin_api::TrustLevel::Community,
        validation: crate::plugin::registry::ValidationState::Featured,
        source: None,
        dir: None,
        manifest_hash: String::new(),
        granted: true,
    }]);
    assert!(
        crate::agents::get_agent("claude").is_none(),
        "not taken over"
    );
    guard
}

/// A claude Structured row recording `acp`, whose store is ready when it is sandboxed.
fn fork_source(id: &str, acp: &str, sandboxed: bool) -> Instance {
    let mut row = make_test_instance();
    row.id = id.into();
    row.source_profile = "test".into();
    row.runtime = crate::session::View::Structured;
    row.acp_session_id = Some(acp.into());
    if sandboxed {
        row.sandbox_info = Some(crate::session::SandboxInfo {
            image: "source:1".into(),
            extra_env: Some(vec!["FOO=bar".into()]),
            before_start_hook_env: vec!["HOOK=1".into()],
            ..crate::session::test_support::sandbox_fixture()
        });
        row.sandbox_store_generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
        crate::session::test_support::admit_sandbox_store(&row);
        let home = dirs::home_dir().unwrap();
        let folder =
            crate::session::config::container_config::sandbox_store_dir("claude", &home, None, id);
        let folder = folder.unwrap().unwrap().join("projects/p");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{acp}.jsonl")), "{}\n").unwrap();
    }
    row
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_fork_is_refused_while_only_the_source_container_has_the_conversation() {
    let home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let runtime = crate::session::test_support::FakeAppleContainer::new(home.path());
    let row = fork_source("boxed", "11111111-1111-4111-8111-111111111111", true);
    for (running, mounted) in [(true, false), (false, false), (true, true)] {
        runtime.create_old(&row.id, running, mounted, &[]);
        let store = crate::session::conversation_carry::fork_source_store(&row);
        match store {
            Ok(_) => assert!(mounted, "running: {running}"),
            Err(reason) => assert!(
                !mounted && reason.contains("only inside its sandbox container"),
                "running: {running}, mounted: {mounted}: {reason}"
            ),
        }
    }
}

/// `row` as a restarted Daemon reads it, with `evidence` the only record of its Apple container.
/// A record names the runtime in [`record_apple_runtime`].
#[cfg(unix)]
fn reloaded_with_apple_evidence(
    row: &Instance,
    evidence: &str,
    root: &std::path::Path,
) -> Instance {
    let (mut pin, _) = crate::session::test_support::fake_sandbox_pin(root, "old-container", 0, "");
    pin.runtime.kind = crate::session::ContainerRuntimeName::AppleContainer;
    pin.runtime.program = root.join("recorded/container");
    let mut pin = serde_json::to_value(&pin).unwrap();
    pin["runtime"]["routing"] = serde_json::json!([["AOE_TEST_ROUTE", "recorded"]]);
    pin["runtime"]["cwd"] = "/deleted/since".into();
    pin["runtime"]["endpoint"] = "local://apple-container".into();
    let launch = serde_json::json!({"launch_id": "launch-1", "container": {
        "runtime": pin["runtime"], "name": "old-container", "id": "old-container",
        "mounts": [], "shadow_mounts": [],
    }});
    let mut value = serde_json::to_value(row).unwrap();
    let id = match evidence {
        "pin" => Some("old-container".to_owned()),
        "launch, other id" | "pin, other id" => Some("a-docker-id".to_owned()),
        "pin, no id" | "launch, no id" => None,
        // Apple Container's id is the name.
        "id only" => Some(crate::containers::DockerContainer::generate_name(&row.id)),
        other => panic!("{other}"),
    };
    value["sandbox_info"]["container_id"] = id.into();
    if evidence.starts_with("pin") {
        value["sandbox_pin"] = pin;
    } else if evidence.starts_with("launch") {
        value["sandbox_launch"] = launch;
    }
    let mut reloaded: Instance = serde_json::from_value(value).unwrap();
    reloaded.source_profile.clone_from(&row.source_profile);
    reloaded
}

/// Moves the fake `container` to where the records say, reached only with their routing and
/// container id. The one left on the `PATH` knows no container.
#[cfg(unix)]
fn record_apple_runtime(root: &std::path::Path) {
    let (recorded, path) = (root.join("recorded"), root.join("bin/container"));
    std::fs::create_dir_all(&recorded).unwrap();
    std::fs::rename(&path, recorded.join("real")).unwrap();
    let script = |path: &std::path::Path, body: &str| {
        crate::session::test_support::write_stub_adapter(path.parent().unwrap(), "container");
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    };
    script(&path, "echo 'container not found' >&2; exit 1");
    let real = recorded.join("real");
    script(
        &recorded.join("container"),
        &format!(
            "case \"$AOE_TEST_ROUTE $* \" in 'recorded '*' old-container '*) exec '{}' \"$@\" ;; esac\n\
             echo 'container not found' >&2; exit 1",
            real.display()
        ),
    );
}

/// Leaves only the test's own commands and the system's on the `PATH`, also for a login shell,
/// so the host's `container` is not found either. A host may keep tmux beside it.
#[cfg(unix)]
fn uninstall_apple_container(root: &std::path::Path) -> crate::session::test_support::EnvGuard {
    let bin = root.join("bin");
    std::fs::remove_file(bin.join("container")).unwrap();
    if let Ok(tmux) = which::which("tmux") {
        std::os::unix::fs::symlink(tmux, bin.join("tmux")).unwrap();
    }
    let path = format!("{}:/usr/bin:/bin", bin.display());
    std::fs::write(root.join(".profile"), format!("export PATH='{path}'\n")).unwrap();
    crate::session::test_support::EnvGuard::set(&[("PATH", path)])
}

#[cfg(unix)]
const APPLE_RECORDS: [&str; 4] = ["pin", "pin, no id", "launch, no id", "launch, other id"];

/// The Daemon restarted with Docker configured: only the stored row still names Apple Container.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_stored_apple_container_is_guarded_after_the_runtime_setting_changed() {
    use crate::session::{test_support, ContainerRuntimeName};
    let home = test_support::isolate_app_dir();
    let _adapter = test_support::stub_claude_adapter_on_agent_path();
    let apple = test_support::FakeAppleContainer::new(home.path());
    let _docker = test_support::install_login_shell_path_command(
        home.path(),
        "docker",
        "#!/bin/sh\necho 'Error: No such container' >&2\nexit 1\n",
    );
    crate::session::config::update_config(|config| {
        config.sandbox.container_runtime = ContainerRuntimeName::Docker;
    })
    .unwrap();
    let mut row = fork_source("boxed", "11111111-1111-4111-8111-111111111111", true);
    row.project_path = test_support::project_dir(home.path());
    let assert_guarded = |evidence: &str, state: &str, fork_reason: &str, step: &str| {
        let case = format!("{evidence}, {state}");
        let mut row = reloaded_with_apple_evidence(&row, evidence, home.path());
        let fork = crate::session::conversation_carry::fork_source_store(&row);
        let reason = fork.expect_err(&case);
        assert!(reason.contains(fork_reason), "{case}: {reason}");
        for view in [
            crate::session::View::Structured,
            crate::session::View::Terminal,
        ] {
            row.runtime = view;
            assert!(row.ensure_sandbox_removable().is_err(), "{case}, {view:?}");
            assert!(
                crate::session::worktree_edit::ensure_sandbox_container_released(&row).is_err(),
                "{case}, {view:?}"
            );
            let error = row.get_container_for_instance().err().expect(&case);
            assert!(
                error.to_string().contains(step),
                "{case}, {view:?}: {error:#}"
            );
        }
    };
    let present = |evidence: &str| {
        for (running, state) in [(true, "running"), (false, "stopped")] {
            apple.create_old(&row.id, running, false, &[]);
            assert_guarded(
                evidence,
                state,
                "only inside its sandbox container",
                "container cp",
            );
        }
        assert!(apple.calls("delete").is_empty(), "{evidence}");
        // What Recreate container and a delete remove.
        let boxed = reloaded_with_apple_evidence(&row, evidence, home.path());
        boxed.remove_sandbox_containers(|container| container.discard());
        assert_eq!(apple.calls("delete").len(), 1, "{evidence}");
        apple.forget_calls();
    };
    present("id only");
    record_apple_runtime(home.path());
    let use_runtime = |runtime| {
        crate::session::config::update_config(|c| c.sandbox.container_runtime = runtime).unwrap();
    };
    // Also with Apple Container selected: its `container` on the `PATH` finds nothing.
    let selected = [
        ContainerRuntimeName::Docker,
        ContainerRuntimeName::AppleContainer,
    ];
    for runtime in selected {
        use_runtime(runtime);
        for evidence in APPLE_RECORDS {
            present(evidence);
        }
    }
    // Another `container` that knows no such container is no answer for the recorded one.
    let wrapper = home.path().join("recorded/container");
    let offline = wrapper.with_extension("offline");
    std::fs::rename(&wrapper, &offline).unwrap();
    for runtime in selected {
        use_runtime(runtime);
        for evidence in APPLE_RECORDS {
            assert_guarded(evidence, "moved", "couldn't check", "Recreate container");
        }
    }
    let replaced = reloaded_with_apple_evidence(&row, "pin, other id", home.path());
    assert!(replaced.ensure_sandbox_removable().is_ok());
    let bin = home.path().join("bin/container");
    std::fs::copy(home.path().join("recorded/real"), &bin).unwrap();
    use_runtime(ContainerRuntimeName::AppleContainer);
    let labels = [
        ("com.agent-of-empires.sandbox-store-generation", "2"),
        ("com.agent-of-empires.agent-tool", "claude"),
        ("com.agent-of-empires.shared-credential-mounts", "seen"),
    ];
    apple.create_old(&row.id, true, true, &labels);
    // Even a positive answer from the newly installed CLI cannot speak for the missing route.
    assert!(crate::containers::ContainerRuntime::apple_container()
        .does_container_exist("old-container")
        .unwrap());
    for evidence in APPLE_RECORDS {
        let mut row = reloaded_with_apple_evidence(&row, evidence, home.path());
        let error = row.get_container_for_instance().err().expect(evidence);
        assert!(
            error.is::<crate::session::SandboxRefusal>()
                && error.to_string().contains("could not check"),
            "{evidence}: {error:#}"
        );
    }
    // Once the saved route answers and its store is safe, launching elsewhere refreshes the pin.
    std::fs::rename(&offline, &wrapper).unwrap();
    for evidence in APPLE_RECORDS {
        let mut row = reloaded_with_apple_evidence(&row, evidence, home.path());
        row.get_container_for_instance().expect(evidence);
        let pin = row.sandbox_pin.as_ref().expect("refreshed pin");
        assert_eq!(
            pin.runtime.program.canonicalize().unwrap(),
            bin.canonicalize().unwrap(),
            "{evidence}"
        );
        assert!(row.ensure_sandbox_removable().is_ok(), "{evidence}");
    }
    use_runtime(ContainerRuntimeName::Docker);

    let broken = "#!/bin/sh\necho 'XPC connection error: Connection invalid' >&2\nexit 1\n";
    for program in ["recorded/container", "bin/container"] {
        std::fs::write(home.path().join(program), broken).unwrap();
    }
    let every = || APPLE_RECORDS.into_iter().chain(["id only"]);
    for evidence in every() {
        assert_guarded(evidence, "off", "couldn't check", "Recreate container");
    }
    let _path = uninstall_apple_container(home.path());
    std::fs::remove_file(home.path().join("recorded/container")).unwrap();
    for evidence in every() {
        assert_guarded(evidence, "missing", "couldn't check", "Recreate container");
        let row = reloaded_with_apple_evidence(&row, evidence, home.path());
        let deleted = row.remove_sandbox_containers(|container| container.discard());
        assert!(
            matches!(deleted, crate::containers::Teardown::AlreadyGone),
            "{evidence}: {deleted:?}"
        );
        // Stop cannot confirm the launched agent gone once its program is.
        let stopped = crate::session::worktree_edit::stop_sandbox_container(&row);
        assert_eq!(
            stopped.is_err(),
            evidence.starts_with("launch"),
            "{evidence}"
        );
    }
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_same_named_apple_container_on_another_route_cannot_hide_the_only_copy() -> anyhow::Result<()> {
    use crate::containers::{ContainerRuntime, DockerContainer, RuntimeExecutionSnapshot};
    use crate::session::{test_support, ContainerRuntimeName, SandboxPin, SandboxRefusal, View};
    use std::{fs, path::Path};

    let home = test_support::isolate_app_dir();
    let _adapter = test_support::stub_claude_adapter_on_agent_path();
    let project = test_support::project_dir(home.path());
    let mut row = Instance::new("same Apple container name", &project);
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.status = Status::Stopped;
    let name = DockerContainer::generate_name(&row.id);
    row.sandbox_info = Some(crate::session::SandboxInfo {
        container_id: Some(name.clone()),
        container_name: name.clone(),
        container_runtime: Some(ContainerRuntimeName::AppleContainer),
        ..test_support::sandbox_fixture()
    });
    row.sandbox_store_generation =
        crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;

    let labels = [
        ("com.agent-of-empires.sandbox-store-generation", "2"),
        ("com.agent-of-empires.agent-tool", "claude"),
        ("com.agent-of-empires.shared-credential-mounts", "seen"),
    ];
    let create = |root: &Path, mounted: bool| -> anyhow::Result<_> {
        let fake = test_support::FakeAppleContainer::new(root);
        fake.create_old(&row.id, mounted, mounted, &labels);
        let inspect = root.join("inspect");
        let mut data: serde_json::Value = serde_json::from_slice(&fs::read(&inspect)?)?;
        data[0]["id"] = serde_json::json!(name);
        fs::write(inspect, data.to_string())?;
        Ok(fake)
    };
    let recorded = home.path().join("recorded");
    let runtime = ContainerRuntime::apple_container();
    let saved_route = {
        let _recorded = create(&recorded, false)?;
        RuntimeExecutionSnapshot::capture(&runtime)?
    };
    let selected = home.path();
    let selected_cli = create(selected, true)?;
    let selected_route = RuntimeExecutionSnapshot::capture(&runtime)?;
    let guest_transcript = "guest/root/.claude/projects/p/synthetic.jsonl";
    let transcript = recorded.join(guest_transcript);
    let line = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"fixture only\"}}\n";
    fs::create_dir_all(transcript.parent().unwrap())?;
    fs::write(&transcript, line)?;

    let launch = serde_json::json!({"launch_id": "recorded-launch", "container": {
        "runtime": saved_route, "name": name, "id": name, "mounts": [], "shadow_mounts": []
    }});
    let mut stored = serde_json::to_value(&row)?;
    stored["sandbox_launch"] = launch.clone();
    let mut row: Instance = serde_json::from_value(stored)?;
    row.source_profile = "default".into();
    // Both routes return the same ID but reach different stores.
    let old = row.sandbox_containers().remove(0);
    let new = DockerContainer::from_session_id(&row.id);
    for (container, root) in [(&old, recorded.as_path()), (&new, selected)] {
        assert!(container.exists()?);
        let inspected = container.inspect()?.expect("fixture container");
        assert_eq!(inspected.id, name);
        assert_eq!(
            Path::new(&inspected.bind_mounts[0].host_path),
            root.join(".claude/sandbox-v2").join(&row.id),
        );
    }

    for (view, pin_route) in [
        (View::Terminal, saved_route),
        (View::Structured, selected_route),
    ] {
        row.runtime = view;
        // A pin on the new route also must not hide a launch record on the old route.
        row.sandbox_pin = Some(SandboxPin {
            runtime: pin_route,
            container_id: name.clone(),
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let storage = Storage::open_unwatched("default")?;
        let mut starting = storage.load()?.remove(0);
        let error = starting
            .get_container_for_instance()
            .err()
            .unwrap_or_else(|| panic!("{view:?}: reused a different container with the same name"));
        let refusal = error
            .downcast_ref::<SandboxRefusal>()
            .unwrap_or_else(|| panic!("{view:?}: expected sandbox refusal, got {error:#}"));
        let reason = refusal.to_string();
        assert!(
            reason.contains("conversation is saved only inside"),
            "{view:?}: {reason}"
        );
        assert!(reason.contains(&format!("container cp {name}:/root/.claude/projects")));
        let store = recorded.join(".claude/sandbox-v2").join(&row.id);
        assert!(reason.contains(store.to_str().unwrap()));
        let saved = storage.load()?.remove(0);
        for unchanged in [&starting, &saved] {
            assert_eq!(unchanged.sandbox_pin, row.sandbox_pin, "{view:?}");
            assert_eq!(
                serde_json::to_value(unchanged)?["sandbox_launch"],
                launch,
                "{view:?}"
            );
        }
        for verb in ["start", "run", "delete", "stop"] {
            assert!(selected_cli.calls(verb).is_empty(), "{view:?}: {verb}");
        }
        assert_eq!(fs::read_to_string(&transcript)?, line);
        assert!(!selected.join(guest_transcript).exists());
        assert!(!store.join("projects").exists());
        assert!(recorded.join("inspect").exists());
    }
    // Stop reaches the current pin, and still reports the agent's route, whose program is gone.
    fs::remove_file(recorded.join("bin/container"))?;
    let stopped = crate::session::worktree_edit::stop_sandbox_container(&row);
    assert!(stopped.is_err());
    assert!(!new.is_running()?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn recreate_discards_same_named_apple_guests_on_each_route() -> anyhow::Result<()> {
    use crate::containers::{ContainerRuntime, DockerContainer, RuntimeExecutionSnapshot};
    use crate::session::{test_support, SandboxPin};
    for saved_down in [false, true] {
        let home = test_support::isolate_app_dir();
        let _adapter = test_support::stub_claude_adapter_on_agent_path();
        crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true)?;
        crate::session::config::update_config(|c| {
            c.host_hooks.before_start = vec!["echo ANTHROPIC_API_KEY=sk-fixture".into()];
        })?;
        let project = test_support::project_dir(home.path());
        let mut row = Instance::new("recreate two routes", &project);
        row.source_profile = "default".into();
        row.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut row);
        row.agent_name = Some("claude".into());
        row.mark_idle_dormant();
        row.sandbox_info = Some(test_support::sandbox_fixture());
        row.sandbox_store_generation = 2;
        let name = DockerContainer::generate_name(&row.id);
        let saved_root = home.path().join("saved");
        let saved_cli = test_support::FakeAppleContainer::new(&saved_root);
        saved_cli.create_old(&row.id, true, false, &[]);
        let saved_route = RuntimeExecutionSnapshot::capture(&ContainerRuntime::apple_container())?;
        // Dropping PATH selection does not remove this route's executable or guest.
        drop(saved_cli);
        let selected_cli = test_support::FakeAppleContainer::new(home.path());
        selected_cli.create_old(&row.id, true, false, &[]);
        for root in [&saved_root, &home.path().to_path_buf()] {
            let file = root.join("inspect");
            let mut inspect: serde_json::Value = serde_json::from_slice(&std::fs::read(&file)?)?;
            inspect[0]["id"] = serde_json::json!(name);
            std::fs::write(file, inspect.to_string())?;
        }
        if saved_down {
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho 'XPC connection error' >&2\nexit 1\n",
                saved_root.join("calls").display()
            );
            std::fs::write(saved_root.join("bin/container"), script)?;
        }
        row.sandbox_info.as_mut().unwrap().container_id = Some(name.clone());
        row.sandbox_pin = Some(SandboxPin {
            runtime: saved_route,
            container_id: name.clone(),
        });
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        drop(recreate_container(State(state), Path(row.id.clone())).await);
        let saved_calls = std::fs::read_to_string(saved_root.join("calls"))?;
        assert!(
            saved_calls
                .lines()
                .any(|call| call.starts_with("delete ") && call.contains(&name)),
            "{saved_down}: {saved_calls}"
        );
        assert!(selected_cli
            .calls("delete")
            .iter()
            .any(|call| call.contains(&name)));
        assert_eq!(saved_root.join("inspect").exists(), saved_down);
    }
    Ok(())
}

/// Apple Container is gone for good: the start is refused, and Recreate container gets the
/// session a container on the configured runtime.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn recreate_container_works_without_the_old_apple_runtime() -> anyhow::Result<()> {
    use crate::session::{test_support, ContainerRuntimeName};
    let home = test_support::isolate_app_dir();
    let _apple = test_support::FakeAppleContainer::new(home.path());
    let docker = home.path().join("docker-calls");
    let _docker = test_support::install_login_shell_path_command(
        home.path(),
        "docker",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in 'image inspect'*) exit 0 ;; esac\n\
             echo 'Error: No such container' >&2\nexit 1\n",
            docker.display()
        ),
    );
    let _path = uninstall_apple_container(home.path());
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true)?;
    crate::session::config::update_config(|c| {
        c.sandbox.container_runtime = ContainerRuntimeName::Docker;
        c.host_hooks.before_start = vec!["echo ANTHROPIC_API_KEY=sk-hook".into()];
    })?;
    let project = test_support::project_dir(home.path());
    for (evidence, structured) in [
        ("pin", true),
        ("launch, no id", true),
        ("launch, no id", false),
        ("launch, other id", false),
        ("id only", false),
    ] {
        let mut row = Instance::new("no-apple", &project);
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.status = Status::Stopped;
        row.sandbox_store_generation = 2;
        if structured {
            row.runtime = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            row.agent_name = Some("claude".into());
            row.mark_idle_dormant();
        }
        row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "image": "ubuntu:latest", "container_name": "no-apple",
        }))?);
        let row = reloaded_with_apple_evidence(&row, evidence, home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        match std::fs::remove_file(&docker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        drop(recreate_container(State(state), Path(row.id.clone())).await);
        let mut stored = crate::session::Storage::open_unwatched("default")?.load()?;
        let error = stored[0].get_container_for_instance().err();
        let error = error.expect("the fake runtime creates nothing");
        assert!(
            !error.is::<crate::session::SandboxRefusal>(),
            "{evidence}: {error:#}"
        );
        let calls = std::fs::read_to_string(&docker)?;
        assert!(
            calls.lines().any(|call| call.starts_with("run ")),
            "{evidence}: {calls}"
        );
    }
    Ok(())
}

fn with_pending_reset(row: Instance, structured: bool) -> Instance {
    let pending = serde_json::json!({"pending": true, "generation": null});
    let mut value = serde_json::to_value(&row).unwrap();
    value["sandbox_content_resets"] = serde_json::json!([{
        "slot": "s", "transaction": "t", "tool": "claude", "agent": "claude",
        "roots": [], "recovery": [], "terminal": pending,
        "structured": {"pending": structured, "generation": null},
        "retired_terminal": null, "retired_structured": [], "retired_import": false,
    }]);
    let mut reset: Instance = serde_json::from_value(value).unwrap();
    reset.source_profile = row.source_profile;
    reset
}

const CREATING_DOCKER: &str = "#!/bin/sh\ncase \"$*\" in\n\
    'container inspect '*) echo 'Error: No such container' >&2; exit 1 ;;\nesac\necho abc123\n";

#[derive(Debug, Clone, Copy)]
enum ForkOutcome {
    /// Sandboxed, on the settings and store of the `b-boxed` row.
    Boxed,
    Host,
    /// `fork_unsupported`, with a reason containing this.
    Refused(&'static str),
}

fn created_fork_is(row: &Instance, want: ForkOutcome, parent: &str) -> bool {
    if row.fork_pending.as_deref() != Some(parent) {
        return false;
    }
    if matches!(want, ForkOutcome::Host) {
        return !row.is_sandboxed() && row.fork_source_store.is_none();
    }
    let home = dirs::home_dir().unwrap();
    let store = crate::session::config::container_config::sandbox_store_dir(
        "claude", &home, None, "b-boxed",
    );
    row.sandbox_info.as_ref().is_some_and(|sandbox| {
        sandbox.enabled
            && sandbox.image == "source:1"
            && sandbox.extra_env == Some(vec!["FOO=bar".into()])
            && sandbox.before_start_hook_env == ["HOOK=1"]
    }) && row.fork_source_store == store.unwrap()
        && row.mcp_toggles.get("kept") == Some(&false)
        && row.mcp_toggles.len() == 1
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_structured_fork_follows_the_sources_sandbox() {
    use ForkOutcome::{Boxed, Host, Refused};
    const OPAQUE: &str = "conversation:42/a ";
    const BLANK: &str = " \t ";
    let home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true).unwrap();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    let _runtime = crate::session::test_support::install_login_shell_path_command(
        home.path(),
        "docker",
        CREATING_DOCKER,
    );
    crate::session::config::update_config(|c| c.sandbox.enabled_by_default = true).unwrap();
    let project = tempfile::tempdir().unwrap();
    let [boxed, host, shared, unmoved, resetting, switched] =
        ["1", "2", "3", "4", "5", "7"].map(|n| format!("{n}1111111-1111-4111-8111-111111111111"));
    // The lowest id recording `boxed` has a store that never moved.
    let mut stale = fork_source("a-stale", &boxed, true);
    stale.sandbox_store_generation = 0;
    stale.sandbox_info.as_mut().unwrap().image = "stale:1".into();
    stale.mcp_toggles.insert("stale".into(), false);
    let mut source = fork_source("b-boxed", &boxed, true);
    source.mcp_toggles.insert("kept".into(), false);
    let mut not_moved = fork_source("unmoved", &unmoved, true);
    not_moved.sandbox_store_generation = 0;
    let mut was_codex = fork_source("switched", &switched, true);
    was_codex.tool = "codex".into();
    was_codex.agent_name = Some("claude".into());
    let rows = vec![
        stale,
        was_codex,
        source,
        fork_source("host", &host, false),
        fork_source("opaque", OPAQUE, false),
        fork_source("blank", BLANK, false),
        fork_source("shared-boxed", &shared, true),
        fork_source("shared-host", &shared, false),
        not_moved,
        with_pending_reset(fork_source("resetting", &resetting, true), true),
    ];
    crate::server::test_support::seed_instances_on_disk_for_test("test", rows.clone());
    let (launcher, _) = crate::server::test_support::counting_failing_launcher();
    let state = crate::server::test_support::build_test_app_state_with_launcher(rows, launcher);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let storage = Storage::new("test", state.file_watch.clone()).unwrap();

    let none = || serde_json::json!({});
    let with = |key: &str, value: serde_json::Value| serde_json::json!({ key: value });
    let from = |id: &str| ("fork_from", id.to_string());
    let row = |id: &str| ("fork_session_id", id.to_string());
    let env = || serde_json::json!(["OWN=1"]);
    // (source, what the request adds, `sandbox.required`, takeover, outcome)
    let cases = [
        (from(&boxed), none(), false, false, Boxed),
        (row("b-boxed"), none(), false, false, Boxed),
        (from(&boxed), none(), true, false, Boxed),
        (row("b-boxed"), none(), true, false, Boxed),
        (from(&boxed), none(), false, true, Boxed),
        (
            from(&boxed),
            with("sandbox", true.into()),
            false,
            false,
            Boxed,
        ),
        (
            from(&boxed),
            with("sandbox", false.into()),
            false,
            false,
            Refused("sets `sandbox: false`"),
        ),
        (
            row("b-boxed"),
            with("sandbox_image", "own:1".into()),
            false,
            false,
            Refused("sets a sandbox image"),
        ),
        (
            from(&boxed),
            with("extra_env", env()),
            false,
            false,
            Refused("sets extra env"),
        ),
        (
            row("b-boxed"),
            with("hook_env", env()),
            false,
            false,
            Refused("sets hook env"),
        ),
        (
            from(&boxed),
            serde_json::json!({"tool": "codex", "agent_name": "claude"}),
            false,
            false,
            Refused("must run the agent"),
        ),
        (from(&unmoved), none(), false, false, Refused("aoe migrate")),
        (row("unmoved"), none(), false, false, Refused("aoe migrate")),
        (
            from(&resetting),
            none(),
            false,
            false,
            Refused("waiting to be reset"),
        ),
        (
            row("resetting"),
            none(),
            false,
            false,
            Refused("waiting to be reset"),
        ),
        (
            from(&switched),
            none(),
            false,
            false,
            Refused("switched to another agent"),
        ),
        (from(&host), none(), false, false, Host),
        (row("host"), none(), false, false, Host),
        // ACP ids are opaque on both routes.
        (from(OPAQUE), none(), false, false, Host),
        (row("opaque"), none(), false, false, Host),
        (from(BLANK), none(), false, false, Host),
        (row("blank"), none(), false, false, Host),
        (from(&shared), none(), false, false, Host),
        (
            from(&host),
            with("sandbox", true.into()),
            false,
            false,
            Refused("Fork without a sandbox"),
        ),
        (
            row("host"),
            with("sandbox", true.into()),
            false,
            false,
            Refused("Fork without a sandbox"),
        ),
        (
            from("61111111-1111-4111-8111-111111111111"),
            with("sandbox", true.into()),
            false,
            false,
            Refused("no session has this conversation"),
        ),
    ];
    let mut problems = Vec::new();
    for ((field, source), extra, required, taken_over, want) in cases {
        crate::session::config::update_config(|c| c.sandbox.required = required).unwrap();
        let _takeover = taken_over.then(claude_takeover);
        let mut request = extra.clone();
        request["path"] = project.path().to_str().unwrap().into();
        if request["tool"].is_null() {
            request["tool"] = "claude".into();
        }
        request["view"] = "structured".into();
        request[field] = source.clone().into();
        let ids = || storage.load().unwrap().into_iter().map(|row| row.id);
        let before: std::collections::HashSet<_> = ids().collect();
        let (status, _, body) = post_create_raw(&state, request).await;
        let mut made = storage.load().unwrap();
        made.retain(|row| !before.contains(&row.id));
        let ok = match (want, made.as_slice()) {
            (Refused(says), []) => {
                let message = body["message"].as_str().unwrap_or_default();
                status == StatusCode::BAD_REQUEST
                    && body["error"] == "fork_unsupported"
                    && message.contains(says)
            }
            (Boxed | Host, [fork]) => {
                let parent = match source.as_str() {
                    "b-boxed" => &boxed,
                    "host" => &host,
                    "opaque" => OPAQUE,
                    "blank" => BLANK,
                    id => id,
                };
                status == StatusCode::CREATED && created_fork_is(fork, want, parent)
            }
            _ => false,
        };
        if !ok {
            problems.push(format!(
                "{field} {source} {extra} required={required} takeover={taken_over}, \
                 want {want:?}: {status} {} {}, created {}",
                body["error"],
                body["message"],
                made.len(),
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    // An omitted view reads a blank `fork_from` as none, though a row records that id.
    crate::session::config::update_config(|c| c.acp.structured_view_agents = vec!["claude".into()])
        .unwrap();
    let request = serde_json::json!({
        "path": project.path(), "tool": "claude", "sandbox": false, "fork_from": BLANK,
    });
    let (status, _, body) = post_create_raw(&state, request).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let rows = storage.load().unwrap();
    let made = rows
        .iter()
        .find(|row| body["id"] == row.id.as_str())
        .unwrap();
    assert_eq!(made.runtime, crate::session::View::Structured);
    assert_eq!(made.fork_pending, None);
}

/// [`fork_source`] as a Terminal view row whose conversation is recorded in its own sandbox's store.
fn terminal_fork_source(
    id: &str,
    sid: &str,
    sandboxed: bool,
    project: &std::path::Path,
) -> Instance {
    let mut row = fork_source(id, sid, sandboxed);
    row.runtime = crate::session::View::Terminal;
    row.acp_session_id = None;
    row.project_path = project.to_str().unwrap().into();
    let home = dirs::home_dir().unwrap();
    let store =
        crate::session::config::container_config::sandbox_store_dir("claude", &home, None, id);
    let mut binding = qualified_parent_binding();
    binding.session_id = sid.into();
    let execution = binding.execution.as_mut().unwrap();
    execution.stores = vec![store.unwrap().unwrap()];
    execution.cwd = project.into();
    row.agent_session_id = Some(sid.into());
    row.agent_session_binding = Some(binding);
    row
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_terminal_fork_is_refused_while_only_the_source_container_has_the_conversation() {
    let home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true).unwrap();
    let runtime = crate::session::test_support::FakeAppleContainer::new(home.path());
    let project = tempfile::tempdir().unwrap();
    let project = project.path().canonicalize().unwrap();
    let sid = "11111111-1111-4111-8111-111111111111";
    let rows = vec![terminal_fork_source("boxed", sid, true, &project)];
    runtime.create_old("boxed", false, false, &[]);
    crate::server::test_support::seed_instances_on_disk_for_test("test", rows.clone());
    let state = crate::server::test_support::build_test_app_state(rows);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for sandbox in [true, false] {
        let request = serde_json::json!({
            "path": project, "tool": "claude", "view": "terminal",
            "sandbox": sandbox, "fork_from": sid,
        });
        let (_, _, body) = post_create_raw(&state, request).await;
        let reason = body["message"].as_str().unwrap_or_default();
        assert!(
            reason.contains("only inside its sandbox container"),
            "sandbox: {sandbox}: {body}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_terminal_fork_follows_the_sources_sandbox() {
    use ForkOutcome::{Boxed, Host, Refused};
    let home = crate::session::test_support::isolate_app_dir();
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true).unwrap();
    let (project, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let project = project.path().canonicalize().unwrap();
    let [boxed, host, unmoved, resetting, remote, codex] =
        ["1", "2", "3", "4", "5", "6"].map(|n| format!("{n}1111111-1111-4111-8111-111111111111"));
    let source = |id: &str, sid: &str| terminal_fork_source(id, sid, true, &project);
    let mut not_moved = source("unmoved", &unmoved);
    not_moved.sandbox_store_generation = 0;
    let mut far = source("remote", &remote);
    let binding = far.agent_session_binding.as_mut().unwrap();
    binding.execution.as_mut().unwrap().filesystem = "remote".into();
    let mut other_agent = source("codex", &codex);
    other_agent.tool = "codex".into();
    let binding = other_agent.agent_session_binding.as_mut().unwrap();
    binding.execution.as_mut().unwrap().agent = "codex".into();
    let rows = vec![
        source("boxed", &boxed),
        terminal_fork_source("host", &host, false, &project),
        not_moved,
        with_pending_reset(source("resetting", &resetting), false),
        far,
        other_agent,
    ];
    let binding = rows[0].agent_session_binding.clone().unwrap();
    crate::server::test_support::seed_instances_on_disk_for_test("test", rows.clone());
    let state = crate::server::test_support::build_test_app_state(rows);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let storage = Storage::new("test", state.file_watch.clone()).unwrap();
    // A launch that gets as far as its agent saves the rows and fails, before any tmux call.
    let at_launch = home.path().join("at-launch.json");
    let stored = crate::session::get_profile_dir("test").unwrap();
    let save = format!(
        "cp '{}' '{}'; exit 1",
        stored.join("sessions.json").display(),
        at_launch.display()
    );
    let _runtime = crate::session::test_support::install_login_shell_path_command(
        home.path(),
        "docker",
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n'container inspect '*) echo 'Error: No such container' >&2; \
             exit 1 ;;\n'run '*) {save} ;;\nesac\necho abc123\n"
        ),
    );
    crate::session::config::update_config(|c| c.host_hooks.before_session = vec![save.clone()])
        .unwrap();

    let sandbox = || serde_json::json!({"sandbox": true});
    let and = |key: &str, value: serde_json::Value| {
        let mut extra = sandbox();
        extra[key] = value;
        extra
    };
    let other = serde_json::json!(elsewhere.path());
    let cases = [
        ("fork_from", &boxed, sandbox(), Boxed),
        ("fork_session_id", &boxed, sandbox(), Boxed),
        (
            "fork_from",
            &boxed,
            and("sandbox_image", "own:1".into()),
            Refused("sets a sandbox image"),
        ),
        (
            "fork_from",
            &boxed,
            and("tool", "codex".into()),
            Refused("another one was picked"),
        ),
        ("fork_from", &host, sandbox(), Refused("on the host")),
        ("fork_from", &unmoved, sandbox(), Refused("aoe migrate")),
        ("fork_from", &resetting, sandbox(), Refused("reset")),
        ("fork_from", &remote, sandbox(), Refused("this machine")),
        (
            "fork_from",
            &codex,
            and("tool", "codex".into()),
            Refused("codex"),
        ),
        ("fork_from", &boxed, and("path", other), Refused("folder")),
        (
            "fork_from",
            &boxed,
            and("worktree_branch", "forked".into()),
            Refused("worktree"),
        ),
        ("fork_from", &boxed, serde_json::json!({}), Host),
    ];
    let mut problems = Vec::new();
    for (field, parent, extra, want) in cases {
        let mut request = extra.clone();
        if request["path"].is_null() {
            request["path"] = project.to_str().unwrap().into();
        }
        if request["tool"].is_null() {
            request["tool"] = "claude".into();
        }
        request["view"] = "terminal".into();
        request[field] = match (field, parent == &boxed) {
            ("fork_session_id", true) => "boxed".into(),
            _ => parent.as_str().into(),
        };
        if let Err(error) = std::fs::remove_file(&at_launch) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        }
        let before: Vec<String> = storage
            .load()
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        let (status, _, body) = post_create_raw(&state, request).await;
        let launched: Vec<Instance> = std::fs::read(&at_launch)
            .map(|rows| serde_json::from_slice(&rows).unwrap())
            .unwrap_or_default();
        let from = parent.clone();
        let intent = crate::session::ResumeIntent::Fork { from };
        let fork = launched
            .iter()
            .find(|row| !before.contains(&row.id) && row.resume_intent == intent);
        let ok = match (want, fork) {
            (Refused(says), None) => {
                status == StatusCode::BAD_REQUEST
                    && body["error"] == "fork_unsupported"
                    && body["message"].as_str().is_some_and(|m| m.contains(says))
                    && storage.load().unwrap().len() == before.len()
            }
            (Host, Some(fork)) => !fork.is_sandboxed(),
            (Boxed, Some(fork)) => fork.sandbox_info.as_ref().is_some_and(|sandbox| {
                sandbox.image == "source:1"
                    && sandbox.extra_env == Some(vec!["FOO=bar".into()])
                    && sandbox.before_start_hook_env == ["HOOK=1"]
                    && sandbox.container_name
                        == crate::containers::DockerContainer::generate_name(&fork.id)
                    && fork.resume_binding.as_ref() == Some(&binding)
            }),
            _ => false,
        };
        if !ok {
            problems.push(format!(
                "{field} {parent} {extra}, want {want:?}: {status} {body}"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let path = project.to_str().unwrap();
    let request = serde_json::json!({
        "path": path, "tool": "claude", "view": "terminal", "sandbox": true,
        "fork_from": boxed, "profile": "ghost",
    });
    let (_, _, body) = post_create_raw(&state, request).await;
    assert_eq!(body["error"], "profile_not_found", "{body}");
    assert!(!crate::session::list_profiles()
        .unwrap()
        .contains(&"ghost".to_string()));

    // `aoe add` sends the source's image and env itself, which isn't a request's own choice.
    let _claude = crate::session::test_support::install_login_shell_path_command(
        home.path(),
        "claude",
        "#!/bin/sh\nexit 0\n",
    );
    crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
    let request = serde_json::json!({
        "path": path, "tool": "", "view": "terminal", "profile": "test",
        "cli": {"fork_source": "boxed"},
    });
    let (status, _, body) = post_create_raw(&state, request).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let rows = storage.load().unwrap();
    let fork = rows.iter().find(|row| body["id"] == row.id.as_str());
    assert_eq!(
        fork.unwrap().sandbox_info.as_ref().unwrap().image,
        "source:1"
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
        inst.runtime = crate::session::View::Structured;
        inst
    };
    let mut terminal_wrapper = mk("claude-wrapper-terminal", Some("claude-acct"));
    terminal_wrapper.runtime = crate::session::View::Terminal;
    let mut builtin = mk("claude-builtin", None);
    builtin.tool = "claude".into();
    let mut boxed_wrapper = mk("claude-wrapper-sandboxed", None);
    boxed_wrapper.tool = "claude-acct".into();
    boxed_wrapper.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
    let mut boxed_builtin = mk("claude-builtin-sandboxed", None);
    boxed_builtin.tool = "claude".into();
    boxed_builtin.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
    let mut boxed_switched = mk("codex-switched-to-claude-sandboxed", Some("claude"));
    boxed_switched.tool = "codex".into();
    boxed_switched.sandbox_info = Some(crate::session::test_support::sandbox_fixture());
    let state = crate::server::test_support::build_test_app_state(vec![
        mk("named-agent", Some("acp-helper")),
        mk("tool-only", None),
        mk("claude-wrapper", Some("claude-acct")),
        terminal_wrapper,
        builtin,
        boxed_wrapper,
        boxed_builtin,
        boxed_switched,
    ]);

    for taken_over in [false, true] {
        let _takeover = taken_over.then(claude_takeover);
        let response = list_sessions(
            axum::extract::State(state.clone()),
            axum::extract::Query(ListSessionsQuery {
                state: None,
                profile: None,
            }),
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
                ("claude-builtin", true, true),
                ("claude-wrapper-sandboxed", true, true),
                ("claude-builtin-sandboxed", true, true),
                ("codex-switched-to-claude-sandboxed", true, false),
            ],
            "taken over: {taken_over}"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn list_sessions_is_incomplete_while_a_stored_row_cannot_be_read() -> anyhow::Result<()> {
    let _guard = crate::session::test_support::isolate_app_dir();
    let state = crate::server::test_support::build_test_app_state(vec![]);
    let storage = Storage::new("main", state.file_watch.clone())?;
    storage.update(|rows, _| {
        rows.push(Instance::new("readable", "/tmp/readable"));
        Ok(())
    })?;
    let readable = std::fs::read(storage.sessions_path())?;
    let mut damaged: Vec<serde_json::Value> = serde_json::from_slice(&readable)?;
    damaged.push(serde_json::json!({"id": 5}));

    for (stored, incomplete) in [(serde_json::to_vec(&damaged)?, true), (readable, false)] {
        std::fs::write(storage.sessions_path(), stored)?;
        let (loaded, metadata) = crate::server::reload::load_profiles_for_reload(&state.file_watch);
        crate::server::reload::reload_state_instances_from_disk(
            &state,
            loaded,
            vec![],
            crate::server::state::StatusSource::DiskOnly,
            0,
            metadata,
            Default::default(),
        )
        .await;
        state.runtime.publish(&state).await?;
        let view = list_sessions_envelope(&state, SessionFilter::default()).await?;
        let envelope = serde_json::to_value(view)?;
        assert_eq!(envelope["sessions"].as_array().map(Vec::len), Some(1));
        assert_eq!(envelope["incomplete"], incomplete);
    }
    Ok(())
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
            publication_fence: crate::session::status_change::PublicationFence::capture(),
            restores_prior: false,
            boot_seed: false,
        })
        .expect("the waiter must be subscribed before the transition");

    let result = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .expect("the broadcast must resolve before the fallback timeout");
    assert_eq!(result.map(|i| i.status), Some(Status::Waiting));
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
    parent.runtime = crate::session::View::Structured;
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
    parent.runtime = crate::session::View::Structured;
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

/// Every host request is refused by name. A create that names no choice is sandboxed, and
/// fails without a runtime instead of falling back to the host.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_required_refuses_host_creation_and_never_falls_back() {
    let home = tempfile::tempdir().unwrap();
    let _app = crate::session::test_support::isolate_app_dir_at(home.path());
    let _runtime = crate::session::test_support::failing_container_runtime(home.path());
    let agents = crate::tmux::AgentAvailabilityGuard::capture();
    agents.seed("claude", true);
    crate::session::update_config(|config| config.sandbox.required = true).unwrap();
    crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = crate::server::test_support::build_test_app_state(Vec::new());
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for (case, extra, want) in [
        ("REST", serde_json::json!({}), "sandbox_required"),
        (
            "--no-sandbox",
            serde_json::json!({ "cli": { "no_sandbox": true } }),
            "sandbox_required",
        ),
        (
            "CLI without a flag",
            serde_json::json!({ "cli": {} }),
            "sandbox_unavailable",
        ),
    ] {
        let mut body = serde_json::json!({
            "path": "", "scratch": true, "tool": "claude", "profile": "test", "view": "terminal",
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (_, bytes) = post_create_bytes(&state, body).await;
        let answer: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(answer["error"], want, "{case}: {answer}");
        assert!(state.instances.read().await.is_empty(), "{case}");
    }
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
    assert_eq!(row.runtime, crate::session::View::Terminal);
    assert_eq!(row.status, crate::session::Status::Stopped);
}

#[test]
fn create_sources_are_mutually_exclusive() {
    for (view, import, raw_fork, row_fork, conflicts) in [
        ("structured", Some("import"), Some("parent"), None, true),
        ("structured", Some("import"), None, Some("row"), true),
        ("structured", None, Some("parent"), Some("row"), true),
        ("structured", None, None, Some("row"), false),
        ("structured", None, Some(" "), Some("row"), true),
        ("structured", Some(" "), None, Some("row"), true),
        ("structured", Some("import"), Some(""), Some(" "), false),
        ("terminal", Some("import"), Some(" "), None, false),
    ] {
        let body = create_body_from_json(serde_json::json!({
            "path": "/tmp/p", "tool": "claude", "view": view, "import_acp_session_id": import,
            "fork_from": raw_fork, "fork_session_id": row_fork,
        }));
        assert_eq!(create_body_has_conflicting_sources(&body), conflicts);
    }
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
            "fork that would launch another agent",
            anyhow::Error::from(
                crate::session::fork::ensure_child_matches_parent_agent(Some("claude"), "codex")
                    .unwrap_err(),
            )
            .context("build instance"),
            (
                "fork_unsupported",
                "Nothing to fork: the new session would launch agent 'codex', but the parent \
                 session runs agent 'claude', and a fork can only carry a conversation from the \
                 agent that recorded it."
                    .into(),
            ),
        ),
        (
            "fork whose conversation is gone",
            anyhow::Error::from(crate::session::conversation_carry::ForkCopyRefusal::Missing)
                .context("launch"),
            (
                "fork_unsupported",
                "No session was created, because the source session's sandbox has no file for \
                 this conversation. Fork a session that still has the conversation."
                    .into(),
            ),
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
async fn tied_rename_preserves_a_blocked_conversation_and_its_checkout() -> anyhow::Result<()> {
    use crate::acp::establishment::EstablishmentBlockReason;

    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let (main, repo) = crate::git::test_support::init_repo();
    let root = tempfile::tempdir()?;
    let checkout = root.path().join("same-leaf");
    crate::git::GitWorktree::new(main.path().to_path_buf())?
        .create_worktree("feature", &checkout, true, None)?;

    let storage = Storage::new_unwatched("default")?;
    let mut row = Instance::new("Before", &format!("{}/", checkout.display()));
    row.source_profile = "default".into();
    row.runtime = crate::session::View::Structured;
    row.status = Status::Stopped;
    row.acp_session_id = Some("retained".into());
    row.worktree_info = Some(worktree("feature", main.path().to_string_lossy(), None));
    let attempt = row.arm_acp_establishment(&storage, None)?;
    row.block_acp_establishment(&storage, &attempt, EstablishmentBlockReason::Rejected)?;
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let before = storage.load_instances_complete()?.remove(0);
    let bytes = std::fs::read(storage.sessions_path())?;
    state.acp_supervisor.test_insert_worker(&before.id).await;

    let rename = |title: &str, rename_branch| {
        rename_session(
            State(state.clone()),
            Path(before.id.clone()),
            cli_rename_test_headers(),
            Ok(Json(RenameSessionBody {
                title: Some(title.into()),
                group: None,
                profile: None,
                rename_branch,
                cli: Some(crate::daemon::CliRenameOptions {
                    expected_profile: "default".into(),
                    branch: None,
                }),
            })),
        )
    };
    let declined = rename("Moved Worktree", true).await.into_response();
    let refused = assert_response_status(declined, StatusCode::CONFLICT, "unsafe move").await;
    assert_eq!(
        refused.headers()[crate::daemon::ERROR_CODE_HEADER],
        crate::daemon::ApiErrorCode::WorktreeEditConflict.as_str()
    );
    assert_eq!(std::fs::read(storage.sessions_path())?, bytes);
    assert!(state.acp_supervisor.is_running(&before.id).await);
    assert!(checkout.is_dir());
    assert!(!root.path().join("moved-worktree").exists());
    assert!(repo
        .find_branch("moved-worktree", git2::BranchType::Local)
        .is_err());
    let retained = storage.load_instances_complete()?.remove(0);
    assert_eq!(retained.acp_establishment, before.acp_establishment);

    let renamed = rename("Same Leaf!", false).await.into_response();
    assert_response_status(renamed, StatusCode::OK, "title-only rename").await;
    assert!(state.acp_supervisor.is_running(&before.id).await);
    let after = storage.load_instances_complete()?.remove(0);
    assert_eq!(after.title, "Same Leaf!");
    assert_eq!(after.project_path, before.project_path);
    assert_eq!(after.acp_establishment, before.acp_establishment);
    assert_eq!(after.acp_session_id, before.acp_session_id);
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
            inst.runtime = crate::session::View::Structured;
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
            _ = rename_session(
                State(state.clone()),
                Path(case.id.to_string()),
                Default::default(),
                Ok(Json(RenameSessionBody {
                    title: Some(case.new_title.to_string()),
                    group: None,
                    profile: None,
                    rename_branch: false,
                    cli: None,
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
            inst.runtime = crate::session::View::Structured;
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
            _ = set_worktree_name(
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
            inst.runtime = crate::session::View::Structured;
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

/// The same gap for the explicit structured start, which flips the live row to `Idle`.
#[tokio::test]
async fn start_session_notifies_plugins() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = Instance::new("start-notify", "/tmp/aoe-start-notify");
    inst.runtime = crate::session::View::Structured;
    inst.source_profile = "default".to_string();
    inst.status = Status::Stopped;
    inst.acp_session_id = Some("retained-start-notify".into());
    inst.resume_intent = crate::session::ResumeIntent::Use("retained-start-notify".into());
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

#[tokio::test]
#[serial_test::serial]
async fn ordinary_purge_reports_the_kept_worktree_after_an_expired_attach_reservation(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir()?)?;
    let (main, _) = crate::git::test_support::init_repo();
    let holder = tempfile::tempdir()?;
    let path = holder.path().join("checkout");
    crate::git::GitWorktree::new(main.path().into())?
        .create_worktree("feature", &path, true, None)?;
    let mut row = Instance::new("Kept checkout", path.to_str().unwrap());
    row.source_profile = "default".into();
    row.worktree_info = Some(crate::session::WorktreeInfo {
        branch: "feature".into(),
        main_repo_path: main.path().to_str().unwrap().into(),
        managed_by_aoe: true,
        created_at: crate::time::Timestamp::now(),
        base_branch: None,
    });
    row.try_acquire_lifecycle_reservation(
        crate::session::LifecycleOperation::Attach,
        Instance::LIFECYCLE_RESERVATION_TTL,
        crate::time::Timestamp::now() - crate::time::Duration::days(1),
    )?;
    let id = row.id.clone();
    let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
    let response = assert_response_status(
        delete_session(State(state), Path(id), None)
            .await
            .into_response(),
        StatusCode::OK,
        "ordinary purge",
    )
    .await;
    let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
    let PurgeOutcome::Deleted { messages, .. } = serde_json::from_slice(&bytes)? else {
        anyhow::bail!("ordinary purge did not return a deletion receipt");
    };
    assert!(messages
        .iter()
        .any(|message| message.ends_with(path.to_str().unwrap())));
    assert!(path.join(".git").exists());
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn abandon_receipt_reports_both_paths_without_touching_either_checkout() -> anyhow::Result<()>
{
    let _home = crate::session::test_support::isolate_app_dir();
    let root = tempfile::tempdir()?;
    let row =
        crate::session::attach_project::test_support::prepare_unverifiable_attachment(root.path());
    let (old, moved) = row.pending_attach_move.as_ref().unwrap().paths();
    let occupant = crate::session::AnchoredDir::open_traversal(old)?;
    let id = row.id.clone();
    let expected = [old.to_path_buf(), moved.to_path_buf()];
    let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
    let response = assert_response_status(
        delete_session(
            State(state),
            Path(id),
            Some(Json(DeleteSessionBody {
                cleanup_intent: Some(crate::daemon::CleanupIntent {
                    keep_container: true,
                    ..Default::default()
                }),
                ..Default::default()
            })),
        )
        .await
        .into_response(),
        StatusCode::OK,
        "abandon pending attachment",
    )
    .await;
    let bytes = axum::body::to_bytes(response.into_body(), 8192).await?;
    let PurgeOutcome::Deleted { messages, .. } = serde_json::from_slice(&bytes)? else {
        anyhow::bail!("abandon did not return a deletion receipt");
    };
    for path in &expected {
        assert!(messages
            .iter()
            .any(|message| message.ends_with(path.to_str().unwrap())));
    }
    assert!(Storage::open_unwatched("default")?.load()?.is_empty());
    assert!(occupant.same_directory(&crate::session::AnchoredDir::open_traversal(&expected[0])?)?);
    assert_eq!(
        std::fs::read_to_string(root.path().join("manually-moved/work"))?,
        "keep"
    );
    assert!(crate::git::GitWorktree::new(root.path().join("incoming"))?.branch_exists("feature")?);
    Ok(())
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
            tool_presentation: None,
            diffs: Vec::new(),
        };
        state
            .acp_event_store
            .record(
                "raw",
                1,
                &crate::acp::state::Event::ToolCallStarted { tool_call },
                &crate::acp::event_sender::EventMetadata::history(),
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
#[serial_test::serial]
async fn queued_send_refuses_a_durable_command_edit_before_ensure() -> anyhow::Result<()> {
    if !crate::tmux::is_tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("queued send", "/tmp");
    row.source_profile = "default".into();
    row.command = "old-command".into();
    row.status = Status::Stopped;
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeLocks);
    let id = row.id.clone();
    let pending = tokio::spawn(async move {
        Box::pin(send_message(
            State(state),
            Path(id),
            Ok(Json(SendMessageRequest {
                message: "do not deliver".into(),
                revive: true,
                recovery_expected: None,
            })),
        ))
        .await
        .into_response()
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered).await??;
    let storage = crate::session::Storage::new_unwatched("default")?;
    storage.update(|rows, _| {
        rows[0].command = "peer-command".into();
        Ok(())
    })?;
    release
        .send(())
        .map_err(|_| anyhow::anyhow!("Ensure exited before release"))?;

    let response = pending.await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = axum::body::to_bytes(response.into_body(), 4096).await?;
    let error: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(error["error"], "lifecycle_superseded", "{error}");
    let stored = storage.load()?;
    assert_eq!(stored[0].command, "peer-command");
    assert_eq!(stored[0].lifecycle_generation, row.lifecycle_generation);
    assert!(stored[0].lifecycle_reservation.is_none());
    Ok(())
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
            recovery_expected: None,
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
            container_runtime: None,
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
            inst.source_profile = "default".into();
            let id = inst.id.clone();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![inst.clone()],
            );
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
                        recovery_expected: None,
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
            container_runtime: None,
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
                    recovery_expected: None,
                })),
            )
            .await
            .into_response(),
        };
        let spawned = session.exists();
        _ = session.kill();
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
        inst.runtime = crate::session::View::Structured;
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
            None,
            StatusCode::NOT_FOUND,
        ),
        (
            "running structured, purged",
            Status::Running,
            true,
            None,
            StatusCode::NOT_FOUND,
        ),
        (
            "running structured, no conversation selected",
            Status::Running,
            true,
            Some(false),
            StatusCode::CONFLICT,
        ),
        (
            "running, archived on disk",
            Status::Running,
            false,
            Some(true),
            StatusCode::CONFLICT,
        ),
        (
            "running, purged",
            Status::Running,
            false,
            None,
            StatusCode::NOT_FOUND,
        ),
    ];
    for (label, status, structured, archived_on_disk, want) in cases {
        let mut inst = Instance::new("stale-cache", "/tmp/aoe-4116-stale");
        inst.source_profile = profile.to_string();
        inst.status = status;
        if structured {
            inst.runtime = crate::session::View::Structured;
        }
        let id = inst.id.clone();
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|rows, _| {
                *rows = archived_on_disk
                    .map(|archived| {
                        let mut peer = inst.clone();
                        if archived {
                            peer.archive();
                        }
                        peer
                    })
                    .into_iter()
                    .collect();
                Ok(())
            })
            .unwrap();
        let stored_without_selection = structured && archived_on_disk == Some(false);
        if stored_without_selection {
            inst.acp_session_id = Some("cached-selection".to_string());
        }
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
        if stored_without_selection {
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], "conversation_establishment_refused");
        }
        assert_eq!(state.instances.read().await[0].status, status, "{label}");
    }
}

/// The HTTP send boundary strips terminal control bytes from captured snippets before tmux input.
#[tokio::test]
#[serial_test::serial]
async fn send_strips_bracketed_paste_escape_from_captured_snippet() {
    assert_send_delivers_captured_snippet(false).await;
}

#[tokio::test]
#[serial_test::serial]
async fn fresh_send_uses_peer_launch_committed_before_admission() {
    assert_send_delivers_captured_snippet(true).await;
}

async fn assert_send_delivers_captured_snippet(peer_committed: bool) {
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
    let received = project.path().join("received");
    let reader = "exec cat > received";
    let created = crate::tmux::tmux_command()
        .args([
            "new-session",
            "-d",
            "-s",
            &pane,
            "-c",
            project.path().to_str().unwrap(),
            reader,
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
    let cached_generation = inst.lifecycle_generation;
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    if peer_committed {
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows[0].lifecycle_generation += 1;
                rows[0].command = "cat".into();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            state.instances.read().await[0].lifecycle_generation,
            cached_generation
        );
    }
    let response = send_message(
        State(state),
        Path(id),
        Ok(Json(SendMessageRequest {
            message: "Captured snippet: prefix\x1b[200~code 雪\x1b[201~following text".to_string(),
            revive: peer_committed,
            recovery_expected: None,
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
    let expected = "Captured snippet: prefixcode 雪following text\n";
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let delivered = std::fs::read_to_string(&received).unwrap_or_default();
        if delivered == expected {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "reader received {delivered:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn send_refuses_a_draft_without_stamping_input_recency() -> anyhow::Result<()> {
    check_input_refusal("claude", "❯", false).await
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn send_refuses_an_unreadable_input_without_stamping_input_recency() -> anyhow::Result<()> {
    // Antigravity has no dialog callback. Claude has one, but losing its rule-backed
    // input must still report the capture failure rather than a missing terminal.
    check_input_refusal("antigravity", ">", true).await?;
    check_input_refusal("claude", "❯", true).await
}

#[cfg(unix)]
async fn check_input_refusal(tool: &str, prompt: &str, unreadable: bool) -> anyhow::Result<()> {
    use crate::tmux::test_helpers::{
        only_pane_id, wait_for_pane_command, TmuxTestSession, INPUT_BOX_SCRIPT,
    };
    if !crate::tmux::test_helpers::tmux_available() {
        crate::test_require::skip_or_fail("tmux not available");
        return Ok(());
    }
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = make_test_instance();
    inst.source_profile = "default".into();
    inst.tool = tool.to_owned();
    assert!(inst.blocked_markers().is_empty());
    let id = inst.id.clone();
    let before = inst.last_accessed_at;
    let storage = Storage::new_unwatched("default")?;
    storage.update(|rows, _| {
        rows.push(inst.clone());
        Ok(())
    })?;
    let name = crate::tmux::Session::generate_name(&id, &inst.title);
    let _pane_guard = TmuxTestSession::from_name(&name);
    let script = INPUT_BOX_SCRIPT.replace('❯', prompt);
    let draft = format!("{prompt} half typed");
    let mut args: Vec<_> = ["new-session", "-d", "-s", &name, "sh", "-c", &script]
        .map(str::to_owned)
        .into();
    crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
    assert!(crate::tmux::tmux_command().args(args).status()?.success());
    let pane = only_pane_id(&name);
    wait_for_pane_command(&pane, "cat");
    let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let tmux = crate::tmux::Session::from_name(&name);
    assert!(crate::tmux::tmux_command()
        .args(["send-keys", "-t", &pane, "-l", "half typed"])
        .status()?
        .success());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !tmux.try_capture_pane_in(&pane, 0)?.contains(&draft) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the draft never appeared"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let send = || {
        send_message(
            State(state.clone()),
            Path(id.clone()),
            Ok(Json(SendMessageRequest {
                message: "automation".into(),
                revive: false,
                recovery_expected: None,
            })),
        )
    };
    assert_eq!(
        inst.input_line_of(&tmux.try_capture_pane_in(&pane, 0)?),
        crate::tmux::InputLine::Draft
    );
    let failed = unreadable.then(|| crate::tmux::test_helpers::fail_input_captures(&pane));
    if unreadable {
        // Expire the very first tmux read while the pane and draft are still live.
        let expired = crate::tmux::TmuxCommandDeadline::until(std::time::Instant::now());
        assert_eq!(
            inst.input_line_in(&tmux, &pane, &expired),
            crate::tmux::InputLine::Unreadable
        );
        let mut no_rule = inst.clone();
        no_rule.tool = "no-input-line-rule".into();
        assert!(!no_rule.has_input_line_rule());
        assert_eq!(
            no_rule.input_line_in(&tmux, &pane, &expired),
            crate::tmux::InputLine::Unknown
        );
        assert_eq!(
            no_rule.wait_for_input_line_unless(
                &tmux,
                &pane,
                std::time::Duration::ZERO,
                None::<fn(&str) -> Option<()>>
            ),
            crate::tmux::InputLineWait::Cleared
        );
    }
    let response = send().await.into_response();
    drop(failed);
    let code = if unreadable {
        crate::daemon::ApiErrorCode::InputLineUnreadable
    } else {
        crate::daemon::ApiErrorCode::InputLineBusy
    };
    let [(header, value)] = code.header();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.headers().get(header).and_then(|v| v.to_str().ok()),
        Some(value)
    );
    assert_eq!(
        storage.load_instances_complete()?[0].last_accessed_at,
        before
    );
    let body = axum::body::to_bytes(response.into_body(), 4096).await?;
    let error: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(error["error"], code.as_str());
    if unreadable {
        assert_eq!(error["message"], crate::tmux::InputLine::UNREADABLE_MESSAGE);
    }
    let screen = tmux.try_capture_pane_in(&pane, 0)?;
    assert!(
        screen.contains(&draft) && !screen.contains("automation"),
        "{screen}"
    );

    assert!(crate::tmux::tmux_command()
        .args(["send-keys", "-t", &pane, "C-u"])
        .status()?
        .success());
    assert_eq!(send().await.into_response().status(), StatusCode::OK);
    assert!(storage.load_instances_complete()?[0].last_accessed_at > before);
    Ok(())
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
                recovery_expected: None,
            })),
        )
        .await
        .into_response();
        _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &pane])
            .output();
        crate::tmux::test_helpers::settle_server();
        assert_eq!(response.status(), want, "stored_row={stored_row}");
        if stored_row {
            assert!(storage.load().unwrap()[0].is_archived());
        }
    }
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
        inst.runtime = crate::session::View::Structured;
        crate::server::test_support::select_retained_for_test(&mut inst);
        let selection = inst.resume_intent.clone();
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
            project_current(&state).await?[0]
                .agent_profile
                .clear_aliases,
            ["/clear"]
        );
        let response = rename_session(
            State(state.clone()),
            Path(id.to_string()),
            Default::default(),
            Ok(Json(RenameSessionBody {
                title: profile.is_none().then(|| "After".to_string()),
                group: None,
                profile: profile.map(str::to_string),
                rename_branch: false,
                cli: None,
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
            assert_eq!(
                project_current(&state).await?[0]
                    .agent_profile
                    .clear_aliases,
                ["/new"]
            );
            let classified = state
                .session_service
                .agent_profile(id, Some("/new"))
                .await
                .unwrap();
            assert_eq!(classified.agent, "bridge");
            assert!(classified.execution.is_clear_command("/new"));
            assert!(!classified.execution.is_clear_command("/clear"));
            let moved = Storage::open_reference("rename-target")?
                .load_instances_complete()?
                .into_iter()
                .find(|row| row.id == id)
                .expect("canonical row moved to the target profile");
            assert_eq!(moved.resume_intent, selection);
        }
    }
    Ok(())
}

/// #4919: a worker whose retirement is not proven blocks the profile move, and so does
/// `sandbox.required`, which would refuse a host worker's restart.
#[tokio::test]
#[serial_test::serial]
async fn rename_session_refuses_profile_move_that_cannot_restart_the_worker() -> anyhow::Result<()>
{
    for (required, error) in [
        (false, "worker_shutdown_failed"),
        (true, "sandbox_required"),
    ] {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("Before", "/tmp/stopping");
        inst.id = "stopping".into();
        inst.source_profile = "rename-source".into();
        inst.status = Status::Idle;
        inst.runtime = crate::session::View::Structured;
        let state = crate::server::test_support::build_test_app_state(vec![inst.clone()]);
        let source = Storage::new("rename-source", state.file_watch.clone())?;
        source.update(|rows, _| {
            *rows = vec![inst];
            Ok(())
        })?;
        let target = Storage::new("rename-target", state.file_watch.clone())?;
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        if required {
            state.acp_supervisor.test_insert_worker("stopping").await;
            crate::session::update_config(|c| c.sandbox.required = true)?;
        } else {
            state.acp_supervisor.test_hold_stopping("stopping");
        }

        let body = RenameSessionBody {
            title: None,
            group: None,
            profile: Some("rename-target".into()),
            rename_branch: false,
            cli: None,
        };
        let id = Path("stopping".to_string());
        let response = rename_session(State(state.clone()), id, Default::default(), Ok(Json(body)));
        let response = response.await.into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["error"], error);
        assert!(source.load()?.iter().any(|row| row.id == "stopping"));
        assert!(target.load()?.is_empty());
        assert_eq!(state.acp_supervisor.is_running("stopping").await, required);
    }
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

/// The edit removes the container of the runtime the session has on record, whatever runtime is
/// configured now, so that is the one to ask about the only copy.
#[tokio::test]
#[serial_test::serial]
#[cfg(unix)]
async fn a_recovered_worktree_edit_keeps_a_recorded_container_with_the_only_copy(
) -> anyhow::Result<()> {
    use crate::session::{test_support, ContainerRuntimeName};
    let _home = test_support::isolate_app_dir();
    let _tie = test_support::TieWorkdirToNameGuard::set(false);
    for (record, only_copy) in [("pin", true), ("launch", true), ("launch", false)] {
        let case = format!("{record}, only copy: {only_copy}");
        let (root, mut row, _moved, original_mount) = moved_worktree_fixture()?;
        let apple = test_support::FakeAppleContainer::new(root.path());
        apple.create_old(&row.id, false, !only_copy, &[]);
        let _docker = test_support::install_login_shell_path_command(
            root.path(),
            "docker",
            "#!/bin/sh\necho 'Error: No such container' >&2\nexit 1\n",
        );
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = ContainerRuntimeName::Docker;
        })?;
        let (mut pin, _) = test_support::fake_sandbox_pin(root.path(), "old-container", 0, "");
        pin.runtime.kind = ContainerRuntimeName::AppleContainer;
        pin.runtime.program = root.path().join("bin/container");
        let (dev, ino) = crate::process::metadata_identity(&original_mount);
        row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "container_id": (record == "pin").then_some("old-container"),
            "image": "fixture", "container_name": "fixture",
            "workspace_root_identity": { "dev": dev, "ino": ino },
        }))?);
        row.runtime = crate::session::View::Structured;
        if record == "pin" {
            row.sandbox_pin = Some(pin);
        } else {
            let mut value = serde_json::to_value(&row)?;
            value["sandbox_launch"] = serde_json::json!({"launch_id": "launch-1", "container": {
                "runtime": pin.runtime, "name": "old-container", "id": "old-container",
                "mounts": [], "shadow_mounts": [],
            }});
            value["sandbox_launch"]["container"]["runtime"]["cwd"] = "/deleted/since".into();
            let source_profile = std::mem::take(&mut row.source_profile);
            row = serde_json::from_value(value)?;
            row.source_profile = source_profile;
        }
        let (id, recorded) = (row.id.clone(), row.project_path.clone());
        let (_storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let body = SetWorktreeNameBody {
            name: "renamed".into(),
            rename_branch: true,
            expected_profile: Some("default".into()),
        };
        let response = set_worktree_name(State(state), Path(id), Ok(Json(body)))
            .await
            .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(
            apple.calls("delete").is_empty(),
            only_copy,
            "{case}: {body}"
        );
        if !only_copy {
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            continue;
        }
        assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
        let told = body["message"].as_str().unwrap_or_default();
        for step in [recorded.as_str(), "container cp ", "container delete "] {
            assert!(told.contains(step), "{case}, {step}: {body}");
        }
    }
    Ok(())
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
    row.runtime = crate::session::View::Structured;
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
            row.runtime = crate::session::View::Structured;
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

fn cli_rename_test_headers() -> axum::http::HeaderMap {
    [(
        axum::http::HeaderName::from_static(crate::daemon::RUNTIME_EPOCH_HEADER),
        axum::http::HeaderValue::from_static("direct-handler"),
    )]
    .into_iter()
    .collect()
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn cli_rename_requires_a_current_epoch_but_legacy_rename_does_not() -> anyhow::Result<()> {
    use crate::daemon::{ApiErrorCode, ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER};
    use tower::ServiceExt;

    let _home = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("Before", "/tmp/cli-rename-epoch");
    row.source_profile = "default".into();
    let state = crate::server::test_support::build_test_app_state_with_policy(
        vec![row.clone()],
        vec!["localhost".into()],
        Vec::new(),
        None,
    );
    let storage = Storage::new_unwatched("default")?;
    storage.update(|rows, _| {
        rows.push(row.clone());
        Ok(())
    })?;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let app = crate::server::test_support::build_router_for_test(state);
    let unchanged = std::fs::read(storage.sessions_path())?;
    for (cli, epoch) in [(true, None), (true, Some("old-epoch")), (false, None)] {
        let mut request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/api/sessions/{}", row.id))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .extension(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::UnixOwner {
                    uid: nix::unistd::geteuid().as_raw(),
                },
            ));
        if let Some(epoch) = epoch {
            request = request.header(RUNTIME_EPOCH_HEADER, epoch);
        }
        let mut body = serde_json::json!({"title":"After"});
        if cli {
            body["cli"] = serde_json::json!({"expected_profile":"default"});
        }
        let response = app
            .clone()
            .oneshot(request.body(axum::body::Body::from(body.to_string()))?)
            .await?;
        if cli {
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.headers()[ERROR_CODE_HEADER],
                ApiErrorCode::RuntimeEpochMismatch.as_str()
            );
            assert_eq!(std::fs::read(storage.sessions_path())?, unchanged);
        } else {
            assert_response_status(response, StatusCode::OK, "legacy rename without epoch").await;
            assert_eq!(storage.load()?[0].title, "After");
        }
    }
    Ok(())
}

async fn explicit_branch_edit(
    state: &Arc<AppState>,
    id: &str,
    profile: &str,
    branch: &str,
) -> axum::response::Response {
    rename_session(
        State(state.clone()),
        Path(id.to_owned()),
        cli_rename_test_headers(),
        Ok(Json(RenameSessionBody {
            title: Some("New title".into()),
            group: Some("next/group".into()),
            profile: None,
            rename_branch: false,
            cli: Some(crate::daemon::CliRenameOptions {
                expected_profile: profile.into(),
                branch: Some(branch.into()),
            }),
        })),
    )
    .await
    .into_response()
}

fn explicit_branch_fixture(root: &std::path::Path) -> anyhow::Result<(git2::Repository, Instance)> {
    let main = root.join("repo");
    let path = root.join("fixed");
    let repo = git2::Repository::init(&main)?;
    let signature = git2::Signature::now("Test", "test@example.com")?;
    let tree = repo.find_tree(repo.index()?.write_tree()?)?;
    repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
    crate::git::GitWorktree::new(main.clone())?.create_worktree("old", &path, true, None)?;
    std::fs::write(path.join("uncommitted"), b"keep")?;
    let mut row = Instance::new("Old title", path.to_str().unwrap());
    row.source_profile = "default".into();
    row.status = Status::Running;
    row.worktree_info = Some(worktree("old", main.to_string_lossy().into_owned(), None));
    Ok((git2::Repository::open(path)?, row))
}

#[tokio::test]
#[serial_test::serial]
async fn explicit_rename_fences_profile_and_preserves_checkout_for_a_running_session(
) -> anyhow::Result<()> {
    use crate::daemon::{ApiErrorCode, ERROR_CODE_HEADER};

    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let root = tempfile::tempdir()?;
    let (checkout, row) = explicit_branch_fixture(root.path())?;
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row.clone()]);
    let before = std::fs::read(storage.sessions_path())?;
    let head = checkout.head()?.target();
    let repo_path = root.path().join("repo");
    let repo = git2::Repository::open(&repo_path)?;
    let commit = checkout.head()?.peel_to_commit()?;
    repo.branch("occupied", &repo.find_commit(commit.id())?, false)?;
    let other = Storage::new_unwatched("peer")?;
    let peer = Instance::new("Peer", &format!("{}/.", row.project_path));
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    for (profile, branch, code, shared) in [
        ("peer", "new", ApiErrorCode::ProfileMismatch, false),
        ("default", "new", ApiErrorCode::RenameBranchShared, true),
        (
            "default",
            "bad name",
            ApiErrorCode::RenameBranchInvalid,
            false,
        ),
        (
            "default",
            "-option",
            ApiErrorCode::RenameBranchInvalid,
            false,
        ),
        (
            "default",
            "bad..name",
            ApiErrorCode::RenameBranchInvalid,
            false,
        ),
        (
            "default",
            "refs/heads/",
            ApiErrorCode::RenameBranchInvalid,
            false,
        ),
        (
            "default",
            "occupied",
            ApiErrorCode::RenameBranchExists,
            false,
        ),
    ] {
        other.update(|rows, _| {
            *rows = shared.then(|| peer.clone()).into_iter().collect();
            Ok(())
        })?;
        let response = explicit_branch_edit(&state, &row.id, profile, branch).await;
        assert_eq!(response.status(), code.status(), "{branch}");
        assert_eq!(response.headers()[ERROR_CODE_HEADER], code.as_str());
        assert_eq!(std::fs::read(storage.sessions_path())?, before);
        assert_eq!(checkout.head()?.shorthand()?, "old");
    }
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&repo_path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let external = root.path().join("external-git");
    let external = external.to_str().unwrap();
    git(&["worktree", "add", "--force", external, "old"]);
    let refusal = explicit_branch_edit(&state, &row.id, "default", "new").await;
    assert_eq!(
        refusal.headers()[ERROR_CODE_HEADER],
        ApiErrorCode::RenameBranchShared.as_str()
    );
    assert_eq!(
        git2::Repository::open(external)?.head()?.shorthand()?,
        "old"
    );
    git(&["worktree", "remove", external]);
    git(&["remote", "add", "origin", "."]);
    git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/old",
    ]);
    let refusal = explicit_branch_edit(&state, &row.id, "default", "new").await;
    assert_eq!(
        refusal.headers()[ERROR_CODE_HEADER],
        ApiErrorCode::RenameBranchProtected.as_str()
    );
    git(&["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(checkout.head()?.shorthand()?, "old");
    assert!(checkout
        .find_branch("new", git2::BranchType::Local)
        .is_err());
    let hold = crate::server::alias_io::held::Hold::install("default", "rename-branch-claims");
    let unavailable = explicit_branch_edit(&state, &row.id, "default", "team/next").await;
    hold.wait_entered();
    assert_eq!(
        unavailable.headers()[ERROR_CODE_HEADER],
        ApiErrorCode::RenameNotApplied.as_str()
    );
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(checkout.head()?.shorthand()?, "old");
    hold.release();
    crate::server::alias_io::wait_idle_for_test("default");
    for expected in [Some("team/next"), None] {
        let response = explicit_branch_edit(&state, &row.id, "default", "team/next").await;
        let response = assert_response_status(response, StatusCode::OK, "explicit rename").await;
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["outcome"]["cli"]["new_branch"].as_str(), expected);
        assert!(body["outcome"]["cli"].get("new_path").is_none());
        assert_eq!(body["title"], "New title");
        assert_eq!(body["group_path"], "next/group");
        assert_eq!(body["project_path"], row.project_path);
        assert_eq!(body["branch"], "team/next");
    }
    assert_eq!(checkout.head()?.shorthand()?, "team/next");
    assert_eq!(checkout.head()?.target(), head);
    assert_eq!(
        std::fs::read(root.path().join("fixed/uncommitted"))?,
        b"keep"
    );
    let durable = storage.load()?.pop().unwrap();
    assert_eq!(durable.worktree_info.unwrap().branch, "team/next");
    assert_eq!(durable.title, "New title");
    assert_eq!(durable.group_path, "next/group");
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn explicit_rename_recovers_an_externally_moved_checkout_without_moving_it_again(
) -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let root = tempfile::tempdir()?;
    let (_, row) = explicit_branch_fixture(root.path())?;
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let old = std::path::Path::new(&row.project_path);
    let moved = root.path().canonicalize()?.join("external");
    let info = row.worktree_info.as_ref().unwrap();
    crate::git::GitWorktree::new(info.main_repo_path.clone().into())?.move_worktree(old, &moved)?;
    let before = std::fs::read(storage.sessions_path())?;
    let refused = explicit_branch_edit(&state, &row.id, "default", "-bad").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    let response = explicit_branch_edit(&state, &row.id, "default", "team/next").await;
    let response = assert_response_status(response, StatusCode::OK, "move recovery").await;
    let body: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
    assert!(body["outcome"]["cli"].get("new_path").is_none());
    assert_eq!(
        storage.load()?.pop().unwrap().project_path,
        moved.to_str().unwrap()
    );
    assert_eq!(
        git2::Repository::open(&moved)?.head()?.shorthand()?,
        "team/next"
    );
    assert_eq!(std::fs::read(moved.join("uncommitted"))?, b"keep");
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn cli_tied_rename_refuses_occupied_path_without_retiring_the_worker() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _tie = crate::session::test_support::TieWorkdirToNameGuard::set(true);
    let root = tempfile::tempdir()?;
    let (checkout, mut row) = explicit_branch_fixture(root.path())?;
    row.status = Status::Idle;
    row.runtime = crate::session::View::Structured;
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row.clone()]);
    state.acp_supervisor.test_insert_worker(&row.id).await;
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    std::fs::create_dir(root.path().join("new-title"))?;
    let before = std::fs::read(storage.sessions_path())?;
    let response = rename_session(
        State(state.clone()),
        Path(row.id.clone()),
        cli_rename_test_headers(),
        Ok(Json(RenameSessionBody {
            title: Some("New title".into()),
            group: Some("next/group".into()),
            profile: None,
            rename_branch: true,
            cli: Some(crate::daemon::CliRenameOptions {
                expected_profile: "default".into(),
                branch: None,
            }),
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(state.acp_supervisor.is_running(&row.id).await);
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(checkout.head()?.shorthand()?, "old");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn explicit_rename_releases_stale_sandbox_before_adopting_checkout() -> anyhow::Result<()> {
    use crate::session::test_support::{
        fake_sandbox_pin, isolate_app_dir, missing_container_runtime,
    };

    let _home = isolate_app_dir();
    let (root, mut row, moved, original_mount) = moved_worktree_fixture()?;
    let (_ambient, _) = missing_container_runtime(root.path());
    let (pin, calls) = fake_sandbox_pin(root.path(), "pinned-id", 0, "");
    std::fs::write(&pin.runtime.program, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> runtime-calls\ncase \"$4\" in '{{.Id}}') echo pinned-id;; '{{.State.Running}}') cat runtime-state;; esac\n")?;
    let running = root.path().join("runtime-state");
    std::fs::write(&running, "true")?;
    let (dev, ino) = crate::process::metadata_identity(&original_mount);
    row.sandbox_pin = Some(pin);
    row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
        "enabled": true, "container_id": "pinned-id", "image": "fixture",
        "container_name": "fixture", "workspace_root_identity": { "dev": dev, "ino": ino }
    }))?);
    let id = row.id.clone();
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let before = std::fs::read(storage.sessions_path())?;
    let held = explicit_branch_edit(&state, &id, "default", "new").await;
    assert_response_status(held, StatusCode::CONFLICT, "running sandbox").await;
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    let checkout = git2::Repository::open(&moved)?;
    assert_eq!(checkout.head()?.shorthand()?, "recorded");
    assert!(!std::fs::read_to_string(&calls)?
        .lines()
        .any(|line| line.starts_with("rm ")));

    std::fs::write(&running, "false")?;
    let edited = explicit_branch_edit(&state, &id, "default", "new").await;
    assert_response_status(edited, StatusCode::OK, "stopped sandbox").await;
    assert!(std::fs::read_to_string(&calls)?
        .lines()
        .any(|line| line == "rm -v pinned-id"));
    assert_eq!(storage.load()?[0].project_path, moved.to_str().unwrap());
    assert_eq!(checkout.head()?.shorthand()?, "new");
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn explicit_rename_rolls_back_git_when_registry_write_fails() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let root = tempfile::tempdir()?;
    let (checkout, row) = explicit_branch_fixture(root.path())?;
    let (storage, state) = build_rename_test_state(vec![row.clone()], vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let before = std::fs::read(storage.sessions_path())?;
    let _failure = storage.fail_writes_for_test();
    let response = explicit_branch_edit(&state, &row.id, "default", "new").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(std::fs::read(storage.sessions_path())?, before);
    assert_eq!(checkout.head()?.shorthand()?, "old");
    assert!(checkout
        .find_branch("new", git2::BranchType::Local)
        .is_err());
    assert!(!storage
        .load_with_groups()?
        .1
        .iter()
        .any(|group| group.path == "next/group"));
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
        Default::default(),
        Ok(Json(RenameSessionBody {
            title: Some("New".into()),
            group: None,
            profile: None,
            rename_branch: true,
            cli: None,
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
        cli: None,
    };
    let rejected = rename_session(
        State(state.clone()),
        Path(id.clone()),
        Default::default(),
        Ok(Json(request())),
    )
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
    let response = rename_session(
        State(state.clone()),
        Path(id.clone()),
        Default::default(),
        Ok(Json(request())),
    )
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
    use crate::daemon::ApiErrorCode;
    use crate::session::projects::{self, Project, ProjectScope};
    projects::add(
        "default",
        ProjectScope::Profile,
        Project::new(
            "frontend-alias ",
            added.to_string_lossy(),
            ProjectScope::Profile,
        ),
        false,
    )?;
    projects::add(
        "default",
        ProjectScope::Profile,
        Project::new(
            "frontend-alias",
            main.to_string_lossy(),
            ProjectScope::Profile,
        ),
        false,
    )?;
    let request = |profile: &str| AttachProjectBody {
        project: "frontend-alias ".into(),
        attach_existing_branch: false,
        expected_profile: Some(profile.into()),
    };
    for (profile, status, code) in [
        (
            "other-profile",
            Status::Stopped,
            ApiErrorCode::ProfileMismatch,
        ),
        ("default", Status::Starting, ApiErrorCode::SessionRunning),
    ] {
        state.instances.write().await[0].status = status;
        let refusal = attach_session_project(
            State(state.clone()),
            Path(id.clone()),
            None,
            Ok(Json(request(profile))),
        )
        .await
        .into_response();
        assert_eq!(
            refusal.headers()[crate::daemon::ERROR_CODE_HEADER],
            code.as_str()
        );
        assert!(old.exists());
        assert!(storage.load()?[0].workspace_info.is_none());
        assert!(!crate::git::GitWorktree::new(added.clone())?.branch_exists("attach-branch")?);
    }
    state.instances.write().await[0].status = Status::Stopped;
    use crate::server::principal::Principal;
    for (project, reason) in [
        ("unregistered-project".to_owned(), "Unknown project"),
        (
            root.path().join("not-a-repository").display().to_string(),
            "not a git repository",
        ),
    ] {
        for local in [false, true] {
            let principal = if local {
                Principal::LocalPeer { uid: 1000 }
            } else {
                Principal::TokenHolder
            };
            let response = attach_session_project(
                State(state.clone()),
                Path(id.clone()),
                Some(axum::Extension(principal)),
                Ok(Json(AttachProjectBody {
                    project: project.clone(),
                    ..request("default")
                })),
            )
            .await
            .into_response();
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                "attach_project_refused"
            );
            let body = start_response_json(response).await;
            if local {
                assert!(body["message"].as_str().unwrap().contains(reason), "{body}");
            } else {
                assert_eq!(body["message"], "Project attachment refused");
            }
        }
        assert!(old.exists());
        assert!(storage.load()?[0].workspace_info.is_none());
    }
    let response = attach_session_project(
        State(state.clone()),
        Path(id.clone()),
        None,
        Ok(Json(request("default"))),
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
        Default::default(),
        Ok(Json(RenameSessionBody {
            title: Some("New title".into()),
            group: None,
            profile: None,
            rename_branch: false,
            cli: None,
        })),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(storage.load().unwrap().is_empty());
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

#[tokio::test]
#[serial_test::serial]
async fn group_move_moves_only_the_sessions_the_client_named() -> anyhow::Result<()> {
    use crate::daemon::{ApiErrorCode, GroupLocation, MoveGroupBody};
    use crate::server::test_support::{build_test_app_state, refresh_canonical_metadata_for_test};

    let _home = crate::session::test_support::isolate_app_dir();
    let mut rows: Vec<Instance> = ["One", "Two", "Joining"]
        .iter()
        .map(|title| {
            let mut row = Instance::new(title, &format!("/tmp/group-{title}"));
            row.source_profile = "default".into();
            row.group_path = "team/a".into();
            row
        })
        .collect();
    // A Session that joined while still being created: a membership change, not a busy Session.
    rows[2].status = Status::Creating;
    let ids: Vec<String> = rows[..2].iter().map(|row| row.id.clone()).collect();
    let storage = Storage::new_unwatched("default")?;
    storage.update(|stored, groups| {
        stored.extend(rows.clone());
        groups.push(crate::session::Group::new("a", "team/a"));
        Ok(())
    })?;
    let state = build_test_app_state(rows);
    refresh_canonical_metadata_for_test(&state).await;
    let files = || -> anyhow::Result<_> {
        let groups = storage.sessions_path().with_file_name("groups.json");
        Ok((
            std::fs::read(storage.sessions_path())?,
            std::fs::read(groups)?,
        ))
    };
    let before = files()?;
    let location = |path: &str| GroupLocation {
        profile: "default".into(),
        path: path.into(),
    };
    let send = |source: &str, expected: Vec<String>| {
        crate::server::api::move_group(
            State(state.clone()),
            Ok(Json(MoveGroupBody {
                source: location(source),
                target: location("team/b"),
                expected_session_ids: Some(expected),
            })),
        )
    };
    for source in ["team/a", "team/A"] {
        let response = send(source, ids.clone()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{source}");
        assert_eq!(
            response.headers()["aoe-error-code"],
            ApiErrorCode::GroupMembershipChanged.as_str()
        );
        assert_eq!(files()?, before, "{source}");
    }
    storage.update(|stored, _| {
        stored.truncate(2);
        Ok(())
    })?;
    let mut descending = ids.clone();
    descending.sort_unstable_by(|a, b| b.cmp(a));
    let response = send("team/a", descending).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(storage.load()?.iter().all(|row| row.group_path == "team/b"));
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

#[tokio::test]
async fn list_sessions_projects_pending_approvals_only_for_running_workers() {
    use crate::acp::permissions::build_approval;
    use crate::acp::state::ToolCall;
    use crate::acp::Event;

    let mut inst = Instance::new("pending-approval", "/tmp/pending-approval");
    inst.id = "pending-approval".to_string();
    inst.runtime = crate::session::View::Structured;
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
            tool_presentation: None,
            diffs: Vec::new(),
        },
        Vec::new(),
    );
    let nonce = approval.nonce.0.clone();
    state
        .acp_event_store
        .record(
            &id,
            1,
            &Event::ApprovalRequested { approval },
            &crate::server::test_support::sql_projection_metadata(),
        )
        .expect("record pending approval");

    // Pure snapshot DATA only. Neither map installs a worker nor grants approval I/O.
    let mut workers = std::collections::HashMap::new();
    let response = project_sessions(&state, &workers, &queue_control_states(&state).await)
        .await
        .expect("project canonical sessions");
    assert!(
        response[0].pending_approvals.is_empty(),
        "a pending approval on a non-running worker must not be projected"
    );

    workers.insert(
        id.clone(),
        crate::acp::supervisor::WorkerSnapshot {
            state: crate::daemon::AcpWorkerState::Running,
            start: None,
            native_session_id: None,
        },
    );
    let response = project_sessions(&state, &workers, &queue_control_states(&state).await)
        .await
        .expect("project canonical sessions");
    assert_eq!(
        response[0].pending_approvals,
        vec![PendingApproval {
            nonce,
            tool_name: "shell".to_string(),
            target: "echo hello".to_string(),
            destructive: false,
            choice: false,
            accepted_decision: None,
            retry: false,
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
        inst.runtime = crate::session::View::Structured;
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
        axum::extract::Query(ListSessionsQuery {
            state: None,
            profile: None,
        }),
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

#[tokio::test]
#[serial_test::serial]
async fn a_create_on_the_failover_pool_starts_on_its_first_free_account() {
    let _app = crate::session::test_support::isolate_app_dir();
    let _adapters = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::create_profile("default").unwrap();
    crate::session::create_profile("test").unwrap();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .unwrap();
    crate::session::update_config(|config| {
        for name in ["a", "b"] {
            config
                .session
                .custom_agents
                .insert(name.into(), "claude".into());
            config
                .session
                .agent_detect_as
                .insert(name.into(), "claude".into());
            config
                .session
                .agent_config_dir
                .insert(name.into(), format!("~/{name}"));
        }
        config.acp.rate_limit_failover = true;
        config.acp.rate_limit_prefer_first_account = true;
        config.acp.rate_limit_failover_accounts = vec!["claude".into(), "a".into(), "b".into()];
        config
            .session
            .agent_config_dir
            .insert("claude".into(), "~/.claude".into());
    })
    .unwrap();
    let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_config, _id| {
        Box::pin(async {
            Err::<crate::acp::acp_client::AcpClient, _>(crate::acp::acp_client::AcpError::Spawn(
                "test launcher".into(),
            ))
        })
    });
    let state =
        crate::server::test_support::build_test_app_state_with_launcher(Vec::new(), launcher);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let (project, _repo) = crate::git::test_support::init_repo();
    for dir in [".claude", "a", "b"] {
        std::fs::create_dir_all(dirs::home_dir().unwrap().join(dir)).unwrap();
    }

    let home = std::fs::canonicalize(dirs::home_dir().unwrap()).unwrap();
    let now = crate::time::Timestamp::now().as_millis();
    state.acp_event_store.record_account_limit(
        &home.join(".claude").to_string_lossy(),
        now + 3_600_000,
        "five_hour",
        now,
        false,
    );
    // (requested tool, account it starts on, pinned)
    let mut panes = Vec::new();
    for (requested, tool, pinned) in [("claude", "a", false), ("b", "b", true)] {
        let (status, json) = post_create(
            &state,
            serde_json::json!({ "title": requested, "path": project.path(), "tool": requested, "view": "structured" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        let created = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.title == requested)
            .cloned()
            .expect("created row");
        panes.push(crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&created.id, &created.title),
        ));
        assert_eq!(
            (created.tool.as_str(), created.account_pinned),
            (tool, pinned),
            "{requested}"
        );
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
    crate::session::config::update_config(|config| {
        config.session.default_tool = Some("zzgrok-cli".into());
    })
    .unwrap();
    // (tool, cli, code): a remote client shows only a public code's message.
    for (tool, cli, code) in [
        ("zzgrok-cli", serde_json::json!({}), "agent_unavailable"),
        (
            "",
            serde_json::json!({ "command": "zzgrok-cli" }),
            "agent_unavailable",
        ),
        ("", serde_json::json!({}), "default_agent_unresolved"),
    ] {
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "held", "path": "", "tool": tool, "scratch": true,
                "view": "terminal", "profile": "test", "cli": cli,
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], code, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("comes from dev plugin"), "{body}");
        assert_eq!(
            message.contains("pass --tool <tool>"),
            code == "default_agent_unresolved",
            "{body}"
        );
    }
    assert!(state.instances.read().await.is_empty());
}

/// A featured plugin's agent that is not installed is refused with its install command.
#[tokio::test]
#[serial_test::serial]
async fn create_refuses_an_agent_whose_featured_plugin_is_missing() {
    let _home = crate::session::test_support::isolate_app_dir();
    let dir = tempfile::tempdir().unwrap();
    let index = dir.path().join("featured.toml");
    std::fs::write(
        &index,
        "[plugins.\"acme.zzmissing\"]\nsource = \"gh:acme/zzmissing\"\nversions = {}\nprovides_agents = [\"zzmissing\"]\n",
    )
    .unwrap();
    let _featured =
        crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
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
            "title": "missing", "path": "", "tool": "zzmissing", "scratch": true, "view": "terminal",
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "agent_unavailable");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("aoe plugin install gh:acme/zzmissing"));
    // A command is looked up by its executable's basename.
    for (tool, cli) in [
        ("zzmissing", serde_json::json!({})),
        ("/opt/zzmissing --arg", serde_json::json!({})),
        ("", serde_json::json!({ "command": "zzmissing" })),
        ("", serde_json::json!({ "command": "/opt/zzmissing --arg" })),
        ("", serde_json::json!({ "command": "X=1 zzmissing --arg" })),
        (
            "",
            serde_json::json!({ "command": "X='a b' /opt/zzmissing --arg" }),
        ),
    ] {
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "missing", "path": "", "tool": tool, "scratch": true,
                "view": "terminal", "profile": "test", "cli": cli,
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "agent_unavailable", "{body}");
    }
    crate::session::config::update_config(|config| {
        let agents = &mut config.session.custom_agents;
        agents.insert("blank-command".into(), " ".into());
    })
    .unwrap();
    // A configured default is classified before the view is validated.
    for (default, code, text) in [
        ("zzmissing", "agent_unavailable", "aoe plugin install"),
        ("nope", "default_agent_unresolved", "Unknown tool: nope"),
        (
            "blank-command",
            "default_agent_unresolved",
            "custom agent 'blank-command' has an empty command",
        ),
    ] {
        crate::session::config::update_config(|config| {
            config.session.default_tool = Some(default.into());
        })
        .unwrap();
        let (status, body) = post_create(
            &state,
            serde_json::json!({
                "title": "missing", "path": "", "tool": "", "scratch": true,
                "view": "structured", "profile": "test", "cli": {},
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], code, "{body}");
        assert!(body["message"].as_str().unwrap().contains(text), "{body}");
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
    let _registry = crate::plugin::suggestions::test_support::register_provider();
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
    let live_ids: std::collections::HashSet<&str> = instances
        .iter()
        .map(|instance| instance.id.as_str())
        .collect();
    let links = host
        .with_suggestions_db(|conn, profile| {
            crate::plugin::suggestions::links(conn, profile, &|id| live_ids.contains(id))
        })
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
    let registry = crate::plugin::suggestions::test_support::register_provider();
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
    let _registry = crate::plugin::suggestions::test_support::register_provider();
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
    let _registry = crate::plugin::suggestions::test_support::register_provider();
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
                .expect("read retained events")
                .iter()
                .any(|stored| {
                    matches!(
                        stored.event.as_ref(),
                        crate::acp::Event::AgentStartupError { .. }
                    )
                })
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

pub(crate) async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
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
                _ = std::fs::write(&self.0, "");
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
    assert!(
        support::load_instances_from_disk_for_test("test").is_empty(),
        "failed creation rollback must leave readable metadata without its reserved row"
    );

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
    assert!(
        support::load_instances_from_disk_for_test("test").is_empty(),
        "cancelled creation rollback must remove its row before the key can be retried"
    );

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
    // The test home holds ACP control sockets, which must fit macOS's sockaddr_un.
    let tmp = tempfile::TempDir::new_in("/tmp").unwrap();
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

    crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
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
        // An explicit Structured create keeps the id exact.
        (
            serde_json::json!({ "view": "structured", "import_acp_session_id": " listed " }),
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

    // With the view omitted a padded id is trimmed and imports.
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true).unwrap();
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let body = serde_json::json!({
        "path": project.to_string_lossy(), "tool": "claude", "import_acp_session_id": " listed ",
    });
    let (status, json) = post_create(&state, body).await;
    assert_eq!(status, axum::http::StatusCode::CREATED, "{json}");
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
    selected.runtime = crate::session::View::Structured;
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
        selected.runtime = crate::session::View::Structured;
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
        if let Err(error) = std::fs::remove_file(&calls) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        }
        let mut row = Instance::new(case, project.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.status = Status::Stopped;
        if structured {
            row.runtime = crate::session::View::Structured;
            row.agent_name = Some("claude".into());
            row.mark_idle_dormant();
            row.acp_session_id = Some("retained-recreate-container".into());
            row.resume_intent =
                crate::session::ResumeIntent::Use("retained-recreate-container".into());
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
                container_runtime: None,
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
                .unwrap()
                .iter()
                .any(|stored| {
                    matches!(
                        stored.event.as_ref(),
                        crate::acp::Event::AgentStartupError { .. }
                    )
                })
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
    structured.runtime = crate::session::View::Structured;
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
            .unwrap()
            .iter()
            .any(|stored| {
                matches!(
                    stored.event.as_ref(),
                    crate::acp::Event::AgentStartupError { .. }
                )
            })
    })
    .await;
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
            if let Err(error) = std::fs::remove_file(&calls) {
                assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
            }
            crate::session::config::update_config(|c| {
                c.host_hooks.before_start = hook.map(str::to_string).into_iter().collect();
            })?;
            let mut row = Instance::new("recreate-login", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.status = Status::Stopped;
            if structured {
                row.runtime = crate::session::View::Structured;
                crate::server::test_support::select_retained_for_test(&mut row);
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
                container_runtime: None,
            });
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            if let Some(code) = code.filter(|_| !structured) {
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
                let refused = restart_session(
                    State(state.clone()),
                    Path(row.id.clone()),
                    headers,
                    Ok(Some(Json(crate::daemon::RestartSessionBody {
                        expected_terminal_profile: Some("default".into()),
                        ..Default::default()
                    }))),
                )
                .await;
                assert_eq!(refused.status(), expected, "{case}");
                assert_eq!(
                    refused.headers()[crate::daemon::ERROR_CODE_HEADER],
                    code,
                    "{case}"
                );
            }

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

/// A tool switch replaces the sandbox container, so it is refused before anything stops while
/// that container holds the only copy of the conversation. Recreate container stays allowed.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_tool_switch_keeps_a_container_that_holds_the_only_copy() -> anyhow::Result<()> {
    let home = crate::session::test_support::isolate_app_dir();
    let runtime = crate::session::test_support::FakeAppleContainer::new(home.path());
    // Ends the launch after Recreate container removed the old container.
    runtime.fail_links();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start =
            vec!["echo ANTHROPIC_API_KEY=sk-hook; echo OPENAI_API_KEY=sk-hook".into()];
    })?;
    let project = crate::session::test_support::project_dir(home.path());
    for structured in [false, true] {
        let mut row = Instance::new("only-copy", &project);
        row.source_profile = "default".into();
        row.tool = "claude".into();
        row.status = Status::Stopped;
        row.sandbox_store_generation = 2;
        if structured {
            row.runtime = crate::session::View::Structured;
            crate::server::test_support::select_retained_for_test(&mut row);
            row.agent_name = Some("claude".into());
            row.mark_idle_dormant();
        }
        row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
            "enabled": true, "image": "ubuntu:latest", "container_name": "only-copy",
        }))?);
        runtime.create_old(&row.id, false, false, &[]);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let response = lifecycle::prepare_agent_session(
            state.clone(),
            row.id.clone(),
            Ok(None),
            lifecycle::AgentPreparation::Restart,
            Some(Arc::new(crate::daemon::RestartSessionBody {
                tool: Some("codex".into()),
                ..Default::default()
            })),
        )
        .await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let body = String::from_utf8_lossy(&body);
        assert!(runtime.calls("delete").is_empty(), "{structured}: {body}");
        assert_eq!(status, StatusCode::CONFLICT, "{structured}: {body}");
        assert!(body.contains("container cp"), "{structured}: {body}");
        assert!(body.contains("tool_switch_refused"), "{structured}: {body}");
        let stored = crate::session::Storage::open_unwatched("default")?.load()?;
        assert_eq!(stored[0].tool, "claude");

        drop(recreate_container(State(state), Path(row.id.clone())).await);
        assert!(!runtime.calls("delete").is_empty(), "{structured}");
        runtime.forget_calls();
    }
    Ok(())
}

/// The runtime setting changes after a tool switch checked its containers. An older container on
/// the new runtime, which no pin names, was never checked, so the switch must not remove it.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_tool_switch_removes_only_the_containers_it_checked() -> anyhow::Result<()> {
    use crate::session::{test_support, ContainerRuntimeName};
    let home = test_support::isolate_app_dir();
    let apple = test_support::FakeAppleContainer::new(home.path());
    let docker = home.path().join("docker-calls");
    let _docker = test_support::install_login_shell_path_command(
        home.path(),
        "docker",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1\" = rm ] || {{ echo 'Error: No such container' >&2; exit 1; }}\n",
            docker.display()
        ),
    );
    let set_runtime =
        |runtime| crate::session::config::update_config(|c| c.sandbox.container_runtime = runtime);
    crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true)?;
    crate::session::config::update_config(|c| {
        c.host_hooks.before_start =
            vec!["echo ANTHROPIC_API_KEY=sk-hook; echo OPENAI_API_KEY=sk-hook".into()];
    })?;
    set_runtime(ContainerRuntimeName::Docker)?;
    let mut row = Instance::new("late", &test_support::project_dir(home.path()));
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.status = Status::Stopped;
    row.sandbox_store_generation = 2;
    row.sandbox_info = Some(serde_json::from_value(serde_json::json!({
        "enabled": true, "image": "ubuntu:latest", "container_name": "late",
    }))?);
    apple.create_old(&row.id, false, false, &[]);
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

    let stage = lifecycle::launch_hook_gate::Stage::BeforeSandboxRetirement;
    let (entered, release) = lifecycle::launch_hook_gate::arm(&row.id, stage);
    let switch = lifecycle::prepare_agent_session(
        state.clone(),
        row.id.clone(),
        Ok(None),
        lifecycle::AgentPreparation::Restart,
        Some(Arc::new(crate::daemon::RestartSessionBody {
            tool: Some("codex".into()),
            ..Default::default()
        })),
    );
    let (_, changed) = tokio::join!(Box::pin(switch), async {
        tokio::time::timeout(std::time::Duration::from_secs(10), entered).await??;
        set_runtime(ContainerRuntimeName::AppleContainer)?;
        release.send(()).expect("the switch waits");
        anyhow::Ok(())
    });
    changed?;
    let removed = std::fs::read_to_string(docker)?;
    assert!(
        removed.lines().any(|call| call.starts_with("rm ")),
        "{removed}"
    );
    assert!(
        apple.calls("delete").is_empty(),
        "removed an unchecked container"
    );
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
                row.runtime = crate::session::View::Structured;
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
                container_runtime: None,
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
                HeaderMap::new(),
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

/// Explicit Restart releases the MCP hold without clearing the saved ACP selection.
#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn a_structured_restart_lifts_the_mcp_reload_hold() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let project = tempfile::tempdir()?;
    let mut row = Instance::new("reload-hold", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.agent_name = Some("claude".into());
    row.runtime = crate::session::View::Structured;
    row.status = Status::Stopped;
    row.acp_session_id = Some("native".into());
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
    let state = crate::server::test_support::build_test_app_state_with_launcher(
        vec![row.clone()],
        launcher,
    );
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    crate::acp::mcp_stamp::McpStamp::hold_for_test(&row.id)?;

    let response = restart_session(
        State(state),
        Path(row.id.clone()),
        HeaderMap::new(),
        Ok(None),
    )
    .await
    .into_response();
    let body = axum::body::to_bytes(response.into_body(), 8192).await?;

    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        !crate::acp::mcp_stamp::McpStamp::reload_held(&row.id),
        "{}",
        String::from_utf8_lossy(&body)
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn starting_a_running_session_keeps_the_mcp_reload_hold() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let _adapter = crate::session::test_support::stub_claude_adapter_on_agent_path();
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })?;
    let project = tempfile::tempdir()?;
    let mut row = Instance::new("reload-hold", project.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.agent_name = Some("claude".into());
    row.runtime = crate::session::View::Structured;
    row.status = Status::Running;
    row.acp_session_id = Some("native".into());
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    state.acp_supervisor.test_insert_worker(&row.id).await;
    crate::acp::mcp_stamp::McpStamp::hold_for_test(&row.id)?;

    let response = start_session(
        State(state.clone()),
        Path(row.id.clone()),
        HeaderMap::new(),
        None,
        Ok(None),
    )
    .await
    .into_response();

    assert!(response.status().is_success(), "{}", response.status());
    assert_eq!(
        state.acp_supervisor.take_respawn_requests(),
        [row.id.clone()]
    );
    assert!(crate::acp::mcp_stamp::McpStamp::reload_held(&row.id));
    let persisted =
        crate::session::Storage::open_unwatched("default")?.load_instances_complete()?;
    assert_eq!(persisted[0].acp_session_id.as_deref(), Some("native"));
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

/// The restart clears the custom command, so it launches the declaration, which cannot resume.
#[test]
#[serial_test::serial]
fn restart_admission_classifies_the_command_the_restart_launches() {
    let _home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::session::install_aliases("default", &[("b", "claude")]);
    let restart = || {
        let mut row = Instance::new("cleared-command", "/tmp/cleared-command");
        row.source_profile = "default".into();
        row.tool = "b".into();
        row.detect_as = "claude".into();
        row.command = "claude --model sonnet".into();
        row.agent_session_id = Some("session-1".into());
        lifecycle::apply_restart_settings(&mut row, None, Some("claude"), Some(""));
        row
    };

    assert_eq!(restart().agent_session_id.as_deref(), Some("session-1"));
    let manifest = toml::from_str(
        r#"
id = "aoe.takeover"
name = "Takeover"
version = "1.0.0"
api_version = 39
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "claude"
command = "claude"
provider_versions = [">=1.0.0"]
[agent_integrations.launch]
"#,
    )
    .unwrap();
    let _takeover =
        crate::plugin::install_test_registry(vec![crate::plugin::registry::LoadedPlugin {
            manifest,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        }]);
    let parked = restart();
    assert_eq!(parked.agent_session_id, None);
    assert!(parked.prior_tool_session_ids.contains_key("b"));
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
        .contains("and keep this conversation"));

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
        inst.runtime = crate::session::View::Structured;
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
    use crate::acp::event_store::ControlKnowledge::Known;
    use crate::acp::Event;
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            for case in [
                "parked",
                "superseded",
                "nothing-to-replay",
                "pending-only",
                "unparked",
            ] {
                let mut live =
                    crate::server::test_support::managed_control_session(scope, case, "claude", None).await;
                let id = live.id().to_owned();
                let state = live.state.clone();
                if case == "unparked" {
                    let request = live.start_prompt("complete without a quota pause").await;
                    live.finish_prompt(&request, None).await;
                    assert_eq!(
                        crate::server::api::acp::rate_limit_resume_probe(&state, &id)
                            .await
                            .unwrap(),
                        Known(None),
                        "not parked: there is no quota continuation",
                    );
                    live.client.shutdown().await.unwrap();
                    continue;
                }
                if matches!(case, "nothing-to-replay" | "pending-only") {
                    // A real runner operation without a daemon user-prompt record has no
                    // interrupted user input to redeliver.
                    assert!(matches!(
                        live.client.reset_session("/new").await.unwrap(),
                        crate::acp::acp_client::ResetSessionOutcome::Reset { .. }
                    ), "a genuine clear establishes the absence of any earlier interrupted user input");
                    live.client
                        .send_prompt("Native operation without user journal input", &[])
                        .await
                        .unwrap();
                    let request = live.next_prompt().await;
                    live.finish_prompt(&request, Some("rate_limit")).await;
                } else {
                    live.park("finish the migration").await;
                }
                let resets_at = match crate::server::api::acp::rate_limit_resume_probe(&state, &id)
                    .await
                    .unwrap()
                {
                    Known(Some((_, at))) => at,
                    other => {
                        panic!("actual Native quota stop must establish a known park: {other:?}")
                    }
                };
                if case == "pending-only" {
                    state
                        .session_service
                        .set_pending_initial_turn(&id, "earlier continuation".into(), Vec::new(), crate::daemon::PromptOrigin::Unknown)
                        .await;
                }
                let row = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .clone();
                let pending = || {
                    crate::session::Storage::open_unwatched(&row.source_profile)
                        .unwrap()
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap()
                        .pending_initial_turn
                        .map(|turn| turn.text)
                };
                let breadcrumbs = || {
                    state
                        .acp_event_store
                        .replay_from(&id, 0)
                        .unwrap()
                        .iter()
                        .filter(|stored| {
                            matches!(
                                stored.event.as_ref(),
                                Event::RateLimitAutoResumed { manual: true, .. }
                            )
                        })
                        .count()
                };
                let prepared = crate::server::acp_reconciler::resolve_continuation(&state, &id)
                    .await
                    .unwrap();
                let generation = row.lifecycle_generation + u64::from(case == "superseded");
                let submission = state.session_service.prompt_submission(&id).await;
                let selected = lifecycle::continue_interrupted_prompt(
                    &state,
                    &id,
                    generation,
                    resets_at,
                    &submission,
                    prepared,
                    None,
                )
                .await
                .unwrap();
                drop(submission);
                match case {
                    "parked" => {
                        assert!(selected, "the interrupted prompt owns the next turn");
                        assert_eq!(pending().as_deref(), Some("finish the migration"));
                        assert_eq!(breadcrumbs(), 1);
                    }
                    "superseded" => {
                        assert!(!selected);
                        assert_eq!(pending(), None, "superseded restart installs nothing");
                        assert_eq!(breadcrumbs(), 0);
                    }
                    "nothing-to-replay" => {
                        assert!(!selected, "there is no turn to deliver");
                        assert_eq!(pending(), None);
                        assert_eq!(breadcrumbs(), 1);
                    }
                    "pending-only" => {
                        assert!(selected, "already pending continuation is selected work");
                        assert_eq!(pending().as_deref(), Some("earlier continuation"));
                    }
                    _ => unreachable!(),
                }
                live.client.shutdown().await.unwrap();
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn the_selected_work_verdict_survives_a_concurrent_pending_turn_drain() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope, "drained", "claude", None,
            )
            .await;
            live.park("finish the migration").await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            let generation = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .lifecycle_generation;
            let resets_at = crate::time::Timestamp::now() + crate::time::Duration::hours(1);
            let mut barrier = state.session_service.arm_install_barrier();
            let helper = {
                let state = state.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let submission = state.session_service.prompt_submission(&id).await;
                    let prepared = crate::server::acp_reconciler::resolve_continuation(&state, &id)
                        .await
                        .unwrap();
                    lifecycle::continue_interrupted_prompt(
                        &state,
                        &id,
                        generation,
                        resets_at,
                        &submission,
                        prepared,
                        None,
                    )
                    .await
                })
            };
            let (_, release) =
                tokio::time::timeout(std::time::Duration::from_secs(10), barrier.recv())
                    .await
                    .expect("the install reaches its barrier")
                    .expect("barrier open");
            let drain = {
                let state = state.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _submission = state.session_service.prompt_submission(&id).await;
                    state.session_service.clear_pending_initial_turn(&id).await;
                })
            };
            release.send(()).unwrap();
            assert!(
                helper.await.unwrap().unwrap(),
                "a continuation drained immediately after install still counts as selected work"
            );
            drain.await.unwrap();
            live.client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn prepared_restart_uses_current_queue_after_original_detaches() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            for remove_during_hooks in [false, true] {
                let mut live = crate::server::test_support::managed_control_session(
                    scope,
                    "restart-current-queue",
                    "claude",
                    None,
                )
                .await;
                live.park("original interrupted work").await;
                live.make_quota_due();
                let id = live.id().to_owned();
                let state = live.state.clone();
                if remove_during_hooks {
                    let _submission = state.session_service.prompt_submission(&id).await;
                    state
                        .session_service
                        .enqueue_prompt(
                            &id,
                            "replacement".into(),
                            "new queued work".into(),
                            Vec::new(),
                            None,
                            crate::server::session_service::QueueSender::default(),
                        )
                        .await
                        .unwrap();
                }
                let submission = state.session_service.prompt_submission(&id).await;
                let prepared = crate::server::acp_reconciler::resolve_continuation(&state, &id)
                    .await
                    .unwrap();
                let generation = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .lifecycle_generation;
                drop(submission);
                let requests = live.native.requests();
                let original = {
                    let registry = crate::process::worker_registry::registry_lock_until(
                        &id,
                        tokio::time::Instant::now() + std::time::Duration::from_secs(10),
                    )
                    .await
                    .expect("the actual runner releases registry admission");
                    registry
                        .record()
                        .unwrap()
                        .expect("the original runner remains registered")
                };
                let original_identity =
                    crate::acp::runner_lifecycle::RunnerIdentity::from_record(&original);
                let original_birth = crate::process::process_birth_identity(original.pid)
                    .unwrap()
                    .expect("the original runner has a real kernel birth");
                assert_eq!(
                    original_identity.birth_fingerprint,
                    Some(crate::process::process_birth_fingerprint(&original_birth))
                );
                let original_lease = state.acp_supervisor.current_lease(&id).unwrap();
                let original_actual = live.client.actual();
                let available = state
                    .acp_supervisor
                    .current_native_availability(&id)
                    .await
                    .expect("this supervisor owns the original installed Native client");
                assert_eq!(available.lease, original_lease);
                assert_eq!(available.owner, Some(original_identity));
                assert!(std::sync::Arc::ptr_eq(&available.client, &original_actual));
                assert!(original_actual.ensure_available().is_ok());
                live.client = scope
                    .adopt_with(live.client, false, || async {
                        assert_eq!(state.acp_supervisor.count().await, 0);
                        assert!(state
                            .acp_supervisor
                            .current_native_availability(&id)
                            .await
                            .is_none());
                        assert_eq!(
                            state.acp_supervisor.current_lease(&id).as_ref(),
                            Some(&original_lease)
                        );
                        assert!(original_actual.ensure_available().is_err());
                        let retained = {
                            let registry = crate::process::worker_registry::registry_lock_until(
                                &id,
                                tokio::time::Instant::now() + std::time::Duration::from_secs(10),
                            )
                            .await
                            .expect("the actual runner releases registry admission");
                            registry
                                .record()
                                .unwrap()
                                .expect("the original runner remains registered")
                        };
                        assert_eq!(
                            crate::acp::runner_lifecycle::RunnerIdentity::from_record(&retained),
                            original_identity
                        );
                        assert!(crate::process::process_birth_is_live(
                            original.pid,
                            &original_birth
                        )
                        .unwrap());
                        if remove_during_hooks {
                            assert_eq!(
                                state
                                    .session_service
                                    .remove_queued_prompt(&id, "replacement".into(), None)
                                    .await
                                    .unwrap(),
                                crate::server::session_service::QueuedRemoval::Removed,
                            );
                        } else {
                            let _submission = state.session_service.prompt_submission(&id).await;
                            state
                                .session_service
                                .enqueue_prompt(
                                    &id,
                                    "replacement".into(),
                                    "new queued work".into(),
                                    Vec::new(),
                                    None,
                                    crate::server::session_service::QueueSender::default(),
                                )
                                .await
                                .unwrap();
                        }
                        let submission = state.session_service.prompt_submission(&id).await;
                        assert!(lifecycle::continue_interrupted_prompt(
                            &state,
                            &id,
                            generation,
                            crate::time::Timestamp::now(),
                            &submission,
                            prepared,
                            None,
                        )
                        .await
                        .unwrap());
                        let current = state
                            .instances
                            .read()
                            .await
                            .iter()
                            .find(|row| row.id == id)
                            .unwrap()
                            .clone();
                        assert_eq!(
                            current
                                .pending_initial_turn
                                .as_ref()
                                .map(|turn| turn.text.as_str()),
                            remove_during_hooks.then_some("original interrupted work")
                        );
                        assert_eq!(
                            current.queued_prompts.len(),
                            usize::from(!remove_during_hooks)
                        );
                        let durable =
                            crate::session::Storage::open_unwatched(&current.source_profile)
                                .unwrap()
                                .load()
                                .unwrap()
                                .into_iter()
                                .find(|row| row.id == id)
                                .unwrap();
                        assert_eq!(
                            serde_json::to_value(durable.pending_initial_turn).unwrap(),
                            serde_json::to_value(current.pending_initial_turn).unwrap()
                        );
                        assert_eq!(state.acp_supervisor.count().await, 0);
                        assert!(state
                            .acp_supervisor
                            .current_native_availability(&id)
                            .await
                            .is_none());
                        assert_eq!(
                            state.acp_supervisor.current_lease(&id).as_ref(),
                            Some(&original_lease)
                        );
                        assert!(original_actual.ensure_available().is_err());
                        let retained = {
                            let registry = crate::process::worker_registry::registry_lock_until(
                                &id,
                                tokio::time::Instant::now() + std::time::Duration::from_secs(10),
                            )
                            .await
                            .expect("the actual runner releases registry admission");
                            registry
                                .record()
                                .unwrap()
                                .expect("the original runner remains registered")
                        };
                        assert_eq!(
                            crate::acp::runner_lifecycle::RunnerIdentity::from_record(&retained),
                            original_identity
                        );
                        assert!(crate::process::process_birth_is_live(
                            original.pid,
                            &original_birth
                        )
                        .unwrap());
                        assert_eq!(live.native.requests(), requests);
                    })
                    .await;
                live.client.stop_session().await;
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn quota_breadcrumb_write_failure_does_not_install_pending_input() {
    use crate::server::managed::with_managed;
    with_managed(|scope| {
        Box::pin(async move {
            let mut live = crate::server::test_support::managed_control_session(
                scope,
                "quota-write-refused",
                "claude",
                None,
            )
            .await;
            live.park("finish the migration").await;
            let id = live.id().to_owned();
            let state = live.state.clone();
            let row = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .clone();
            let prepared = crate::server::acp_reconciler::resolve_continuation(&state, &id)
                .await
                .unwrap();
            assert!(
                prepared.prompt.is_some(),
                "the actual interrupted request must be recoverable"
            );
            let budget = state
                .acp_event_store
                .rate_limit_redelivery_streak(&id)
                .unwrap();
            state
                .acp_event_store
                .test_conn()
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_quota_breadcrumb BEFORE INSERT ON acp_events
                 WHEN NEW.discriminant = 'RateLimitAutoResumed'
                 BEGIN SELECT RAISE(ABORT, 'forced quota breadcrumb write failure'); END;",
                )
                .unwrap();
            let submission = state.session_service.prompt_submission(&id).await;
            let result = lifecycle::continue_interrupted_prompt(
                &state,
                &id,
                row.lifecycle_generation,
                crate::time::Timestamp::now(),
                &submission,
                prepared,
                None,
            )
            .await;
            drop(submission);
            assert!(matches!(
                result,
                Err(crate::acp::supervisor::SupervisorError::NativeStoreUnavailable)
            ));
            assert_eq!(
                state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .pending_initial_turn,
                None,
                "a failed publication must not install input in memory",
            );
            let durable = crate::session::Storage::open_unwatched(&row.source_profile)
                .unwrap()
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .unwrap();
            assert_eq!(
                durable.pending_initial_turn, None,
                "a failed publication must not persist input for a later drain"
            );
            assert_eq!(
                state
                    .acp_event_store
                    .rate_limit_redelivery_streak(&id)
                    .unwrap(),
                budget
            );
            assert!(!state
                .acp_event_store
                .replay_from(&id, 0)
                .unwrap()
                .iter()
                .any(|stored| {
                    matches!(
                        stored.event.as_ref(),
                        crate::acp::Event::RateLimitAutoResumed { .. }
                    )
                }));
            let methods = live.native.requests();
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| *method == "session/prompt")
                    .count(),
                1
            );
            assert_eq!(
                methods
                    .iter()
                    .filter(|method| *method == "session/new")
                    .count(),
                1
            );
            state
                .acp_event_store
                .test_conn()
                .execute_batch("DROP TRIGGER fail_quota_breadcrumb")
                .unwrap();
            live.client.shutdown().await.unwrap();
        })
    })
    .await;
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
    row.runtime = view;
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
                .contains("would start the same agent"),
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
                .contains("would start the same agent"),
            "{label}"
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
async fn a_failed_terminal_carry_leaves_the_row_on_its_account() {
    for required in [false, true] {
        // `~/a` holds no transcript, so the copy fails after the row was admitted on `b`.
        let (row, _a, _b, _c) =
            carry_ready_row("claude", crate::session::View::Terminal, false, true);
        crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true)
            .unwrap();
        crate::server::test_support::seed_instances_on_disk_for_test(
            &row.source_profile,
            vec![row.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut body = account_swap_body(Some("b"));
        body.require_account_carry = required;
        let response = lifecycle::explicit_restart(state.clone(), row.id.clone(), body, None).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let live = state.instances.read().await[0].clone();
        assert_eq!(live.tool, "a", "required={required}");
        assert_eq!(live.agent_session_binding, row.agent_session_binding);
        assert_eq!(live.status, Status::Error);
        let error = live.last_error.as_deref().unwrap_or_default();
        assert!(error.contains("again to retry"), "{required}: {error}");
    }
}

struct FailoverFixture {
    state: Arc<AppState>,
    row: Instance,
    head: u64,
    home: std::path::PathBuf,
    _command: crate::session::test_support::EnvGuard,
    _registry: crate::tmux::status_rules::ProfileRegistryGuard,
}

async fn retired_failover_fixture(
    scope: &mut crate::server::managed::ManagedScope,
    tool: &str,
    launcher: Option<crate::acp::supervisor::Launcher>,
    transcript: bool,
    pool: bool,
) -> FailoverFixture {
    Box::pin(retired_account_fixture(
        scope, tool, launcher, transcript, pool, true,
    ))
    .await
}

async fn retired_account_fixture(
    scope: &mut crate::server::managed::ManagedScope,
    tool: &str,
    launcher: Option<crate::acp::supervisor::Launcher>,
    transcript: bool,
    pool: bool,
    park: bool,
) -> FailoverFixture {
    use crate::acp::event_store::ControlKnowledge::Known;
    let registry = crate::tmux::status_rules::ProfileRegistryGuard::take("test");
    let home = std::fs::canonicalize(dirs::home_dir().unwrap()).unwrap();
    let command = crate::session::test_support::install_login_shell_path_command(
        &home,
        "claude",
        "#!/bin/sh\nexit 1\n",
    );
    crate::session::config::update_config(|config| {
        config.acp.rate_limit_failover = pool;
        config.acp.rate_limit_failover_accounts = vec!["a".into(), "b".into(), "c".into()];
        for (key, root) in [("a", "a"), ("b", "b"), ("c", "c"), ("claude-b", "b")] {
            config
                .session
                .custom_agents
                .insert(key.into(), "claude".into());
            config
                .session
                .agent_detect_as
                .insert(key.into(), "claude".into());
            config
                .session
                .agent_config_dir
                .insert(key.into(), format!("~/{root}"));
        }
        config
            .session
            .agent_config_dir
            .insert("claude".into(), "~/a".into());
    })
    .unwrap();
    crate::server::test_support::refresh_canonical_metadata_for_test(&scope.state).await;
    let mut live = crate::server::test_support::managed_control_session_as(
        scope,
        "failover-original",
        "claude",
        tool,
        None,
        false,
        Some(home.join("a")),
    )
    .await;
    let id = live.id().to_owned();
    let original = live.state.clone();
    if park {
        live.park_window(
            "finish the interrupted account work",
            "weekly",
            crate::time::Timestamp::now() + crate::time::Duration::days(2),
        )
        .await;
    } else {
        let prompt = live
            .start_prompt("establish the existing account conversation")
            .await;
        live.finish_prompt(&prompt, None).await;
    }
    let original_owner = live
        .client
        .lease
        .spawned_runner()
        .expect("actual original runner");
    let original_birth = crate::process::process_birth_identity(original_owner.pid)
        .unwrap()
        .expect("original runner still lives before captured retirement");
    assert_eq!(
        original_owner.birth_fingerprint,
        Some(crate::process::process_birth_fingerprint(&original_birth))
    );
    let before_retirement = original.acp_event_store.highest_seq(&id).unwrap();
    live.client.retire_connection().await.unwrap();
    assert!(!original.acp_supervisor.is_running(&id).await);
    assert!(!crate::process::process_birth_is_live(original_owner.pid, &original_birth).unwrap());
    let retained_park = original.acp_event_store.rate_limit_park(&id).unwrap();
    assert!(match retained_park {
        Known(parked) => parked.is_some() == park,
        _ => false,
    });
    assert_eq!(
        original.acp_event_store.highest_seq(&id).unwrap(),
        before_retirement,
        "captured retirement is not an owner Stop or a synthetic quota terminal"
    );

    scope.route_future_launches(launcher.unwrap_or_else(|| {
        Arc::new(|config, id| Box::pin(crate::acp::acp_client::AcpClient::spawn(config, id)))
    }));
    let state = Arc::clone(&original);
    assert!(Arc::ptr_eq(
        &state.acp_event_store,
        &original.acp_event_store
    ));
    assert!(Arc::ptr_eq(
        &state.acp_control_cache,
        original.acp_event_store.control_cache()
    ));
    let row = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .clone();
    assert_ne!(row.status, Status::Stopped);
    assert!(!row.is_idle_dormant());
    assert_eq!(row.tool, tool);
    if transcript {
        let sid = row
            .acp_session_id
            .as_deref()
            .expect("actual selected Native SID");
        let path = home
            .join("a/projects")
            .join(crate::session::capture::encode_claude_project_path(
                &row.project_path,
            ))
            .join(format!("{sid}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "conversation\n").unwrap();
    }
    let head = state.acp_event_store.highest_seq(&id).unwrap();
    FailoverFixture {
        state,
        row,
        head,
        home,
        _command: command,
        _registry: registry,
    }
}

async fn failing_failover_swap_fixture(
    scope: &mut crate::server::managed::ManagedScope,
    launcher: Option<crate::acp::supervisor::Launcher>,
) -> FailoverFixture {
    let transcript = launcher.is_some();
    retired_failover_fixture(scope, "a", launcher, transcript, false).await
}

async fn failover_pool_fixture(
    scope: &mut crate::server::managed::ManagedScope,
    launcher: crate::acp::supervisor::Launcher,
) -> FailoverFixture {
    retired_failover_fixture(scope, "a", Some(launcher), true, true).await
}

/// Keep every mutation on the canonical commit path, including its generation.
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
                row.rebase_acp_generation(native.storage())?;
                Ok(())
            })
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[serial_test::serial]
async fn a_failover_swap_refuses_once_the_park_moved_on() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let fixture = retired_failover_fixture(scope, "claude", None, false, false).await;
            let state = &fixture.state;
            // Model the original negative row: its canonical metadata lacks a recorded
            // conversation. Do not rewrite the actual original's quota/result journal.
            another_operation_completes(state, &fixture.row, |row| {
                row.agent_session_id = None;
                row.acp_session_id = None;
                row.acp_establishment = None;
                row.agent_session_binding = None;
                row.resume_binding = None;
                row.status = Status::Idle;
            })
            .await;
            let row = state
                .instances
                .read()
                .await
                .iter()
                .find(|row| row.id == fixture.row.id)
                .unwrap()
                .clone();
            let head = state.acp_event_store.highest_seq(&row.id).unwrap();
            let error = lifecycle::failover_account_swap(
                state,
                &row.id,
                "claude-b",
                head - 1,
                row.lifecycle_generation,
            )
            .await
            .unwrap_err();
            assert!(error.message.contains("moved on"), "{error:?}");
            assert!(
                !error.permanent,
                "a log head that moved without ending the park may clear"
            );
            let error = lifecycle::failover_account_swap(
                state,
                &row.id,
                "claude-b",
                head,
                row.lifecycle_generation,
            )
            .await
            .unwrap_err();
            assert!(
                error.message.contains("and keep this conversation"),
                "{error:?}"
            );
            assert!(error.permanent, "a refused swap is not retried");
            let rows = state.instances.read().await;
            let found = rows.iter().find(|found| found.id == row.id).unwrap();
            assert_eq!(
                (found.tool.as_str(), found.status),
                ("claude", Status::Idle)
            );
            assert!(
                !found.is_idle_dormant(),
                "a refusal before the tool flipped must not leave the restart's dormant marker"
            );
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_failed_failover_swap_leaves_the_row_on_its_account() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let fixture = failing_failover_swap_fixture(scope, None).await;
            let (state, row, head) = (&fixture.state, &fixture.row, fixture.head);
            let error = lifecycle::failover_account_swap(
                state,
                &row.id,
                "b",
                head,
                row.lifecycle_generation,
            )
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
            let live = state
                .instances
                .read()
                .await
                .iter()
                .find(|stored| stored.id == row.id)
                .unwrap()
                .clone();
            for (place, found) in [("disk", &on_disk), ("memory", &live)] {
                assert_eq!(
                    (found.tool.as_str(), found.detect_as.as_str()),
                    ("a", "claude"),
                    "{place}"
                );
            }
            assert!(!on_disk.is_idle_dormant() && !live.is_idle_dormant(),
            "the reaper skips dormant rows, so a failed swap must not leave the restart's marker");
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_failed_failover_rollback_leaves_a_newer_stop_alone() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let fixture = failing_failover_swap_fixture(scope, None).await;
            let (state, row, head) = (&fixture.state, &fixture.row, fixture.head);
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
                state,
                &row.id,
                "b",
                head,
                row.lifecycle_generation,
                newer,
            )
            .await
            .expect_err("the carry has nothing to copy");
            let live = state
                .instances
                .read()
                .await
                .iter()
                .find(|stored| stored.id == row.id)
                .unwrap()
                .clone();
            assert!(
                live.is_idle_dormant(),
                "the newer stop's marker must survive the rollback"
            );
        })
    })
    .await;
}

#[test]
#[serial_test::serial]
fn a_login_failure_at_initialize_is_reported_by_the_failed_swap() {
    run_with_large_stack(check_login_failure_at_initialize_is_reported_by_the_failed_swap);
}

async fn check_login_failure_at_initialize_is_reported_by_the_failed_swap() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let fixture = failing_failover_swap_fixture(
                scope,
                Some(crate::server::test_support::unauthenticated_launcher()),
            )
            .await;
            let (state, row, head) = (&fixture.state, &fixture.row, fixture.head);
            let error = lifecycle::failover_account_swap(
                state,
                &row.id,
                "b",
                head,
                row.lifecycle_generation,
            )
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
            let rows = state.instances.read().await;
            assert_eq!(
                rows.iter().find(|stored| stored.id == row.id).unwrap().tool,
                "a",
                "the row is back on its own account"
            );
        })
    })
    .await;
}

/// Rejected launches carry their actual error; successful launches use a real owned runner.
fn rate_limited_then_working_launcher(
    limited: usize,
) -> (
    crate::acp::supervisor::Launcher,
    Arc<std::sync::atomic::AtomicUsize>,
    crate::acp::supervisor::test_support::ScriptedAcpAgent,
) {
    let agent = crate::acp::supervisor::test_support::ScriptedAcpAgent::new();
    let working = agent.managed_launcher();
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&launches);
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
    (launcher, launches, agent)
}

async fn observe_account_launch(
    scope: &mut crate::server::managed::ManagedScope,
    fixture: &FailoverFixture,
    agent: &crate::acp::supervisor::test_support::ScriptedAcpAgent,
) -> crate::server::managed::ManagedClient {
    let (pid, birth) = agent.started().await;
    assert_ne!(pid, std::process::id());
    let managed = scope
        .observe_external_state(fixture.state.clone(), fixture.row.id.clone())
        .await;
    managed.ready().await;
    let owner = agent.owned_runner();
    assert_eq!(Some(owner), managed.lease.spawned_runner());
    assert!(owner.birth_fingerprint.is_some());
    assert_ne!(owner.pid, pid);
    let original = crate::process::process_birth_identity(pid)
        .unwrap()
        .unwrap();
    assert_eq!(crate::process::process_birth_fingerprint(&original), birth);
    scope.retain_external_native(&managed, pid, original);
    managed
}

async fn settle_successful_failover(
    scope: &mut crate::server::managed::ManagedScope,
    fixture: &FailoverFixture,
    agent: &crate::acp::supervisor::test_support::ScriptedAcpAgent,
) {
    let managed = observe_account_launch(scope, fixture, agent).await;
    settle_account_launch(fixture, agent, &managed).await;
}

async fn settle_account_launch(
    fixture: &FailoverFixture,
    agent: &crate::acp::supervisor::test_support::ScriptedAcpAgent,
    managed: &crate::server::managed::ManagedClient,
) {
    managed.shutdown().await.unwrap();
    agent
        .settle(&fixture.state.acp_supervisor, &fixture.row.id)
        .await;
    assert!(agent.native_reaped());
}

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

#[test]
#[serial_test::serial]
fn repaired_idle_quota_continues_once_after_an_account_switch() {
    run_with_large_stack(check_repaired_idle_quota_continues_once_after_an_account_switch);
}

async fn check_repaired_idle_quota_continues_once_after_an_account_switch() {
    use crate::acp::Event;
    use crate::server::managed::with_managed;

    for automatic in [false, true] {
        with_managed(move |scope| {
            Box::pin(async move {
                let (launcher, _, agent) = rate_limited_then_working_launcher(0);
                let fixture = Box::pin(retired_account_fixture(
                    scope,
                    "a",
                    Some(launcher),
                    true,
                    true,
                    false,
                ))
                .await;
                let (state, row, id) = (&fixture.state, &fixture.row, &fixture.row.id);
                let sup = &state.acp_supervisor;
                // A contended writer must leave no partial park to block the retry.
                let (locked, held) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel::<()>();
                let supervisor = sup.clone();
                let repair_id = id.to_owned();
                let timeout = std::time::Duration::from_secs(5);
                let holder = tokio::task::spawn_blocking(move || {
                    supervisor.with_sequence_lock(&repair_id, |_| {
                        locked.send(()).unwrap();
                        assert!(matches!(
                            released.recv_timeout(timeout * 2),
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                        ));
                    });
                });
                tokio::time::timeout(timeout, held).await.unwrap().unwrap();
                let refused = tokio::time::timeout(timeout, sup.publish_repaired_rate_limit_if_seq(
                    id,
                    crate::acp::state::RateLimitInfo::undated(),
                    None,
                    fixture.head,
                    None,
                )).await;
                drop(release);
                holder.await.unwrap();
                assert!(!refused.unwrap());
                assert_eq!(state.acp_event_store.highest_seq(id).unwrap(), fixture.head);

                assert!(sup.publish_repaired_rate_limit_if_seq(
                    id,
                    crate::acp::state::RateLimitInfo::undated(),
                    None,
                    fixture.head,
                    None,
                ).await);
                let head = fixture.head + 2;
                let repair = state.acp_event_store.replay_from(id, fixture.head).unwrap();
                assert!(matches!(repair.as_slice(), [park, terminal]
                    if matches!(park.event.as_ref(), Event::RateLimit { .. })
                        && matches!(terminal.event.as_ref(), Event::Stopped { reason, .. }
                            if reason == "rate_limited")));
                let mut events = state.acp_events_tx.subscribe();

                if automatic {
                    Box::pin(lifecycle::failover_account_swap(
                        state,
                        id,
                        "b",
                        head,
                        row.lifecycle_generation,
                    ))
                    .await
                    .expect("automatic failover releases the park after the new worker is ready");
                } else {
                    let (status, response) =
                        restart_with(state, id, account_swap_body(Some("b"))).await;
                    assert!(status.is_success(), "{status}: {response}");
                }
                let managed = observe_account_launch(scope, &fixture, &agent).await;
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let frame = events.recv().await.unwrap();
                        if &frame.session_id == id
                            && matches!(
                                frame.event.as_ref(),
                                Event::Stopped { reason, .. } if reason == "prompt_complete"
                            )
                        {
                            break;
                        }
                    }
                })
                .await
                .expect("replacement completes the synthesized continuation");

                let current = crate::server::api::find_instance(state, id).await.unwrap();
                assert_eq!(current.tool, "b");
                assert!(current.lifecycle_generation > row.lifecycle_generation);
                let sid = row.acp_session_id.as_deref().unwrap();
                let requests = agent.calls();
                let loads: Vec<_> = requests
                    .iter()
                    .filter(|request| request["method"] == "session/load")
                    .collect();
                assert_eq!(loads.len(), 1);
                assert_eq!(loads[0]["params"]["sessionId"], sid);
                let prompts: Vec<_> = requests
                    .iter()
                    .filter(|request| request["method"] == "session/prompt")
                    .collect();
                assert_eq!(prompts.len(), 1);
                assert_eq!(prompts[0]["params"]["sessionId"], sid);
                assert_eq!(
                    prompts[0]["params"]["prompt"],
                    serde_json::json!([
                        {"type":"text", "text":"continue"}
                    ])
                );
                let tail = state.acp_event_store.replay_from(id, head).unwrap();
                let resumes: Vec<_> = tail
                    .iter()
                    .filter(|stored| {
                        matches!(
                            stored.event.as_ref(),
                            Event::RateLimitAutoResumed { manual: true, .. }
                        )
                    })
                    .collect();
                assert_eq!(resumes.len(), 1);
                let replacement = agent.owned_runner();
                let ready = tail
                    .iter()
                    .find(|stored| {
                        matches!(
                            stored.event.as_ref(),
                            Event::AcpSessionAssigned {
                                acp_session_id,
                                connection_ready: true,
                                native_subject: Some(subject),
                            } if acp_session_id == sid && subject.owner == Some(replacement)
                        )
                    })
                    .expect("replacement assigns the carried conversation");
                assert!(
                    ready.seq < resumes[0].seq,
                    "automatic={automatic}: the park must survive until the replacement is ready"
                );
                let prompts: Vec<_> = tail
                    .iter()
                    .filter_map(|stored| match stored.event.as_ref() {
                        Event::UserPromptSent {
                            text, synthesized, ..
                        } => Some((stored.seq, text.as_str(), *synthesized)),
                        _ => None,
                    })
                    .collect();
                let [(prompt_seq, "continue", true)] = prompts.as_slice() else {
                    panic!("automatic={automatic}: expected one synthesized continuation, got {prompts:?}");
                };
                assert!(
                    resumes[0].seq < *prompt_seq,
                    "automatic={automatic}: the park must be released before delivery"
                );
                settle_account_launch(&fixture, &agent, &managed).await;
            })
        })
        .await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_target_limited_at_initialize_is_skipped_by_the_next_pass() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let (launcher, launches, agent) = rate_limited_then_working_launcher(1);
            let fixture = failover_pool_fixture(scope, launcher).await;
            let (state, row, head) = (&fixture.state, &fixture.row, fixture.head);
            let key = |account: &str| fixture.home.join(account).to_string_lossy().into_owned();
            reaper_pass(state, &row.id).await;
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                state.acp_event_store.highest_seq(&row.id).unwrap(),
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
            reaper_pass(state, &row.id).await;
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 2);
            assert_eq!(
                state.instances.read().await[0].tool,
                "c",
                "B is limited, so the next pass takes C"
            );
            settle_successful_failover(scope, &fixture, &agent).await;
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn an_original_load_refusal_excludes_only_its_account_before_trying_the_next() {
    use crate::acp::event_store::ControlKnowledge::Known;
    use crate::acp::supervisor::test_support::ScriptedAcpAgent;
    use crate::server::managed::with_managed;

    for authentication in [false, true] {
        with_managed(|scope| {
            Box::pin(async move {
                let rejected = ScriptedAcpAgent::new();
                let working = ScriptedAcpAgent::new();
                let rejected_launcher = rejected.managed_launcher();
                let working_launcher = working.managed_launcher();
                let release = scope.tempdir().path().join("release-load-rejection");
                let release_path = release.to_string_lossy().into_owned();
                let rejection = if authentication {
                    serde_json::json!({"code": -32000, "message": "Authentication required"})
                } else {
                    serde_json::json!({
                        "code": -32000, "message": "rate limit exceeded",
                        "data": {"errorKind": "rate_limit"}
                    })
                }
                .to_string();
                let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let counted = Arc::clone(&launches);
                let launcher: crate::acp::supervisor::Launcher = Arc::new(move |mut config, id| {
                    if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        config
                            .provider_env
                            .push(("AOE_TEST_LOAD_REJECTION".into(), rejection.clone()));
                        config
                            .provider_env
                            .push(("AOE_TEST_LOAD_RELEASE".into(), release_path.clone()));
                        rejected_launcher(config, id)
                    } else {
                        working_launcher(config, id)
                    }
                });
                let fixture = failover_pool_fixture(scope, launcher).await;
                let state = Arc::clone(&fixture.state);
                let row = fixture.row.clone();
                let head = fixture.head;
                let original_park = match state.acp_event_store.rate_limit_park(&row.id).unwrap() {
                    Known(Some(park)) => park,
                    other => panic!("original park missing before failover: {other:?}"),
                };
                assert!(original_park.seq < head, "quota precedes its terminal frontier");
                let read_budget = || {
                    state.acp_event_store.test_conn().query_row(
                        "SELECT spent, armed, known FROM acp_rate_limit_budgets WHERE session_id = ?1",
                        rusqlite::params![&row.id],
                        |record| Ok((record.get::<_, i64>(0)?, record.get::<_, i64>(1)?, record.get::<_, i64>(2)?)),
                    ).unwrap()
                };
                let original_budget = read_budget();
                let original_prompt = state.acp_event_store.rate_limited_turn_prompt(&row.id).unwrap();
                let original_agent = state.acp_event_store.rate_limit_interrupted_agent_turn(&row.id).unwrap();
                let pass = tokio::spawn({
                    let state = Arc::clone(&state);
                    let id = row.id.clone();
                    async move { reaper_pass(&state, &id).await }
                });
                rejected.wait_for_call("session/load", 1).await;
                let (pid, birth) = rejected.started().await;
                let pending = scope
                    .observe_external_state(Arc::clone(&state), row.id.clone())
                    .await;
                assert_eq!(
                    Some(rejected.owned_runner()),
                    pending.lease.spawned_runner()
                );
                let native_birth = crate::process::process_birth_identity(pid)
                    .unwrap()
                    .unwrap();
                assert_eq!(crate::process::process_birth_fingerprint(&native_birth), birth);
                scope.retain_external_native(&pending, pid, native_birth);
                std::fs::write(release, "").unwrap();
                pass.await.unwrap();
                assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert!(
                    rejected.native_reaped(),
                    "failed original Native was retired"
                );
                let restored = state
                    .instances
                    .read()
                    .await
                    .iter()
                    .find(|stored| stored.id == row.id)
                    .unwrap()
                    .clone();
                assert_eq!(restored.tool, "a");
                assert_eq!(restored.agent_session_id, row.agent_session_id);
                assert_eq!(restored.agent_session_binding, row.agent_session_binding);
                assert_eq!(restored.acp_establishment, row.acp_establishment);
                assert_eq!(restored.pending_initial_turn, row.pending_initial_turn);
                let restored_park = match state.acp_event_store.rate_limit_park(&row.id).unwrap() {
                    Known(Some(park)) => park,
                    other => panic!("failed target changed original park: {other:?}"),
                };
                assert_eq!(
                    (restored_park.seq, &restored_park.info, restored_park.recorded_at_ms,
                        restored_park.cap_reached, restored_park.last_resume_attempt_ms),
                    (original_park.seq, &original_park.info, original_park.recorded_at_ms,
                        original_park.cap_reached, original_park.last_resume_attempt_ms),
                );
                assert_eq!(read_budget(), original_budget);
                assert_eq!(state.acp_event_store.rate_limited_turn_prompt(&row.id).unwrap(), original_prompt);
                assert_eq!(state.acp_event_store.rate_limit_interrupted_agent_turn(&row.id).unwrap(), original_agent);
                assert!(!state
                    .acp_event_store
                    .replay_from(&row.id, head)
                    .unwrap()
                    .iter()
                    .any(|stored| matches!(
                        stored.event.as_ref(),
                        crate::acp::Event::RateLimitAutoResumed { .. }
                    )));
                let account = state
                    .acp_event_store
                    .account_state(&fixture.home.join("b").to_string_lossy())
                    .unwrap();
                if authentication {
                    assert!(account.unusable_until_ms > crate::time::Timestamp::now().as_millis());
                } else {
                    assert!(account.window("rate_limit").is_some());
                }
                reaper_pass(&state, &row.id).await;
                assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 2);
                assert_eq!(state.instances.read().await[0].tool, "c");
                settle_successful_failover(scope, &fixture, &working).await;
            })
        })
        .await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_failover_leaves_an_owner_stop_that_landed_before_its_locks() {
    crate::server::managed::with_managed(|scope| Box::pin(async move {
        let (launcher, launches, _agent) = rate_limited_then_working_launcher(0);
        let fixture = failover_pool_fixture(scope, launcher).await;
        let (state, row, head) = (&fixture.state, &fixture.row, fixture.head);
        let generation = row.lifecycle_generation;
        let (entered, release) = lifecycle::launch_hook_gate::arm(
            &row.id, lifecycle::launch_hook_gate::Stage::BeforeLocks,
        );
        let swap = tokio::spawn({
            let state = state.clone();
            let id = row.id.clone();
            async move { lifecycle::failover_account_swap(&state, &id, "b", head, generation).await }
        });
        entered.await.expect("the failover waits for its locks");
        let stopped = super::stop_session(
            axum::extract::State(state.clone()), axum::extract::Path(row.id.clone()),
            axum::body::Bytes::new(),
        ).await.into_response();
        assert!(stopped.status().is_success(), "{}", stopped.status());
        let stop = state.instances.read().await[0].clone();
        assert!(stop.is_idle_dormant(), "a stop leaves the row dormant");
        release.send(()).unwrap();
        swap.await.unwrap().expect_err("the failover decided before the stop");
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
        let live = state.instances.read().await[0].clone();
        let on_disk = crate::session::Storage::open_unwatched(&row.source_profile).unwrap()
            .load().unwrap().into_iter().find(|stored| stored.id == row.id).unwrap();
        for (place, found) in [("memory", &live), ("disk", &on_disk)] {
            assert_eq!((found.lifecycle_generation, found.is_idle_dormant()),
                (stop.lifecycle_generation, true), "{place}: the owner's stop stands");
            assert_eq!(found.tool, "a", "{place}");
        }
    })).await;
}

#[test]
#[serial_test::serial]
fn a_failover_with_no_stop_in_between_launches() {
    run_with_large_stack(check_failover_with_no_stop_in_between_launches);
}

async fn check_failover_with_no_stop_in_between_launches() {
    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let (launcher, launches, agent) = rate_limited_then_working_launcher(0);
            let fixture = failover_pool_fixture(scope, launcher).await;
            let (state, row, head) = (&fixture.state, &fixture.row, fixture.head);
            Box::pin(lifecycle::failover_account_swap(
                state,
                &row.id,
                "b",
                head,
                row.lifecycle_generation,
            ))
            .await
            .expect("nothing moved the row");
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(state.instances.read().await[0].tool, "b");
            settle_successful_failover(scope, &fixture, &agent).await;
        })
    })
    .await;
}

/// A rate-limit park drops its worker handle but leaves the runner alive. Retiring that runner
/// during the swap must not end the park before the interrupted prompt is continued.
#[test]
#[serial_test::serial]
fn a_failover_over_a_leftover_runner_continues_the_interrupted_prompt() {
    run_with_large_stack(check_failover_over_a_leftover_runner_continues_the_interrupted_prompt);
}

async fn check_failover_over_a_leftover_runner_continues_the_interrupted_prompt() {
    use crate::acp::Event;
    use crate::process::worker_registry::{self, WorkerRecord};

    crate::server::managed::with_managed(|scope| {
        Box::pin(async move {
            let (launcher, _, agent) = rate_limited_then_working_launcher(0);
            let fixture = failover_pool_fixture(scope, launcher).await;
            let (state, row) = (&fixture.state, &fixture.row);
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
                Event::ThinkingStarted,
                Event::RateLimit {
                    info: crate::acp::state::RateLimitInfo {
                        status: "limited".into(),
                        resets_at: Some(
                            crate::time::Timestamp::now() + crate::time::Duration::days(2),
                        ),
                        kind: "weekly".into(),
                    },
                },
                Event::Stopped {
                    reason: "rate_limited".into(),
                    initiator: None,
                },
            ];
            let first = state.acp_event_store.highest_seq(&row.id).unwrap() + 1;
            crate::acp::event_store::test_support::record_projection(
                &state.acp_event_store, &row.id, first, events,
            );
            let head = state.acp_event_store.highest_seq(&row.id).unwrap();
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

            lifecycle::failover_account_swap(state, &row.id, "b", head, row.lifecycle_generation)
                .await
                .expect("nothing moved the row");

            assert!(
                state
                    .acp_event_store
                    .replay_from(&row.id, head + 1)
                    .unwrap()
                    .iter()
                    .any(|frame| matches!(
                        frame.event.as_ref(),
                        Event::RateLimitAutoResumed { manual: true, .. }
                    )),
                "the swap must continue the parked turn"
            );
            assert!(
                state.acp_event_store.replay_from(&row.id, head + 1).unwrap().iter().any(|frame| {
                    matches!(frame.event.as_ref(), Event::UserPromptSent { text, synthesized: true, .. } if text == "finish the migration")
                }),
                "the swap must publish the interrupted prompt as its continuation"
            );
            settle_successful_failover(scope, &fixture, &agent).await;
        })
    })
    .await;
}

/// The pool fixture with `acp.rate_limit_prefer_first_account` on and `limited` accounts
/// limited for a day.
async fn preferring_pool_fixture(
    scope: &mut crate::server::managed::ManagedScope,
    limited: &[&str],
) -> (
    FailoverFixture,
    crate::acp::supervisor::test_support::ScriptedAcpAgent,
) {
    let (launcher, _, agent) = rate_limited_then_working_launcher(0);
    (
        preferring_pool_fixture_with(launcher, scope, limited).await,
        agent,
    )
}

async fn preferring_pool_fixture_with(
    launcher: crate::acp::supervisor::Launcher,
    scope: &mut crate::server::managed::ManagedScope,
    limited: &[&str],
) -> FailoverFixture {
    let fixture = Box::pin(retired_account_fixture(
        scope,
        "a",
        Some(launcher),
        true,
        true,
        false,
    ))
    .await;
    crate::session::config::update_config(|c| c.acp.rate_limit_prefer_first_account = true)
        .unwrap();
    let now = crate::time::Timestamp::now().as_millis();
    for account in limited {
        fixture.state.acp_event_store.record_account_limit(
            &fixture.home.join(account).to_string_lossy(),
            now + 24 * 3_600_000,
            "weekly",
            now,
            false,
        );
    }
    fixture
}

async fn restart_with(
    state: &Arc<AppState>,
    id: &str,
    body: crate::daemon::RestartSessionBody,
) -> (StatusCode, serde_json::Value) {
    let response = Box::pin(restart_session(
        State(state.clone()),
        Path(id.to_owned()),
        HeaderMap::new(),
        Ok(Some(Json(body))),
    ))
    .await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
    });
    (status, body)
}

/// The id file of the tool a restart leaves says nothing about the conversation it returns to,
/// also when the old agent writes it while the launch hooks run.
#[tokio::test]
#[serial_test::serial]
async fn a_tool_switch_ignores_the_id_file_of_the_tool_it_leaves() {
    crate::tmux::test_helpers::require_tmux!();
    let home = crate::session::test_support::isolate_app_dir();
    let _agent = crate::session::test_support::install_login_shell_path_command(
        home.path(),
        "claude",
        "#!/bin/sh\nexec sleep 60\n",
    );
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .unwrap();
    let parked = "11111111-2222-3333-4444-555555555555";
    let mut row = Instance::new("switch-back", home.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.agent_session_id = Some(parked.into());
    row.swap_tool("codex");
    // Codex has launched since.
    row.session_id_file_tool = None;
    row.status = Status::Stopped;
    let _pane =
        crate::tmux::test_helpers::TmuxTestSession::from_name(row.tmux_session().unwrap().name());
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let body = crate::daemon::RestartSessionBody {
        tool: Some("claude".into()),
        ..Default::default()
    };
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeHooks);
    let ((status, response), ()) = tokio::join!(restart_with(&state, &row.id, body), async {
        let entered = tokio::time::timeout(std::time::Duration::from_secs(10), entered);
        entered.await.unwrap().unwrap();
        let codex_id = "99999999-2222-3333-4444-555555555555";
        crate::hooks::write_session_id_via_guard(&row.id, codex_id, None).unwrap();
        release.send(()).unwrap();
    });

    crate::hooks::cleanup_hook_status_dir(&row.id);
    assert!(status.is_success(), "{status}: {response}");
    let stored = crate::session::Storage::open_unwatched("default").unwrap();
    let stored = stored.load().unwrap().remove(0);
    assert_eq!(stored.agent_session_id.as_deref(), Some(parked));
}

/// A switch that fails before it stops the old agent leaves that agent's id file for a switch back,
/// and the new tool does not read it.
#[tokio::test]
#[serial_test::serial]
async fn a_failed_tool_switch_keeps_the_id_file_of_the_agent_still_running() {
    crate::tmux::test_helpers::require_tmux!();
    let home = crate::session::test_support::isolate_app_dir();
    let approve_hooks = |approved| {
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = approved;
        })
        .unwrap();
    };
    approve_hooks(true);
    let _agent = crate::session::test_support::install_login_shell_path_command(
        home.path(),
        "claude",
        "#!/bin/sh\nexec sleep 60\n",
    );
    let (parked, published) = (
        "11111111-2222-3333-4444-555555555555",
        "99999999-2222-3333-4444-555555555555",
    );
    let mut row = Instance::new("failed-switch", home.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.agent_session_id = Some(parked.into());
    row.swap_tool("codex");
    // Codex has launched since.
    row.session_id_file_tool = None;
    row.status = Status::Running;
    let session = row.tmux_session().unwrap();
    let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
    session
        .create(&row.project_path, Some("sleep 60"), "default")
        .unwrap();
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    crate::hooks::write_session_id_via_guard(&row.id, published, None).unwrap();
    let stored = || {
        let storage = crate::session::Storage::open_unwatched("default").unwrap();
        storage.load().unwrap().remove(0)
    };

    let to_claude = crate::daemon::RestartSessionBody {
        tool: Some("claude".into()),
        ..Default::default()
    };
    // The launch is refused after the switch is stored and before the old pane is stopped.
    let (entered, release) =
        lifecycle::launch_hook_gate::arm(&row.id, lifecycle::launch_hook_gate::Stage::BeforeHooks);
    let ((status, _), ()) = tokio::join!(restart_with(&state, &row.id, to_claude), async {
        let entered = tokio::time::timeout(std::time::Duration::from_secs(10), entered);
        entered.await.unwrap().unwrap();
        approve_hooks(false);
        release.send(()).unwrap();
    });
    assert!(!status.is_success(), "{status}");
    assert!(session.exists());
    let file = crate::hooks::read_hook_session_id_any_age(&row.id);
    assert_eq!(file.as_deref(), Some(published));
    let after = stored();
    assert_eq!(
        (after.tool.as_str(), after.agent_session_id.as_deref()),
        ("claude", Some(parked))
    );
    let mut back = after.clone();
    assert_eq!(back.session_id_file_tool.as_deref(), Some("codex"));
    back.swap_tool("codex");
    assert_eq!(back.session_id_file_tool, None);

    approve_hooks(true);
    let (status, response) = restart_with(&state, &row.id, Default::default()).await;
    let file = crate::hooks::read_hook_session_id_any_age(&row.id);
    crate::hooks::cleanup_hook_status_dir(&row.id);
    assert!(status.is_success(), "{status}: {response}");
    assert_eq!(stored().agent_session_id.as_deref(), Some(parked));
    assert_eq!(file, None);
}

/// An id file the launch could not remove stays unread under every tool, and the next launch
/// removes it.
#[tokio::test]
#[serial_test::serial]
async fn an_id_file_that_could_not_be_removed_is_never_read() {
    crate::tmux::test_helpers::require_tmux!();
    let home = crate::session::test_support::isolate_app_dir();
    let _agent = crate::session::test_support::install_login_shell_path_command(
        home.path(),
        "claude",
        "#!/bin/sh\nexec sleep 60\n",
    );
    crate::session::config::update_app_state(|state| {
        state.has_acknowledged_agent_hooks = true;
    })
    .unwrap();
    let parked = "11111111-2222-3333-4444-555555555555";
    let mut row = Instance::new("stuck-file", home.path().to_str().unwrap());
    row.source_profile = "default".into();
    row.tool = "claude".into();
    row.agent_session_id = Some(parked.into());
    row.session_id_file_tool = Some("codex".into());
    row.status = Status::Stopped;
    let _pane =
        crate::tmux::test_helpers::TmuxTestSession::from_name(row.tmux_session().unwrap().name());
    crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
    let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    let stored = || {
        let storage = crate::session::Storage::open_unwatched("default").unwrap();
        storage.load().unwrap().remove(0)
    };

    // A directory in its place makes the removal fail, also for root.
    let file = crate::hooks::ensure_instance_dir_path(&row.id)
        .unwrap()
        .join("session_id");
    std::fs::create_dir(&file).unwrap();
    let (first, response) = restart_with(&state, &row.id, Default::default()).await;
    assert!(first.is_success(), "{first}: {response}");
    let mut back = stored();
    assert!(back.session_id_file_tool.is_some(), "the owner was dropped");
    // Claude may have written it since, so Codex must not read it either.
    back.swap_tool("codex");
    assert!(back
        .session_id_file_tool
        .is_some_and(|owner| owner != "codex"));

    std::fs::remove_dir(&file).unwrap();
    std::fs::write(&file, "99999999-2222-3333-4444-555555555555").unwrap();
    let (second, response) = restart_with(&state, &row.id, Default::default()).await;
    let left = file.exists();
    crate::hooks::cleanup_hook_status_dir(&row.id);
    assert!(second.is_success(), "{second}: {response}");
    assert!(!left);
    let stored = stored();
    assert_eq!(stored.agent_session_id.as_deref(), Some(parked));
    assert_eq!(stored.session_id_file_tool, None);
}

#[test]
#[serial_test::serial]
fn a_restart_moves_a_pooled_session_to_the_first_free_account_if_any() {
    run_with_large_stack(check_restart_moves_a_pooled_session_to_the_first_free_account_if_any);
}

async fn check_restart_moves_a_pooled_session_to_the_first_free_account_if_any() {
    for (limited, requested, expected) in [
        (&["a"][..], None, "b"),
        (&["a"][..], Some("a"), "b"),
        (&["a", "b", "c"][..], None, "a"),
    ] {
        crate::server::managed::with_managed(move |scope| {
            Box::pin(async move {
                let (fixture, agent) = preferring_pool_fixture(scope, limited).await;
                let (state, row) = (&fixture.state, &fixture.row);
                let body = crate::daemon::RestartSessionBody {
                    tool: requested.map(str::to_owned),
                    ..Default::default()
                };

                let (status, response) = restart_with(state, &row.id, body).await;

                let case = format!("{limited:?}, {requested:?}");
                assert!(status.is_success(), "{case}: {status}: {response}");
                assert_eq!(state.instances.read().await[0].tool, expected, "{case}");
                settle_successful_failover(scope, &fixture, &agent).await;
            })
        })
        .await;
    }
}

#[test]
#[serial_test::serial]
fn a_start_or_prompt_wake_of_a_sleeping_pooled_session_moves_it() {
    run_with_large_stack(check_sleeping_pooled_session_wakes_on_free_account);
}

async fn check_sleeping_pooled_session_wakes_on_free_account() {
    // (user stop rather than the idle stop, start rather than a prompt wake)
    for (stopped, start) in [(true, true), (false, false), (true, false)] {
        crate::server::managed::with_managed(move |scope| {
            Box::pin(async move {
                let (fixture, agent) = preferring_pool_fixture(scope, &["a"]).await;
                let (state, row) = (&fixture.state, &fixture.row);
                if stopped {
                    let response = Box::pin(stop_session(
                        State(state.clone()),
                        Path(row.id.clone()),
                        axum::body::Bytes::new(),
                    ))
                    .await
                    .into_response();
                    assert!(response.status().is_success(), "{}", response.status());
                    assert_eq!(state.instances.read().await[0].status, Status::Stopped);
                } else {
                    use crate::session::SessionStore;
                    let state = state.clone();
                    let profile = row.source_profile.clone();
                    let id = row.id.clone();
                    tokio::task::spawn_blocking(move || {
                        let native = crate::server::session_store::NativeSessionStore::open(
                            state,
                            &profile,
                            Some(id.clone()),
                        )
                        .unwrap();
                        (&native as &dyn SessionStore)
                            .update(|rows, _| {
                                rows.iter_mut()
                                    .find(|row| row.id == id)
                                    .unwrap()
                                    .mark_idle_dormant();
                                Ok(())
                            })
                            .unwrap();
                    })
                    .await
                    .unwrap();
                }

                if start {
                    let response = Box::pin(start_session(
                        State(state.clone()),
                        Path(row.id.clone()),
                        HeaderMap::new(),
                        None,
                        Ok(None),
                    ))
                    .await
                    .into_response();
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                        .await
                        .unwrap();
                    assert!(status.is_success(), "{status}: {body:?}");
                } else {
                    let touch = Box::pin(
                        state
                            .session_service
                            .touch_and_wake_on_prompt(&row.id, false),
                    )
                    .await;
                    let crate::server::session_service::PromptTouch::Touched {
                        resume_reservation: Some(reservation),
                        ..
                    } = touch
                    else {
                        panic!("stopped: {stopped}: the prompt did not wake the session");
                    };
                    let storage = Storage::open_reference(&row.source_profile).unwrap();
                    let stored = storage
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|stored| stored.id == row.id)
                        .unwrap();
                    let attempt = reservation.establishment.as_ref().unwrap();
                    assert_eq!(stored.tool, "b");
                    assert!(!stored.is_idle_dormant());
                    assert!(attempt.matches_pending(&stored, &storage).unwrap());
                    assert_eq!(
                        attempt.target,
                        crate::acp::establishment::EstablishmentTarget::Load {
                            session_id: row.acp_session_id.clone().unwrap(),
                            import: false,
                        }
                    );
                }

                let case = format!("stopped: {stopped}, start: {start}");
                assert_eq!(state.instances.read().await[0].tool, "b", "{case}");
                if start {
                    settle_successful_failover(scope, &fixture, &agent).await;
                }
            })
        })
        .await;
    }
}

/// A plain restart's move to the first free account, refused by that account for a rate limit,
/// restarts the session on its own account instead, and the limit is recorded against the
/// account that refused, never the one the session went back to.
#[test]
#[serial_test::serial]
fn a_restart_whose_preferred_account_is_limited_stays_on_its_account() {
    run_with_large_stack(check_restart_whose_preferred_account_is_limited_stays_on_its_account);
}

async fn check_restart_whose_preferred_account_is_limited_stays_on_its_account() {
    crate::server::managed::with_managed(move |scope| {
        Box::pin(async move {
            let (launcher, launches, agent) = rate_limited_then_working_launcher(1);
            let fixture = preferring_pool_fixture_with(launcher, scope, &["a"]).await;
            let (state, row) = (&fixture.state, &fixture.row);
            let key = |account: &str| {
                std::fs::canonicalize(dirs::home_dir().unwrap())
                    .unwrap()
                    .join(account)
                    .to_string_lossy()
                    .into_owned()
            };

            let (status, response) = restart_with(state, &row.id, Default::default()).await;

            assert!(status.is_success(), "{status}: {response}");
            assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 2);
            assert_eq!(state.instances.read().await[0].tool, "a");
            let on_b = state.acp_event_store.account_state(&key("b")).unwrap();
            assert!(
                on_b.window("usage")
                    .is_some_and(|w| w.until_ms > crate::time::Timestamp::now().as_millis()),
                "the account that refused keeps its limit"
            );
            let on_a = state.acp_event_store.account_state(&key("a")).unwrap();
            assert!(on_a.window("usage").is_none(), "a never saw b's window");
            settle_successful_failover(scope, &fixture, &agent).await;
        })
    })
    .await;
}

async fn restart_through_pool<'a>(
    scope: &mut crate::server::managed::ManagedScope,
    fixture: &FailoverFixture,
    first_agent: crate::acp::supervisor::test_support::ScriptedAcpAgent,
    cases: impl IntoIterator<Item = (crate::daemon::RestartSessionBody, &'a str, bool)>,
) -> (
    crate::acp::supervisor::test_support::ScriptedAcpAgent,
    crate::server::managed::ManagedClient,
) {
    let mut first_agent = Some(first_agent);
    let mut previous: Option<(
        crate::acp::supervisor::test_support::ScriptedAcpAgent,
        crate::server::managed::ManagedClient,
    )> = None;
    for (body, tool, pinned) in cases {
        let agent = first_agent.take().unwrap_or_else(|| {
            // Each managed runner publishes a write-once original birth proof.
            let agent = crate::acp::supervisor::test_support::ScriptedAcpAgent::new();
            scope.route_future_launches(agent.managed_launcher());
            agent
        });
        let (status, response) = restart_with(&fixture.state, &fixture.row.id, body).await;
        assert!(
            status.is_success(),
            "{tool}, pinned={pinned}: {status}: {response}"
        );
        let managed = observe_account_launch(scope, fixture, &agent).await;
        if let Some((original, _)) = previous.replace((agent, managed)) {
            assert!(
                original.native_reaped(),
                "restart must retire the original Native peer"
            );
        }
        let rows = fixture.state.instances.read().await;
        assert_eq!(
            (rows[0].tool.as_str(), rows[0].account_pinned),
            (tool, pinned)
        );
    }
    previous.expect("at least one restart")
}

/// Naming one pool account pins the session there; naming the pool's agent frees it again.
#[test]
#[serial_test::serial]
fn naming_a_pool_account_pins_the_session_and_naming_its_agent_frees_it() {
    run_with_large_stack(check_naming_a_pool_account_pins_and_frees_the_session);
}

async fn check_naming_a_pool_account_pins_and_frees_the_session() {
    crate::server::managed::with_managed(move |scope| {
        Box::pin(async move {
            let (fixture, agent) = preferring_pool_fixture(scope, &[]).await;
            let cases = [
                (
                    crate::daemon::RestartSessionBody {
                        tool: Some("c".into()),
                        ..Default::default()
                    },
                    "c",
                    true,
                ),
                (Default::default(), "c", true),
                (account_swap_body(Some("b")), "b", true),
                (
                    crate::daemon::RestartSessionBody {
                        tool: Some("a".into()),
                        ..Default::default()
                    },
                    "a",
                    false,
                ),
            ];
            let (agent, managed) =
                Box::pin(restart_through_pool(scope, &fixture, agent, cases)).await;
            let row = fixture.state.instances.read().await[0].clone();
            assert!(!lifecycle::account_targets(&row).is_empty());
            settle_account_launch(&fixture, &agent, &managed).await;
        })
    })
    .await;
}

/// Freeing a pinned session onto a free account whose conversation copy fails refuses the
/// restart and leaves the session on its account, still pinned.
#[test]
#[serial_test::serial]
fn a_pool_move_that_cannot_carry_the_conversation_leaves_the_session_where_it_was() {
    run_with_large_stack(check_pool_move_refuses_missing_conversation);
}

async fn check_pool_move_refuses_missing_conversation() {
    crate::server::managed::with_managed(move |scope| {
        Box::pin(async move {
            let (fixture, agent) = preferring_pool_fixture(scope, &[]).await;
            let (state, row) = (&fixture.state, &fixture.row);
            let restart_on = |tool: &str| crate::daemon::RestartSessionBody {
                tool: Some(tool.into()),
                ..Default::default()
            };
            let (status, response) = restart_with(state, &row.id, restart_on("c")).await;
            assert!(status.is_success(), "{status}: {response}");
            let managed = observe_account_launch(scope, &fixture, &agent).await;
            for account in ["a", "c"] {
                std::fs::remove_dir_all(fixture.home.join(account).join("projects")).unwrap();
            }

            let (status, response) = restart_with(state, &row.id, restart_on("a")).await;

            assert!(!status.is_success(), "the transcript is gone: {response}");
            let now = state.instances.read().await[0].clone();
            assert_eq!((now.tool.as_str(), now.account_pinned), ("c", true));
            assert_eq!(
                agent
                    .calls()
                    .iter()
                    .filter(|call| call["method"] == "initialize")
                    .count(),
                1,
                "missing transcript must refuse before launching on a"
            );
            settle_account_launch(&fixture, &agent, &managed).await;
        })
    })
    .await;
}

/// Freeing a pinned session while every account is limited unpins it where it is.
#[test]
#[serial_test::serial]
fn freeing_a_pinned_session_with_no_free_account_keeps_its_account() {
    run_with_large_stack(check_freeing_pinned_session_keeps_limited_account);
}

async fn check_freeing_pinned_session_keeps_limited_account() {
    crate::server::managed::with_managed(move |scope| {
        Box::pin(async move {
            let (fixture, agent) = preferring_pool_fixture(scope, &["a", "b", "c"]).await;
            let cases = [("c", true), ("a", false)].map(|(tool, pinned)| {
                (
                    crate::daemon::RestartSessionBody {
                        tool: Some(tool.into()),
                        ..Default::default()
                    },
                    "c",
                    pinned,
                )
            });
            let (agent, managed) =
                Box::pin(restart_through_pool(scope, &fixture, agent, cases)).await;
            settle_account_launch(&fixture, &agent, &managed).await;
        })
    })
    .await;
}

#[test]
#[serial_test::serial]
fn a_restart_onto_the_pool_from_another_account_starts_on_its_first_free_account() {
    run_with_large_stack(
        check_restart_onto_the_pool_from_another_account_starts_on_its_first_free_account,
    );
}

async fn check_restart_onto_the_pool_from_another_account_starts_on_its_first_free_account() {
    crate::server::managed::with_managed(move |scope| {
        Box::pin(async move {
            let (fixture, agent) = preferring_pool_fixture(scope, &["b"]).await;
            let (state, row) = (&fixture.state, &fixture.row);
            crate::session::config::update_config(|c| {
                c.acp.rate_limit_failover_accounts = vec!["b".into(), "c".into()];
            })
            .unwrap();

            let (status, body) = restart_with(
                state,
                &row.id,
                crate::daemon::RestartSessionBody {
                    tool: Some("b".into()),
                    ..Default::default()
                },
            )
            .await;

            assert!(status.is_success(), "{status}: {body}");
            assert_eq!(state.instances.read().await[0].tool, "c");
            settle_successful_failover(scope, &fixture, &agent).await;
        })
    })
    .await;
}
async fn project_current(state: &Arc<AppState>) -> anyhow::Result<Vec<SessionResponse>> {
    let workers = state.acp_supervisor.worker_states_snapshot().await;
    project_sessions(state, &workers, &queue_control_states(state).await).await
}

#[tokio::test]
async fn subagent_rows_use_the_live_root_when_assignment_storage_fails() {
    use crate::acp::state::Event;

    let home = crate::session::test_support::isolate_app_dir();
    let project = crate::session::test_support::project_dir(home.as_ref());
    for prior_root in [None, Some("old-root")] {
        let mut row = Instance::new("Subagents", &project);
        row.runtime = crate::session::View::Structured;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        let metadata = crate::acp::event_sender::EventMetadata::history();
        let assigned = |root: &str| Event::AcpSessionAssigned {
            acp_session_id: root.into(),
            connection_ready: false,
            native_subject: None,
        };
        if let Some(prior) = prior_root {
            state
                .acp_event_store
                .record(&id, 1, &assigned(prior), &metadata)
                .unwrap();
        }
        state
            .acp_supervisor
            .test_insert_worker_with_native_handoff(&id, "live-root", None)
            .await;
        state.acp_event_store.test_set_writes_failing(true);
        assert!(state
            .acp_event_store
            .record(&id, 2, &assigned("live-root"), &metadata)
            .is_err());
        state.acp_event_store.test_set_writes_failing(false);
        // The load announced this grandchild's parent without a state, so it has no row.
        for (seq, child, parent) in [
            (3, "direct", "live-root"),
            (4, "grandchild", "unlogged-parent"),
            (5, "old-child", "old-root"),
        ] {
            let event = Event::SubagentUpdated {
                subagent: serde_json::from_value(serde_json::json!({
                    "session_id": child, "parent_session_id": parent, "state": "running"
                }))
                .unwrap(),
                at: crate::time::Timestamp::now(),
            };
            state
                .acp_event_store
                .record(&id, seq, &event, &metadata)
                .unwrap();
        }
        let rows = project_current(&state).await.unwrap();
        assert_eq!(rows[0].subagents_total, 1, "prior root: {prior_root:?}");
        assert_eq!(
            rows[0]
                .subagents
                .iter()
                .map(|child| child.id.as_str())
                .collect::<Vec<_>>(),
            ["direct"]
        );

        // A running replacement with no assigned root must not revive the stored roster.
        state
            .acp_event_store
            .record(&id, 6, &assigned("live-root"), &metadata)
            .unwrap();
        state.acp_supervisor.test_remove_worker(&id).await;
        state.acp_supervisor.test_insert_worker(&id).await;
        let rows = project_current(&state).await.unwrap();
        assert_eq!(rows[0].subagents_total, 0);
        assert!(rows[0].subagents.is_empty());
    }
}

/// The list says how many messages each daemon queue holds and what it waits on, as a prompt
/// sent now would be told, so a sidebar row shows both without the session being opened.
#[tokio::test]
#[serial_test::serial]
async fn the_list_projects_each_queues_count_and_what_it_waits_on() {
    use crate::acp::dispatch::QueueReason;
    use crate::server::managed::with_managed;
    use crate::server::test_support;

    with_managed(|scope| {
        Box::pin(async move {
            // label, queued texts, worker running, turn running, steerable, queue reason.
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
            let mut ids = Vec::new();
            let mut originals = Vec::new();
            for (label, texts, running, turn, steerable, _) in &cases {
                let mut live = test_support::managed_control_session_as(
                    scope, label, "claude", "claude", None, *steerable, None,
                )
                .await;
                let id = live.id().to_owned();
                if *turn {
                    live.start_prompt("working").await;
                }
                if *label == "parked" {
                    live.park_window(
                        "interrupted work",
                        "usage",
                        crate::time::Timestamp::now() + crate::time::Duration::hours(1),
                    )
                    .await;
                }
                if !running {
                    // Captured physical retirement, not an owner Stop and not a fake worker.
                    live.client.retire_connection().await.unwrap();
                    assert!(!live.state.acp_supervisor.is_running(&id).await);
                }
                let fold = live
                    .wait_control(|fold| fold.turn_active == *turn && fold.steering == *steerable)
                    .await;
                assert_eq!(
                    (fold.turn_active, fold.steering),
                    (*turn, *steerable),
                    "{label}"
                );
                for (index, text) in texts.iter().enumerate() {
                    live.state
                        .session_service
                        .enqueue_prompt(
                            &id,
                            format!("{label}-prompt-{index}"),
                            (*text).into(),
                            Vec::new(),
                            None,
                            crate::server::session_service::QueueSender::default(),
                        )
                        .await
                        .unwrap();
                }
                ids.push(id);
                originals.push(live);
            }
            let state = scope.state.clone();
            let mut workers = state.acp_supervisor.worker_states_snapshot().await;
            // This test supplies a sampled worker-state map to the projection. It does
            // not mutate the real original's Current owner, proof, or readiness.
            workers.insert(
                ids[6].clone(),
                crate::acp::supervisor::WorkerSnapshot {
                    state: crate::daemon::AcpWorkerState::Resuming,
                    start: None,
                    native_session_id: None,
                },
            );
            let controls = queue_control_states(&state).await;
            let projected = project_sessions(&state, &workers, &controls).await.unwrap();
            let response: Vec<_> = ids
                .iter()
                .map(|id| {
                    projected
                        .iter()
                        .find(|row| row.id == *id)
                        .expect("the actual original is projected")
                })
                .collect();
            assert!(response[5].rate_limit.is_some(), "the park is projected");
            assert_eq!(
                response[6].acp_worker_state,
                crate::daemon::AcpWorkerState::Resuming
            );
            for (((label, texts, .., expected), id), row) in cases.iter().zip(&ids).zip(&response) {
                assert_eq!(row.id, *id, "{label}");
                assert_eq!(row.queued_count, texts.len(), "{label}");
                assert_eq!(row.queue_reason, *expected, "{label}");
            }
            let json = serde_json::to_value(response[4]).unwrap();
            assert!(json.get("queued_count").is_none() && json.get("queue_reason").is_none());
            let json = serde_json::to_value(response[0]).unwrap();
            assert_eq!(
                (json["queued_count"].as_u64(), json["queue_reason"].as_str()),
                (Some(1), Some("turn_active"))
            );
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
            // All original prompt/native observers remain in custody until assertions finish.
            for original in &originals {
                original.client.shutdown().await.unwrap();
            }
        })
    })
    .await;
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
        container_runtime: None,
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
        container_runtime: None,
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
    row.runtime = crate::session::View::Structured;
    row.acp_session_id = Some("retained-conversation".into());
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
        container_runtime: None,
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
            row.runtime = crate::session::View::Structured;
            row.acp_session_id = Some("retained-conversation".into());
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
            container_runtime: None,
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
            HeaderMap::new(),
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
        HeaderMap::new(),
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
    worker.runtime = crate::session::View::Structured;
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

    let response = session_surfaces(State(state.clone()), Path("missing".into()))
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers()[crate::daemon::ERROR_CODE_HEADER],
        "session_not_found",
        "the surfaces refusal names the missing Session in its error code",
    );
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn surfaces_refuse_in_cityhall_mode() -> anyhow::Result<()> {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut pane = Instance::new("surfaces cityhall", "/tmp");
    pane.source_profile = "default".into();
    let state = crate::server::test_support::build_test_app_state_cityhall(vec![pane.clone()]);
    let (status, _) = surfaces_body(&state, pane.id.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = surfaces_body(&state, "missing".into()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
#[serial_test::serial]
async fn stop_session_if_highest_seq_and_initiator() {
    let _home = crate::session::test_support::isolate_app_dir();
    let mut inst = Instance::new("stop-if-6765", "/tmp/stop-if-6765");
    inst.runtime = crate::session::View::Structured;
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
    use crate::acp::event_sender::EventMetadata;
    let prompt = crate::acp::state::test_support::prompt("hello");
    state
        .acp_event_store
        .record(&id, 1, &prompt, &EventMetadata::host(&prompt))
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
            &EventMetadata::history(),
        )
        .expect("record 2");
    state
        .acp_supervisor
        .hydrate_seqs(state.acp_event_store.all_session_seqs().unwrap());
    // Direct store writes model preexisting history. Seed it before publication warms the fold.
    state
        .runtime
        .publish(&state)
        .await
        .expect("publish runtime");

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
    let next_prompt = crate::acp::state::test_support::prompt("persist allocated activity");
    state
        .acp_event_store
        .record(&id, 3, &next_prompt, &EventMetadata::host(&next_prompt))
        .expect("record allocated sequence");
    state
        .acp_supervisor
        .test_install_attached_without_runner(&id)
        .await;

    // Matching if_highest_seq + initiator -> 200 with outcome.stopped_at_seq == 3.
    let resp = stop_session(
        State(std::sync::Arc::clone(&state)),
        Path(id.clone()),
        axum::body::Bytes::from_static(br#"{"if_highest_seq":3,"initiator":"cos-reaper"}"#),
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
    assert_eq!(json["outcome"]["stopped_at_seq"], 3);

    let events = state.acp_event_store.replay_from(&id, 3).unwrap();
    assert!(
        events.iter().any(|stored| {
            matches!(stored.event.as_ref(), crate::acp::Event::Stopped { reason, initiator }
            if reason == "user_stopped" && initiator.as_deref() == Some("cos-reaper"))
        }),
        "{events:?}"
    );
}

/// Hiding a session or its group is stored and published, and a missing target is refused. A
/// group's hide needs no sessions write. The group here exists only as a parent, under a name
/// that looks like one of AoE's own.
#[tokio::test]
#[serial_test::serial]
async fn hiding_a_session_or_a_group_is_stored_and_published() -> anyhow::Result<()> {
    use crate::daemon::{GroupLocation, HideGroupBody};
    let _guard = crate::session::test_support::isolate_app_dir();
    let mut row = Instance::new("hide", "/tmp/hide");
    row.source_profile = "receipt".into();
    let parent = "__aoe_hidden_section__";
    row.group_path = format!("{parent}/child");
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

    for (by_group, hidden, found) in [
        (false, true, true),
        (false, false, true),
        (true, true, true),
        (true, true, true),
        (true, false, true),
        (true, false, true),
        (false, true, false),
        (true, true, false),
    ] {
        let case = format!("by_group={by_group} hidden={hidden} found={found}");
        let response = if by_group {
            let group = GroupLocation {
                profile: "receipt".into(),
                path: if found { parent } else { "missing" }.into(),
            };
            let body = Ok(Json(HideGroupBody { group, hidden }));
            let _fail = crate::server::test_support::fail_session_writes_for_test("receipt");
            crate::server::api::hide_group(State(state.clone()), body).await
        } else {
            let id = if found { id.as_str() } else { "missing" };
            let body = Ok(Json(UpdateHiddenBody { hidden }));
            update_session_hidden(State(state.clone()), Path(id.into()), body)
                .await
                .into_response()
        };
        let (status, hidden) = match found {
            true => (StatusCode::OK, hidden),
            false => (StatusCode::NOT_FOUND, false),
        };
        assert_eq!(response.status(), status, "{case}");
        let (rows, groups) = storage.load_with_groups()?;
        let group_hidden = groups.iter().any(|group| group.hidden_at.is_some());
        let stored = (rows[0].is_hidden(), group_hidden);
        assert_eq!(stored, (hidden && !by_group, hidden && by_group), "{case}");
        let snapshot = state.runtime.snapshot(&state).await?;
        let session = &snapshot.value.contents.sessions[0];
        let published = (session.hidden, session.hidden_group.as_deref());
        let group = (hidden && by_group).then_some(parent);
        assert_eq!(published, (hidden, group), "{case}");
    }
    Ok(())
}
