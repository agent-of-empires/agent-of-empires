use super::*;
use crate::daemon::{
    ApiErrorCode, RestartAllBody, RestartAllOutcome, RestartAllTarget, RestartAllTargetOutcome,
    RestartOutcome, RestartSessionBody, RuntimeHealth, RUNTIME_EPOCH_HEADER,
};
use crate::server::api::api_error_with_code_header;
use crate::server::principal::Principal;
use futures_util::{stream, StreamExt};

const MAX_PARALLEL: usize = 16;

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("Session lifecycle is busy")]
pub(super) struct TargetBusy;

pub(super) fn eligible(row: &Instance) -> bool {
    !row.is_structured()
        && !matches!(row.status, Status::Creating | Status::Deleting)
        && row.ensure_startable().is_ok()
}

pub async fn restart_all_sessions(
    State(state): State<Arc<AppState>>,
    principal: Option<axum::Extension<Principal>>,
    headers: HeaderMap,
    body: Result<Json<RestartAllBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if !headers.contains_key(RUNTIME_EPOCH_HEADER) {
        return api_error_with_code_header(
            ApiErrorCode::RuntimeEpochMismatch,
            "An epoch is required for Terminal batch restart",
        );
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let Ok(_batch) = state.runtime.restart_batch.try_lock() else {
        return api_error_with_code_header(
            ApiErrorCode::LifecycleLocked,
            "Another Terminal restart batch is active",
        );
    };
    let invalid_caller = || {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_restart_caller",
            "Could not determine the current tmux session on the Daemon's tmux server",
        )
    };
    let caller = if let Some(caller) = body.caller {
        if !principal.is_some_and(|axum::Extension(principal)| principal.is_local_peer()) {
            return api_error_with_code_header(
                ApiErrorCode::AccessPolicyDenied,
                "Terminal batch restart from tmux requires the local Daemon",
            );
        }
        let Some(socket) = state.runtime.tmux_socket().map(str::to_owned) else {
            return invalid_caller();
        };
        let valid_pane = caller
            .pane
            .strip_prefix('%')
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()));
        if !valid_pane {
            return invalid_caller();
        }
        match tokio::task::spawn_blocking(move || {
            crate::tmux::session_for_pane_context(&caller.context, &caller.pane, Some(&socket))
        })
        .await
        {
            Ok(Ok(Some(caller))) => Some(caller),
            _ => return invalid_caller(),
        }
    } else {
        None
    };

    let (profile, skipped_caller, targets) = {
        let _namespace = state.profile_namespace.read().await;
        let _publication = state.publication.read().await;
        if *state.canonical_health.read().await != RuntimeHealth::Healthy {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let metadata = state.canonical_metadata.read().await;
        let profile = body
            .profile
            .unwrap_or_else(|| metadata.default_profile.clone());
        if !metadata.profiles.iter().any(|entry| entry.name == profile) {
            return api_error_with_code_header(ApiErrorCode::ProfileNotFound, "Profile not found");
        }
        let rows = state.instances.read().await;
        let mut caller_ids = rows.iter().filter(|row| {
            caller.as_ref().is_some_and(|caller| {
                crate::tmux::agent_session_belongs_to_marked(&caller.name, caller.kind, &row.id)
            })
        });
        let caller_row = caller_ids.next();
        if caller_ids.next().is_some() {
            return invalid_caller();
        }
        let skipped = caller_row.filter(|row| row.source_profile == profile && eligible(row));
        let targets = rows
            .iter()
            .filter(|row| {
                row.source_profile == profile
                    && eligible(row)
                    && caller_row.is_none_or(|caller| caller.id != row.id)
            })
            .map(|row| (row.id.clone(), row.title.clone(), row.lifecycle_generation))
            .collect::<Vec<_>>();
        (profile, skipped.map(|row| row.title.clone()), targets)
    };

    // mutation_scope owns the batch even if the Client stops waiting for its receipt.
    let size = body.size;
    let targets = stream::iter(targets)
        .map(|(id, title, generation)| {
            let (state, profile) = (&state, &profile);
            async move {
                let outcome = if state.runtime.work.shutdown.is_cancelled() {
                    RestartAllTargetOutcome::NotAttempted
                } else {
                    let response = super::lifecycle::explicit_restart(
                        state.clone(),
                        id.clone(),
                        RestartSessionBody {
                            size,
                            expected_terminal_profile: Some(profile.clone()),
                            bound_hooks: true,
                            ..Default::default()
                        },
                        Some(generation),
                    )
                    .await;
                    target_outcome(response).await
                };
                RestartAllTarget { id, title, outcome }
            }
        })
        .buffer_unordered(body.parallel.clamp(1, MAX_PARALLEL))
        .collect()
        .await;
    match state.runtime.publish(&state).await {
        Ok(snapshot) => crate::server::runtime::mutation_response(
            &snapshot.value.cursor,
            Json(RestartAllOutcome {
                profile,
                skipped_caller,
                targets,
            }),
        ),
        Err(_) => api_error_with_code_header(
            ApiErrorCode::OutcomeUnconfirmed,
            "The batch may have taken effect, but no receipt could be published",
        ),
    }
}

