//! Daemon-side orchestration for attaching a repo to a live session.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::session::attach_project::{
    AttachMetadataUnconfirmed, AttachOutcome, AttachPrimaryRecovered,
    AttachPrimaryRecoveryRequired, AttachRefusedWithRetainedPaths, AttachReplanRefused,
    AttachRollbackIncomplete, AttachRolledBack, ExistingBranch,
};

use super::AppState;

/// What happened to the session's worker after the repo was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkerOutcome {
    /// Nothing had to be stopped, because nothing had to move.
    NotRunning,
    /// Stopped for the conversion and started again against the stored ACP session id, so
    /// the transcript is intact and the agent comes up in the workspace.
    Restarted,
    /// The repo is recorded but the session could not be started again.
    RestartFailed(String),
}

#[derive(Debug)]
pub(crate) enum AttachError {
    NotFound,
    Refused(crate::daemon::ApiErrorCode),
    Unconfirmed,
    /// A turn is in flight.
    TurnInFlight,
    /// `sandbox.required` refuses the restart, or the global config could not be read.
    SandboxPolicy(anyhow::Error),
    /// Validation, git, or persistence failure from the session-domain half.
    Rejected(anyhow::Error),
}

impl std::fmt::Display for AttachError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttachError::NotFound => write!(f, "session not found"),
            AttachError::Refused(code) => f.write_str(code.as_str()),
            AttachError::Unconfirmed => f.write_str("attachment outcome unconfirmed"),
            AttachError::TurnInFlight => write!(
                f,
                "the agent is mid-turn; wait for it to finish or cancel the turn, \
                 then attach the project again"
            ),
            AttachError::Rejected(m) | AttachError::SandboxPolicy(m) => write!(f, "{m}"),
        }
    }
}