async fn target_outcome(response: axum::response::Response) -> RestartAllTargetOutcome {
    use RestartAllTargetOutcome::*;
    let status = response.status();
    let code = ApiErrorCode::from_headers(status, response.headers(), false);
    if response.extensions().get::<TargetBusy>().is_some() {
        return Failed {
            code: ApiErrorCode::LifecycleLocked.as_str().into(),
            resume_session_id: None,
        };
    }
    if matches!(
        code,
        Some(
            ApiErrorCode::StaleTarget
                | ApiErrorCode::SessionArchived
                | ApiErrorCode::SessionTrashed
                | ApiErrorCode::SurfaceUnavailable
        )
    ) || status == StatusCode::NOT_FOUND
    {
        return Skipped;
    }
    if status.is_success() || code == Some(ApiErrorCode::ResumeFailed) {
        #[derive(Deserialize)]
        struct Body {
            outcome: Option<RestartOutcome>,
            resume_session_id: Option<String>,
        }
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Body>(&bytes).ok());
        if code == Some(ApiErrorCode::ResumeFailed) {
            return Failed {
                code: ApiErrorCode::ResumeFailed.as_str().into(),
                resume_session_id: body.and_then(|body| body.resume_session_id),
            };
        }
        if let Some(outcome) = body
            .and_then(|body| body.outcome)
            .filter(|outcome| outcome.target.is_some())
        {
            return Restarted {
                generation: outcome.lifecycle_generation,
            };
        }
    } else if let Some(
        code @ (ApiErrorCode::StartFailed
        | ApiErrorCode::BeforeStartHookFailed
        | ApiErrorCode::SandboxLoginRequired
        | ApiErrorCode::SandboxLoginUnsupported
        | ApiErrorCode::SandboxRefused
        | ApiErrorCode::AgentHooksNotApproved
        | ApiErrorCode::HostOnlyAgentInSandbox
        | ApiErrorCode::ManagedResumeRefused(_)),
    ) = code
    {
        return Failed {
            code: match code {
                ApiErrorCode::ManagedResumeRefused(
                    cause @ (crate::daemon::ManagedResumeCause::PreviousProbeFailed
                    | crate::daemon::ManagedResumeCause::PreviousProbeFailedInSandboxTranscript
                    | crate::daemon::ManagedResumeCause::AutomaticResumeDisabled),
                ) => cause.as_str(),
                _ => code.as_str(),
            }
            .into(),
            resume_session_id: None,
        };
    }
    Unconfirmed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::api::sessions::lifecycle::launch_hook_gate::{arm, Stage};

    #[tokio::test]
    async fn restart_all_reports_an_ambiguous_probe_as_a_refusal() {
        let cause = crate::daemon::ManagedResumeCause::PreviousProbeFailed;
        let mut response =
            api_error_with_code_header(ApiErrorCode::ManagedResumeRefused(cause), cause.message());
        response.headers_mut().insert(
            crate::daemon::MANAGED_RESUME_CAUSE_HEADER,
            axum::http::HeaderValue::from_static(cause.as_str()),
        );

        assert!(matches!(
            target_outcome(response).await,
            RestartAllTargetOutcome::Failed { code, resume_session_id: None }
                if code == "previous_probe_failed"
        ));
    }

    #[test]
    fn restart_all_selects_only_eligible_terminal_sessions() {
        let mut row = Instance::new("target", "/tmp");
        for (status, expected) in [
            (Status::Running, true),
            (Status::Stopped, true),
            (Status::Error, true),
            (Status::Creating, false),
            (Status::Deleting, false),
        ] {
            row.status = status;
            assert_eq!(eligible(&row), expected, "{status:?}");
        }
        row.status = Status::Stopped;
        let mut archived = row.clone();
        archived.archive();
        let mut trashed = row.clone();
        trashed.trash();
        row.runtime = crate::daemon::View::Structured;
        assert!(!eligible(&archived));
        assert!(!eligible(&trashed));
        assert!(!eligible(&row));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn restart_all_distinguishes_changed_and_busy_targets() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir()?;
        let mut row = Instance::new("batch target", project.path().to_str().unwrap());
        row.source_profile = "batch".into();
        let (id, generation) = (row.id.clone(), row.lifecycle_generation);
        let mut busy = Instance::new("busy target", project.path().to_str().unwrap());
        busy.source_profile.clone_from(&row.source_profile);
        let busy_generation = busy.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )?;
        let busy_id = busy.id.clone();
        let state =
            crate::server::test_support::build_test_app_state(vec![row.clone(), busy.clone()]);
        let storage = Storage::new("batch", state.file_watch.clone())?;
        storage.update(|rows, _| {
            rows.extend([row, busy]);
            Ok(())
        })?;
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;

        let (entered, release) = arm(&id, Stage::BeforeLocks);
        let mut headers = HeaderMap::new();
        headers.insert(RUNTIME_EPOCH_HEADER, "fixture".parse()?);
        let task = tokio::spawn(restart_all_sessions(
            State(state),
            None,
            headers,
            Ok(Json(RestartAllBody {
                profile: Some("batch".into()),
                parallel: 1,
                size: None,
                caller: None,
            })),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), entered).await??;
        storage.update(|rows, _| {
            rows[0].lifecycle_generation = generation + 1;
            Ok(())
        })?;
        release.send(()).expect("restart is waiting for its locks");

        let response = task.await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let receipt: RestartAllOutcome = serde_json::from_slice(&bytes)?;
        assert_eq!(receipt.targets[0].id, id);
        assert!(matches!(
            receipt.targets[0].outcome,
            RestartAllTargetOutcome::Skipped
        ));
        assert_eq!(receipt.targets[1].id, busy_id);
        assert!(matches!(
            &receipt.targets[1].outcome,
            RestartAllTargetOutcome::Failed { code, .. } if code == "lifecycle_locked"
        ));
        let saved = storage.load()?;
        assert_eq!(saved[0].lifecycle_generation, generation + 1);
        assert_eq!(saved[1].lifecycle_generation, busy_generation);
        Ok(())
    }

    /// A sandbox AoE keeps for its only copy is a definite refusal, not an unknown outcome.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn restart_all_names_a_sandbox_refusal() -> anyhow::Result<()> {
        use crate::session::test_support;
        let home = test_support::isolate_app_dir();
        let runtime = test_support::FakeAppleContainer::new(home.path());
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        let mut row = Instance::new("kept", &test_support::project_dir(home.path()));
        row.source_profile = "default".into();
        row.status = Status::Stopped;
        row.sandbox_store_generation = 2;
        row.sandbox_info = Some(test_support::sandbox_fixture());
        let old = [("com.agent-of-empires.sandbox-store-generation", "1")];
        runtime.create_old(&row.id, false, false, &old);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut headers = HeaderMap::new();
        headers.insert(RUNTIME_EPOCH_HEADER, "fixture".parse()?);

        let body = RestartAllBody {
            profile: Some("default".into()),
            parallel: 1,
            size: None,
            caller: None,
        };
        let response = restart_all_sessions(State(state), None, headers, Ok(Json(body))).await;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let receipt: RestartAllOutcome = serde_json::from_slice(&bytes)?;
        assert!(runtime.calls("delete").is_empty());
        let outcome = &receipt.targets[0].outcome;
        assert!(
            matches!(outcome, RestartAllTargetOutcome::Failed { code, .. } if code == "sandbox_refused"),
            "{outcome:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn surface_refusal_is_skipped_in_batch_outcome() {
        let response = api_error_with_code_header(ApiErrorCode::SurfaceUnavailable, "no terminal");
        assert!(matches!(
            target_outcome(response).await,
            RestartAllTargetOutcome::Skipped
        ));
    }
}