/// Attach `repo_path` to session `id`, stopping and starting it around the
/// conversion when the conversion moves it.
pub(crate) async fn attach_project(
    state: &Arc<AppState>,
    id: &str,
    repo_path: &Path,
    on_existing: ExistingBranch,
    strict: bool,
) -> Result<(AttachOutcome, WorkerOutcome), AttachError> {
    let Some(_submission) = state
        .session_service
        .prompt_submission_for_session(id)
        .await
    else {
        return Err(AttachError::NotFound);
    };
    let lock = state.instance_lock(id).await;
    let _guard = lock.lock().await;
    // The conversion's Stop advances the generation a kept clear is bound to, which would
    // drop the clear and let the restart resume the id it cleared. The caller holds the
    // profile namespace.
    if !super::acp_events::drain_unstored_session_changes(state, id).await {
        return Err(AttachError::Refused(
            crate::daemon::ApiErrorCode::SessionChangesUnsaved,
        ));
    }
    let profile = {
        use crate::daemon::ApiErrorCode;
        let rows = state.instances.read().await;
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .ok_or(AttachError::NotFound)?;
        if strict {
            if row.is_trashed() {
                return Err(AttachError::Refused(ApiErrorCode::SessionTrashed));
            }
            if row.is_archived() {
                return Err(AttachError::Refused(ApiErrorCode::SessionArchived));
            }
            if row.status.blocks_worktree_edit() {
                return Err(AttachError::Refused(ApiErrorCode::SessionRunning));
            }
        }
        row.source_profile.clone()
    };
    let was_running = matches!(
        state.acp_supervisor.worker_state(id).await,
        crate::daemon::AcpWorkerState::Running
    );
    if was_running && turn_in_flight(state, id).await? {
        return Err(AttachError::TurnInFlight);
    }
    // Plan through the bound native store. Validation happens before stopping
    // workers or touching git; attach_planned repeats it under lifecycle exclusion.
    let plan_id = id.to_owned();
    let repo = repo_path.to_path_buf();
    let (instance, plan, restarts, original_identity) =
        run_blocking(state, &profile, id, move |storage| {
            let instance = storage
                .load()?
                .into_iter()
                .find(|row| row.id == plan_id)
                .ok_or(crate::session::SessionGone)?;
            let plan = crate::session::attach_project::plan(
                &instance,
                storage.storage().profile(),
                &repo,
                on_existing,
            )?;
            if let Some(worktree) = plan.moved_worktree() {
                ensure_worktree_unshared(storage.storage(), &instance.id, worktree)?;
            }
            plan.check_placement_filesystems()?;
            let restarts =
                crate::session::attach_project::needs_restart(&plan, instance.is_sandboxed());
            let original_identity = if restarts {
                Some(
                    crate::session::AnchoredDir::open_traversal(Path::new(&instance.project_path))?
                        .directory_identity()?,
                )
            } else {
                None
            };
            Ok((instance, plan, restarts, original_identity))
        })
        .await
        .map_err(|error| {
            if error.is::<crate::session::SessionGone>() {
                AttachError::NotFound
            } else {
                AttachError::Rejected(error)
            }
        })?;
    // `sandbox.required` would refuse the restart after the move.
    if restarts {
        crate::session::config::enforce_sandbox(instance.is_sandboxed())
            .map_err(AttachError::SandboxPolicy)?;
    }
    if restarts && was_running {
        state
            .acp_supervisor
            .shutdown_and_wait(id, std::time::Duration::from_secs(5))
            .await
            .map_err(|error| {
                let error = anyhow::anyhow!("could not stop the current worker: {error}");
                if strict {
                    unconfirmed(id, &error)
                } else {
                    AttachError::Rejected(error)
                }
            })?;
    }
    let quiesced = if restarts {
        let mut instance = instance.clone();
        let quiesced = run_blocking(state, &profile, id, move |storage| {
            if strict && !instance.is_structured() {
                instance.last_error_check = None;
                instance.detection = Default::default();
                crate::tmux::refresh_session_cache();
                instance.update_status_once(None, None);
                if instance.status.blocks_worktree_edit() {
                    return Ok(None);
                }
            }
            crate::session::attach_project::quiesce_for_conversion(
                storage,
                &instance,
                original_identity,
            )
            .map(Some)
        })
        .await
        .map_err(|error| {
            if strict {
                unconfirmed(id, &error)
            } else {
                AttachError::Rejected(error)
            }
        })?;
        quiesced.ok_or(AttachError::Refused(
            crate::daemon::ApiErrorCode::SessionRunning,
        ))?
    } else {
        crate::session::attach_project::Quiesced::default()
    };
    let attach_id = id.to_owned();
    let original_path = PathBuf::from(&instance.project_path);
    let result = run_blocking(state, &profile, id, move |storage| {
        if let Some(identity) = original_identity {
            let path = Path::new(&instance.project_path);
            crate::session::attach_project::verify_restore_target(path, path, Some(identity))?;
        }
        crate::session::attach_project::attach_planned(
            storage,
            &attach_id,
            &instance,
            plan,
            quiesced.lifecycle_generation,
        )
    })
    .await;
    let mut outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            if error.is::<AttachMetadataUnconfirmed>() {
                return Err(unconfirmed(id, &error));
            }
            if error.is::<AttachPrimaryRecoveryRequired>() || error.is::<AttachPrimaryRecovered>() {
                return Err(AttachError::Rejected(error));
            }
            // Only restore a rejected/precommit conversion. A durable write
            // whose canonical adoption failed must not be 'undone' on disk.
            if !error.is::<crate::session::SessionCommitApplied>()
                && !error.is::<crate::session::NativeStoreUnavailable>()
                && !error.is::<AttachRollbackIncomplete>()
            {
                let warnings = restore_after_failure(
                    state,
                    id,
                    &profile,
                    quiesced,
                    was_running && restarts,
                    original_path,
                )
                .await;
                if strict
                    && warnings.is_empty()
                    && (error.is::<AttachRolledBack>()
                        || error.is::<AttachReplanRefused>()
                        || error.is::<AttachRefusedWithRetainedPaths>())
                {
                    return Err(AttachError::Rejected(error));
                }
                if !warnings.is_empty() && !strict {
                    return Err(AttachError::Rejected(error.context(format!(
                        "restoring the previous session after the failed attachment also failed: {}", warnings.join("; ")))));
                }
            }
            return Err(if strict {
                unconfirmed(id, &error)
            } else {
                AttachError::Rejected(error)
            });
        }
    };
    // Every write above has already adopted a complete canonical profile.
    // There is no hand-patched cache row and no second unlocked disk read.
    if !restarts {
        return Ok((outcome, WorkerOutcome::NotRunning));
    }
    let resume_id = id.to_owned();
    let (pane_warnings, pane_failure) = run_blocking(state, &profile, id, move |storage| {
        Ok(crate::session::attach_project::resume_after_conversion(
            storage, &resume_id, quiesced, None,
        ))
    })
    .await
    .unwrap_or_else(|error| (Vec::new(), Some(format!("{error:#}"))));
    outcome.warnings.extend(pane_warnings);
    if let Some(message) = pane_failure {
        return Ok((outcome, WorkerOutcome::RestartFailed(message)));
    }
    let worker = if was_running {
        spawn_worker(state, id, None).await
    } else if quiesced.pane_was_live {
        WorkerOutcome::Restarted
    } else {
        WorkerOutcome::NotRunning
    };
    Ok((outcome, worker))
}

pub(crate) async fn recover_pending_moves(state: &Arc<AppState>) {
    if state.read_only {
        return;
    }
    let _namespace = state.profile_namespace.read().await;
    let pending = state
        .instances
        .read()
        .await
        .iter()
        .filter_map(|row| {
            row.pending_attach_move.as_ref()?;
            Some((row.id.clone(), row.source_profile.clone()))
        })
        .collect::<Vec<_>>();
    for (id, profile) in pending {
        let lock = state.instance_lock(&id).await;
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        let recovering = id.clone();
        if let Err(error) = run_blocking(state, &profile, &id, move |store| {
            crate::session::attach_project::recover_pending_move(store, &recovering)
        })
        .await
        {
            tracing::warn!(target: "session.attach", session = %id,
                error = %format_args!("{error:#}"), "attachment recovery retained");
        }
    }
}

fn unconfirmed(id: &str, error: &anyhow::Error) -> AttachError {
    tracing::warn!(target: "session.attach", session = %id, error = %format_args!("{error:#}"), "attachment outcome unconfirmed");
    AttachError::Unconfirmed
}

/// Include queued worker events before deciding whether attachment is safe.
async fn turn_in_flight(state: &Arc<AppState>, id: &str) -> Result<bool, AttachError> {
    let supervisor = Arc::clone(&state.acp_supervisor);
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || supervisor.has_in_flight_turn(&id))
        .await
        .map_err(|error| AttachError::Rejected(error.into()))
}

/// Refuses to move a worktree away from another Session that works in it.
fn ensure_worktree_unshared(
    storage: &crate::session::Storage,
    id: &str,
    worktree: &Path,
) -> anyhow::Result<()> {
    let registry = storage.sessions_path().to_path_buf();
    let (id, worktree) = (id.to_owned(), worktree.to_path_buf());
    // Another Session's path may be on a stalled mount.
    let sample = super::alias_io::sample(storage.profile(), "attach-worktree-claims", move || {
        let worktree = worktree.canonicalize()?;
        crate::session::Storage::checkout_claimed_elsewhere(&registry, &id, &worktree, true)
    });
    match (sample.fresh, sample.value.as_deref()) {
        (true, Some(Ok(None))) => Ok(()),
        (true, Some(Ok(Some(other)))) => anyhow::bail!(
            "'{other}' works in the same worktree, and adding a project would move it away from \
             there. Nothing was changed. Create a new session with both projects instead."
        ),
        (_, value) => {
            let error = value.and_then(|value| value.as_ref().err());
            tracing::warn!(target: "session.attach", ?error, "could not check which sessions use the worktree");
            anyhow::bail!(
                "AoE could not check whether another session uses this worktree. Nothing was \
                 changed. Try again."
            )
        }
    }
}

async fn run_blocking<T, F>(
    state: &Arc<AppState>,
    profile: &str,
    id: &str,
    action: F,
) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce(&dyn crate::session::SessionStore) -> anyhow::Result<T> + Send + 'static,
{
    let worker_state = state.clone();
    let profile = profile.to_owned();
    let id = id.to_owned();
    let failure_profile = profile.clone();
    let result = tokio::task::spawn_blocking(move || {
        let store =
            super::session_store::NativeSessionStore::open(worker_state, &profile, Some(id))?;
        action(&store)
    })
    .await?;
    if result.as_ref().is_err_and(|error| {
        error.is::<AttachRollbackIncomplete>() || error.is::<AttachMetadataUnconfirmed>()
    }) {
        state
            .mark_reload_failure(crate::daemon::RuntimeHealth::Degraded {
                code: crate::daemon::ReloadFailureCode::ProfileData,
                profiles: vec![failure_profile],
            })
            .await;
    }
    result
}

async fn restore_after_failure(
    state: &Arc<AppState>,
    id: &str,
    profile: &str,
    quiesced: crate::session::attach_project::Quiesced,
    respawn_worker: bool,
    original_path: PathBuf,
) -> Vec<String> {
    let resume_id = id.to_owned();
    let verify_path = original_path.clone();
    let (mut warnings, pane_failure) = run_blocking(state, profile, id, move |storage| {
        Ok(crate::session::attach_project::resume_after_conversion(
            storage,
            &resume_id,
            quiesced,
            Some(&verify_path),
        ))
    })
    .await
    .unwrap_or_else(|error| (Vec::new(), Some(format!("{error:#}"))));
    let can_respawn = pane_failure.is_none();
    warnings.extend(pane_failure);
    for warning in &warnings {
        tracing::warn!(target: "session.attach", session = %id,
            "could not restore the session after a failed attach: {warning}");
    }
    if respawn_worker && can_respawn {
        if let WorkerOutcome::RestartFailed(error) = spawn_worker(
            state,
            id,
            Some((&original_path, quiesced.original_identity)),
        )
        .await
        {
            tracing::warn!(target: "session.attach", session = %id,
                "could not restart the worker after a failed attach: {error}");
            warnings.push(error);
        }
    }
    warnings
}

/// Start the session's worker again, in the workspace the conversion produced.
async fn spawn_worker(
    state: &Arc<AppState>,
    id: &str,
    restore: Option<(&std::path::Path, Option<crate::session::DirectoryIdentity>)>,
) -> WorkerOutcome {
    // The caller holds the profile namespace and the instance lock.
    if !super::acp_events::drain_unstored_session_changes(state, id).await {
        return WorkerOutcome::RestartFailed(super::acp_events::SessionChangesUnsaved.to_string());
    }
    let (mut request, expected) = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return WorkerOutcome::RestartFailed("session disappeared mid-restart".to_string());
        };
        if let Some((path, identity)) = restore {
            if let Err(error) = crate::session::attach_project::verify_restore_target(
                std::path::Path::new(&inst.project_path),
                path,
                identity,
            ) {
                return WorkerOutcome::RestartFailed(format!("{error:#}"));
            }
        }
        let request = crate::acp::supervisor::SpawnRequest {
            launch_admission: None,
            expected_lifecycle_generation: inst.lifecycle_generation,
            session_id: id.to_string(),
            agent: inst.tool.clone(),
            tool: inst.tool.clone(),
            // The canonical instance, so this is the workspace directory when the
            // attach converted the session, not the path it started from.
            cwd: PathBuf::from(&inst.project_path),
            config_path: inst.repo_config_path().to_path_buf(),
            additional_dirs: vec![],
            provider_env: vec![],
            provider: inst.agent_provider.clone(),
            model: inst.agent_model.clone(),
            effort: None,
            effort_explicit: false,
            model_config: inst.acp_model_config.clone(),
            // The whole point of taking the session down and bringing it back.
            stored_acp_session_id: inst.acp_session_id.clone(),
            // Threaded for the same continuity reason as the stored session id.
            fork_from: inst.fork_pending.clone(),
            fork_parent_session_id: inst.fork_parent_session_id.clone(),
            sandbox_continuation: crate::acp::supervisor::SandboxContinuation::Persisted,
            sandbox_info: inst.sandbox_info.clone(),
            workspace_info: inst.workspace_info.clone(),
            source_profile: Some(inst.source_profile.clone()),
            yolo_mode: inst.yolo_mode,
            acp_mode_id: inst.acp_mode_id.clone(),
            agent_command_override: crate::acp::supervisor::command_override_for_spawn(
                &inst.tool,
                &inst.command,
            ),
            // A pending fork or import clears an earlier attempt's partial log, as other launches do.
            seed_history_replay: inst.import_pending == Some(true),
            prior_conversation: false,
            claude_store_pin: inst.selected_claude_store_pin(),
            proxy: None,
            account: crate::server::acp_reconciler::launch_account(inst),
        };
        (request, inst.clone())
    };
    // The launch commits its fork markers through this store, which never rewrites
    // or quarantines an unreadable neighbouring row.
    match crate::server::session_store::NativeSessionStore::open_for_launch(
        state.clone(),
        &expected,
        (),
    )
    .await
    {
        Ok((store, ())) => {
            request.launch_admission = Some(crate::acp::supervisor::LaunchAdmission {
                store,
                generation: expected.lifecycle_generation,
                // The attach request already holds the profile namespace.
                namespace: None,
            })
        }
        Err(error) => {
            return WorkerOutcome::RestartFailed(format!("worker respawn failed: {error:#}"))
        }
    }

    match state
        .acp_supervisor
        .spawn(
            request,
            crate::process::worker_registry::ResumeAuthority::Explicit,
        )
        .await
    {
        Ok(()) => WorkerOutcome::Restarted,
        Err(e) => WorkerOutcome::RestartFailed(format!("worker respawn failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::test_support as support;

    #[tokio::test]
    #[serial_test::serial]
    async fn attachment_replan_keeps_the_branch_exists_refusal() -> anyhow::Result<()> {
        use crate::session::attach_project::{attach_planned, plan, AttachBranchExists};
        let _home = crate::session::test_support::isolate_app_dir();
        let (main, _) = crate::git::test_support::init_repo();
        let (added, repo) = crate::git::test_support::init_repo();
        let row = crate::session::Instance::new("Feature", main.path().to_str().unwrap());
        let id = row.id.clone();
        let planned = plan(&row, "default", added.path(), ExistingBranch::Refuse)?;
        repo.branch("feature", &repo.head()?.peel_to_commit()?, false)?;
        support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = support::build_test_app_state(vec![row.clone()]);
        support::refresh_canonical_metadata_for_test(&state).await;

        let error = run_blocking(&state, "default", &id, move |storage| {
            attach_planned(storage, &row.id, &row, planned, None)
        })
        .await
        .unwrap_err();
        assert!(
            error.is::<AttachReplanRefused>() && error.is::<AttachBranchExists>(),
            "{error:#}"
        );
        assert!(
            crate::session::Storage::open_unwatched("default")?.load()?[0]
                .workspace_info
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_required_refuses_an_attachment_that_restarts_a_host_session() {
        let _home = crate::session::test_support::isolate_app_dir();
        let (main, _) = crate::git::test_support::init_repo();
        let (added, _) = crate::git::test_support::init_repo();
        let mut row = crate::session::Instance::new("Host", main.path().to_str().unwrap());
        row.view = crate::session::View::Structured;
        support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = support::build_test_app_state(vec![row.clone()]);
        support::refresh_canonical_metadata_for_test(&state).await;
        state.acp_supervisor.test_insert_worker(&row.id).await;
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();

        let result =
            attach_project(&state, &row.id, added.path(), ExistingBranch::Refuse, false).await;
        let Err(AttachError::SandboxPolicy(error)) = result else {
            panic!("attachment was not refused");
        };
        assert!(error.is::<crate::session::config::SandboxRequired>());
        assert!(state.acp_supervisor.is_running(&row.id).await);
        let stored = crate::session::Storage::open_unwatched("default").unwrap();
        assert!(stored.load().unwrap()[0].workspace_info.is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_worktree_that_another_session_uses_stays_where_it_is() {
        use crate::session::{Instance, Storage, View, WorktreeInfo};
        let _home = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let (main, _) = crate::git::test_support::init_repo();
        let (added, _) = crate::git::test_support::init_repo();
        let shared = root.path().join("shared");
        crate::git::GitWorktree::new(main.path().into())
            .unwrap()
            .create_worktree("feature", &shared, true, None)
            .unwrap();
        let mut row = Instance::new("First", shared.to_str().unwrap());
        row.view = View::Structured;
        row.worktree_info = Some(WorktreeInfo {
            branch: "feature".into(),
            main_repo_path: main.path().to_str().unwrap().into(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        let rows = vec![
            row.clone(),
            Instance::new("Second", shared.to_str().unwrap()),
        ];
        support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = support::build_test_app_state(rows);
        support::refresh_canonical_metadata_for_test(&state).await;
        let worker = state.acp_supervisor.test_insert_worker(&row.id).await;

        let result =
            attach_project(&state, &row.id, added.path(), ExistingBranch::Refuse, false).await;
        let Err(AttachError::Rejected(error)) = result else {
            panic!("attachment was not refused");
        };
        assert!(error.to_string().contains("'Second'"), "{error:#}");
        assert!(
            state
                .acp_supervisor
                .is_current_worker_generation(&row.id, worker)
                .await
        );
        assert!(shared.join(".git").exists());
        let stored = Storage::open_unwatched("default").unwrap().load().unwrap();
        assert!(stored.iter().all(|row| row.workspace_info.is_none()));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn attachment_distinguishes_failure_before_and_after_store_replacement(
    ) -> anyhow::Result<()> {
        use crate::session::{Instance, Status, Storage, WorktreeInfo};
        for replaced in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let root = tempfile::tempdir()?;
            let (main, _) = crate::git::test_support::init_repo();
            let (added, _) = crate::git::test_support::init_repo();
            let old = root.path().join("checkout");
            crate::git::GitWorktree::new(main.path().into())?
                .create_worktree("feature", &old, true, None)?;
            std::fs::write(old.join("uncommitted"), "keep")?;
            let mut row = Instance::new("Attach write failure", old.to_str().unwrap());
            row.source_profile = "default".into();
            row.status = Status::Stopped;
            row.worktree_info = Some(WorktreeInfo {
                branch: "feature".into(),
                main_repo_path: main.path().to_str().unwrap().into(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            let id = row.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
            let state = support::build_test_app_state(vec![row.clone()]);
            support::refresh_canonical_metadata_for_test(&state).await;
            let source = added.path().to_path_buf();
            let error = run_blocking(&state, "default", &id, move |storage| {
                use crate::session::attach_project::{attach_planned, plan};
                let plan = plan(&row, "default", &source, ExistingBranch::Refuse)?;
                let disk = storage.storage();
                let _failure = (!replaced).then(|| disk.fail_writes_for_test());
                if replaced {
                    crate::session::anchored_fs::FAIL_SYNC_ONCE
                        .set(disk.sessions_path().parent().map(Path::to_path_buf));
                }
                attach_planned(storage, &row.id, &row, plan, None)
            })
            .await
            .unwrap_err();
            let durable = Storage::open_unwatched("default")?.load()?.remove(0);
            let branch_exists =
                crate::git::GitWorktree::new(added.path().into())?.branch_exists("feature")?;
            let healthy =
                *state.canonical_health.read().await == crate::daemon::RuntimeHealth::Healthy;
            assert!(branch_exists, "{error:#}");
            assert_eq!(healthy, !replaced, "{error:#}");
            if replaced {
                assert!(error.is::<AttachMetadataUnconfirmed>(), "{error:#}");
                assert!(format!("{error:#}").contains("injected anchored directory sync failure"));
                assert!(!old.exists());
                let repos = durable.all_repos();
                assert!(Path::new(&repos[1].worktree_path).join(".git").exists());
                assert_eq!(
                    std::fs::read_to_string(
                        Path::new(&repos[0].worktree_path).join("uncommitted")
                    )?,
                    "keep"
                );
            } else {
                assert!(
                    error.is::<crate::session::attach_project::AttachRolledBack>(),
                    "{error:#}"
                );
                assert!(format!("{error:#}").contains("published branch 'feature' was retained"));
                assert_eq!(durable.project_path, old.to_str().unwrap());
                assert!(durable.workspace_info.is_none());
                assert_eq!(std::fs::read_to_string(old.join("uncommitted"))?, "keep");
            }
        }
        Ok(())
    }

    /// #4116: an archive committed while the restarted worker's `before_session` hook runs
    /// refuses the respawn instead of launching the archived row.
    #[tokio::test]
    #[serial_test::serial]
    async fn worker_restart_refuses_a_row_archived_while_the_hook_runs() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let barrier = tempfile::tempdir().unwrap();
        let hook = support::install_blocking_before_session_hook(barrier.path(), "attach");
        let mut inst =
            crate::session::Instance::new("attach-4116", barrier.path().to_str().unwrap());
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.source_profile = "default".into();
        let id = inst.id.clone();
        let profile = inst.source_profile.clone();
        support::seed_instances_on_disk_for_test(&profile, vec![inst.clone()]);
        let (launcher, launches) = support::counting_failing_launcher();
        let state = support::build_test_app_state_with_launcher(vec![inst], launcher);

        let restart = tokio::spawn({
            let state = Arc::clone(&state);
            let id = id.clone();
            async move { spawn_worker(&state, &id, None).await }
        });
        let archived = support::archive_while_hook_waits(&hook, &profile, |row| row.id == id).await;
        let outcome = restart.await.unwrap();

        assert!(archived, "before_session hook did not run");
        match outcome {
            WorkerOutcome::RestartFailed(error) => {
                assert!(error.contains("archived"), "{error}")
            }
            _ => panic!("an archived row must not restart its worker"),
        }
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A fork's restart launches through the admitted store, so an unreadable neighbouring
    /// row is neither rewritten nor quarantined.
    #[tokio::test]
    #[serial_test::serial]
    async fn worker_restart_keeps_an_unreadable_neighbouring_row() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let mut inst = crate::session::Instance::new("attach-fork", dir.path().to_str().unwrap());
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.source_profile = "default".into();
        inst.fork_pending = Some("parent-conversation".into());
        inst.fork_parent_session_id = Some("parent-row".into());
        let id = inst.id.clone();
        support::seed_instances_on_disk_for_test(&inst.source_profile, vec![inst.clone()]);
        let storage = crate::session::Storage::open_unwatched(&inst.source_profile).unwrap();
        let (launcher, launches) = support::counting_failing_launcher();
        let state = support::build_test_app_state_with_launcher(vec![inst], launcher);
        let path = storage.sessions_path().to_path_buf();
        let mut data: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        data.push(serde_json::json!({"id": 5, "path": 5}));
        std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();

        let outcome = spawn_worker(&state, &id, None).await;

        assert!(matches!(outcome, WorkerOutcome::RestartFailed(_)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!path.with_file_name("sessions.corrupt.jsonl").exists());
        assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// The restarted worker re-resolves MCP servers from the converted workspace, so the
    /// respawn request must carry the mirrored `workspace_info`.
    #[tokio::test]
    #[serial_test::serial]
    async fn worker_restart_carries_the_converted_workspace() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let mut inst = support::workspace_instance("attach-ws", dir.path());
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.source_profile = "default".into();
        let id = inst.id.clone();
        support::seed_instances_on_disk_for_test(&inst.source_profile, vec![inst.clone()]);
        let (launcher, seen) = support::workspace_capturing_launcher();
        let state = support::build_test_app_state_with_launcher(vec![inst.clone()], launcher);

        spawn_worker(&state, &id, None).await;

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the worker was launched once");
        support::assert_carries_workspace(seen[0].as_ref(), &inst, "attach_project::spawn_worker");
    }

    /// A fork's worker restart drops the rows an earlier attempt stored, so the parent's
    /// snapshot replaces that roster whether it is empty or holds other children. A restart
    /// that cannot drop them does not launch.
    #[tokio::test]
    #[serial_test::serial]
    async fn worker_restart_replaces_an_earlier_fork_roster() {
        use crate::acp::state::Event;
        let child = |id: &str, parent: &str| Event::SubagentUpdated {
            subagent: serde_json::from_value(serde_json::json!({
                "session_id": id, "parent_session_id": parent, "state": "idle"
            }))
            .unwrap(),
            at: crate::time::Timestamp::now(),
        };
        for parent_children in [vec![], vec!["c-new"]] {
            let _app_dir = crate::session::test_support::isolate_app_dir();
            let dir = tempfile::tempdir().unwrap();
            let mut inst = crate::session::Instance::new("fork", dir.path().to_str().unwrap());
            inst.view = crate::session::View::Structured;
            inst.status = crate::session::Status::Idle;
            inst.source_profile = "default".into();
            inst.fork_pending = Some("parent-conversation".into());
            inst.fork_parent_session_id = Some("parent-row".into());
            inst.import_pending = Some(true);
            let id = inst.id.clone();
            support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
            let (launcher, seen) = support::capturing_launcher(|config| {
                let children = config.fork_children.iter().map(|c| c.session_id.clone());
                (
                    config.logged_subagents.clone(),
                    children.collect::<Vec<_>>(),
                )
            });
            let state = support::build_test_app_state_with_launcher(vec![inst], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            let store = &state.acp_event_store;
            store.record(&id, 1, &child("c-old", "old-fork")).unwrap();
            let assigned = Event::AcpSessionAssigned {
                acp_session_id: "parent-conversation".into(),
            };
            store.record("parent-row", 1, &assigned).unwrap();
            for (seq, c) in (2..).zip(&parent_children) {
                store.record("parent-row", seq, &child(c, "root")).unwrap();
            }

            store.test_set_deletes_failing(true);
            let refused = spawn_worker(&state, &id, None).await;
            assert!(
                matches!(&refused, WorkerOutcome::RestartFailed(m) if m.contains("clear")),
                "{refused:?}"
            );
            assert!(seen.lock().unwrap().is_empty(), "{parent_children:?}");
            store.test_set_deletes_failing(false);

            let outcome = spawn_worker(&state, &id, None).await;

            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "{parent_children:?}: {outcome:?}");
            assert!(seen[0].0.is_empty(), "{:?}", seen[0]);
            assert_eq!(seen[0].1, parent_children);
        }
    }

    /// An attachment refuses while a clear the store refused stays off disk, and lands it
    /// before anything else once the store recovers.
    #[tokio::test]
    #[serial_test::serial]
    async fn attach_lands_a_kept_clear_before_it_converts() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let (launcher, launched) =
            support::capturing_launcher(|config| config.stored_acp_session_id.clone());
        let (state, id, failing) = support::refused_clear_for_test(project.path(), launcher).await;
        let repo = project.path().join("missing-repo");
        let attach = || attach_project(&state, &id, &repo, ExistingBranch::Refuse, true);

        let refused = attach().await;
        assert!(
            matches!(
                refused,
                Err(AttachError::Refused(
                    crate::daemon::ApiErrorCode::SessionChangesUnsaved
                ))
            ),
            "{refused:?}"
        );

        drop(failing);
        support::accept_runtime_read_cache_for_test(&state).await;
        let passed = attach().await;
        assert!(
            !matches!(passed, Err(AttachError::Refused(_))),
            "{passed:?}"
        );
        let disk = support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id, None);
        assert!(launched.lock().unwrap().is_empty());
    }

    /// The worker restart after an attach refuses while a clear the store refused stays off
    /// disk, then lands it and starts fresh rather than resuming the id it dropped.
    #[tokio::test]
    #[serial_test::serial]
    async fn worker_restart_lands_a_kept_clear_before_it_launches() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let (launcher, launched) =
            support::capturing_launcher(|config| config.stored_acp_session_id.clone());
        let (state, id, failing) = support::refused_clear_for_test(project.path(), launcher).await;

        match spawn_worker(&state, &id, None).await {
            WorkerOutcome::RestartFailed(error) => assert!(error.contains("not saved"), "{error}"),
            outcome => panic!("a kept clear must refuse the restart: {outcome:?}"),
        }
        assert!(launched.lock().unwrap().is_empty());

        drop(failing);
        support::accept_runtime_read_cache_for_test(&state).await;
        spawn_worker(&state, &id, None).await;
        let launched = launched.lock().unwrap();
        assert!(
            !launched.is_empty() && launched.iter().all(Option::is_none),
            "{launched:?}"
        );
        let disk = support::load_instances_from_disk_for_test("default");
        assert_eq!(disk[0].acp_session_id, None);
    }
}
