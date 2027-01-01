use std::sync::Arc;

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Extension, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};

use crate::{
    daemon::{ApiErrorCode, SetSessionIdBody},
    server::{
        api::{api_error_with_code_header, cityhall_block, read_only_block, session_not_found},
        auth::{AuthenticatedBrowserSession, AuthenticatedTokenHash},
        orphan_session_cleanup::{caller, denied},
        principal::Principal,
        session_store::NativeSessionStore,
        AppState,
    },
    session::{Instance, SessionStore, Storage},
};

use super::{lifecycle::lifecycle_rejection, maintenance, restart_all::TargetBusy};

pub async fn set_resume_target(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    login: Option<Extension<AuthenticatedBrowserSession>>,
    token: Option<Extension<AuthenticatedTokenHash>>,
    Json(body): Json<SetSessionIdBody>,
) -> Response {
    if let Some(response) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return response;
    }
    let Some((principal, _, _)) = caller(&headers, principal, login, token) else {
        return denied(&headers);
    };
    let local_peer = principal.is_local_peer();
    if body.store.is_some() && !local_peer {
        return api_error_with_code_header(
            ApiErrorCode::LocalOwnerRequired,
            "An explicit --store requires the Daemon's local Unix socket",
        );
    }
    let intent = match parse_intent(&body.session_id) {
        Ok(intent) => intent,
        Err(error) => {
            return api_error_with_code_header(ApiErrorCode::ResumeTargetRefused, error.to_string())
        }
    };
    if !state.instances.read().await.iter().any(|row| row.id == id) {
        return session_not_found();
    }
    let driver = match crate::session::try_acquire_terminal_handoff_driver(&id) {
        Ok(Some(driver)) => driver,
        Ok(None) => return busy(),
        Err(error) => return maintenance::apply_failed(error),
    };
    let namespace = state.profile_namespace.clone().read_owned().await;
    let Some(submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return session_not_found();
    };
    let Ok(guard) = state.instance_lock(&id).await.try_lock_owned() else {
        return busy();
    };
    let identity = {
        let _publication = state.publication.read().await;
        let rows = state.instances.read().await;
        let Some(row) = rows.iter().find(|row| row.id == id) else {
            return session_not_found();
        };
        if row.source_profile != body.expected_profile || check_selection(row, &body).is_err() {
            return stale_selection();
        }
        let cache = state
            .runtime_read_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(profile) = cache
            .inventory
            .iter()
            .find(|profile| profile.name == row.source_profile)
        else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        profile.identity
    };
    let worker = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guards = (namespace, submission, guard, driver);
        let store =
            NativeSessionStore::open_for_resume_target(worker, &body.expected_profile, local_peer)
                .context(maintenance::ProfileReadFailed)?;
        identity
            .verify_storage(store.storage())
            .context(maintenance::StalePlan)?;
        set_resume_target_in(&store, &id, body, intent)
    })
    .await;
    match result {
        Ok(Ok(())) => maintenance::receipt(&state, ()).await,
        Ok(Err(error)) if error.is::<TargetBusy>() => busy(),
        Ok(Err(error))
            if error.is::<maintenance::StalePlan>()
                || matches!(
                    error.downcast_ref::<crate::session::LifecycleReservationError>(),
                    Some(crate::session::LifecycleReservationError::Superseded)
                ) =>
        {
            stale_selection()
        }
        Ok(Err(error)) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::session::NativeStoreUnavailable>()
                && !error.is::<crate::session::SessionCommitApplied>()
            {
                return api_error_with_code_header(
                    ApiErrorCode::ResumeTargetRefused,
                    "No resume target was written. Restore the Daemon's profile data and retry.",
                );
            }
            if error.is::<ResumeRefused>() {
                return api_error_with_code_header(
                    ApiErrorCode::ResumeTargetRefused,
                    format!("{error:#}"),
                );
            }
            maintenance::apply_failed(error)
        }
        Err(error) => maintenance::apply_failed(error.into()),
    }
}

fn busy() -> Response {
    api_error_with_code_header(
        ApiErrorCode::LifecycleLocked,
        "Session lifecycle or terminal handoff is busy; retry when it finishes",
    )
}

fn stale_selection() -> Response {
    api_error_with_code_header(
        ApiErrorCode::StaleTarget,
        "The selected session changed; no resume target was written",
    )
}

#[derive(Debug, thiserror::Error)]
#[error("Resume target refused")]
struct ResumeRefused;

fn check_selection(row: &Instance, body: &SetSessionIdBody) -> Result<()> {
    anyhow::ensure!(
        row.title == body.expected_title
            && row.created_at.to_rfc3339() == body.expected_created_at
            && row.lifecycle_generation == body.expected_generation
            && row.runtime == body.expected_view,
        crate::session::LifecycleReservationError::Superseded
    );
    Ok(())
}

#[cfg(test)]
pub(crate) async fn set_session_id_for_test(
    profile: &str,
    id: &str,
    session_id: &str,
    store: Option<std::path::PathBuf>,
) -> Result<()> {
    let (profile, id, session_id) = (profile.to_owned(), id.to_owned(), session_id.to_owned());
    tokio::task::spawn_blocking(move || {
        let _driver =
            crate::session::try_acquire_terminal_handoff_driver(&id)?.ok_or(TargetBusy)?;
        let storage = Storage::open_unwatched(&profile)?;
        let row = SessionStore::load(&storage)?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or(crate::session::SessionGone)?;
        let intent = parse_intent(&session_id)?;
        set_resume_target_in(
            &storage,
            &id,
            SetSessionIdBody {
                expected_profile: profile,
                expected_title: row.title,
                expected_created_at: row.created_at.to_rfc3339(),
                expected_generation: row.lifecycle_generation,
                expected_view: row.runtime,
                session_id,
                store,
            },
            intent,
        )
    })
    .await?
}

fn parse_intent(session_id: &str) -> Result<crate::session::ResumeIntent> {
    let new_intent = if session_id.trim().is_empty() {
        crate::session::ResumeIntent::Cleared
    } else {
        let trimmed = session_id.trim().to_string();
        if !crate::session::is_valid_session_id(&trimmed) {
            bail!(
                "Invalid session ID {:?}: must be 1-256 ASCII alphanumeric, dash, underscore, or dot characters",
                trimmed
            );
        }
        crate::session::ResumeIntent::Use(trimmed)
    };

    Ok(new_intent)
}

fn verify_pending(
    inst: &Instance,
    storage: &Storage,
) -> Result<Option<(uuid::Uuid, crate::session::TerminalHandoffStage)>> {
    let pending_recovery = inst
        .terminal_handoff
        .as_ref()
        .map(|intent| (intent.id, intent.stage));
    if let Some((_, stage)) = pending_recovery {
        anyhow::ensure!(
            matches!(
                stage,
                crate::session::TerminalHandoffStage::TerminalCommitOwed
                    | crate::session::TerminalHandoffStage::TerminalLaunchOwed
                    | crate::session::TerminalHandoffStage::ProjectionCleanupOwed
            ),
            "terminal handoff must finish original retirement before its native target can change"
        );
        let pending = inst.terminal_handoff.as_ref().expect("pending recovery");
        anyhow::ensure!(
            pending.final_event_seq.is_some(),
            "original retirement completion has not been durably captured"
        );
        anyhow::ensure!(
            pending.profile == storage.profile()
                && pending.profile_identity == storage.bound_profile_identity()?
                && pending.generation == inst.lifecycle_generation,
            crate::session::LifecycleReservationError::Superseded
        );
        pending.ensure_original_stopped(&inst.id)?;
        // The target launch may own newer units than the retired Native Original.
        // Observe those exact obligations without stopping or adopting a new peer.
        let target_scopes = crate::process::systemd::resolve_unknown_scopes(
            &inst.id,
            inst.terminal_scopes.as_deref(),
        )
        .context("terminal target scope ownership remains unresolved")?;
        for scope in &target_scopes {
            anyhow::ensure!(crate::process::systemd::scope_stopped(&inst.id, scope)?,
                        "terminal target scope remains live; complete its explicit shutdown before selecting a target");
        }
        if let Some(launch) = pending.launch.as_ref() {
            let socket = launch.receipt.as_ref().map(|receipt| receipt.server.socket.as_str())
                    .or_else(|| launch.birth_inventory.as_ref().map(|inventory| inventory.socket()))
                    .context("terminal handoff has neither a pane receipt nor a pre-launch inventory; no target was changed. Verify the original execution independently and recover the conversation in a separate session")?;
            let complete = crate::tmux::utils::capture_pane_birth_inventory(
                Some(socket),
                &crate::tmux::TmuxCommandDeadline::new(),
            )
            .context("cannot prove terminal pane absence from its complete physical inventory")?;
            if let Some(receipt) = launch.receipt.as_deref() {
                if complete.receipt_present(receipt)? {
                    let actual = inst.tmux_session()?;
                    let probe = crate::session::Instance::ensure_terminal_handoff_pane_matches(
                        actual.name(),
                        crate::session::TerminalHandoffKey {
                            id: pending.id,
                            generation: pending.generation,
                        },
                        launch,
                    )?;
                    anyhow::ensure!(probe == crate::tmux::utils::PaneProbe::Dead,
                            "terminal handoff pane is live; close it explicitly in tmux before selecting a target");
                }
            } else {
                complete.ensure_only_preexisting_panes(
                    launch
                        .birth_inventory
                        .as_ref()
                        .context("missing pre-birth physical inventory")?,
                )?;
            }
        } else {
            anyhow::ensure!(
                        stage == crate::session::TerminalHandoffStage::TerminalCommitOwed
                            && !pending.launch_started,
                        "terminal handoff has no pre-birth checkpoint; cannot prove an unknown birth absent"
                    );
        }
    }
    Ok(pending_recovery)
}

fn set_resume_target_in(
    store: &dyn SessionStore,
    id: &str,
    body: SetSessionIdBody,
    new_intent: crate::session::ResumeIntent,
) -> Result<()> {
    let storage = store.storage();
    let _lifecycle = storage
        .try_acquire_instance_lifecycle_lock(id)?
        .ok_or(super::restart_all::TargetBusy)?;
    let mut inst = store
        .load()?
        .into_iter()
        .find(|row| row.id == id)
        .ok_or(crate::session::SessionGone)?;
    check_selection(&inst, &body)?;
    let pending_recovery =
        verify_pending(&inst, storage).map_err(|error| error.context(ResumeRefused))?;
    let expected_handoff = serde_json::to_value(&inst.terminal_handoff)?;
    if inst.is_structured()
        && pending_recovery.is_none()
        && !(body.store.is_some()
            && matches!((&new_intent, inst.acp_session_id.as_deref()), (crate::session::ResumeIntent::Use(sid), Some(acp_sid)) if sid == acp_sid))
    {
        return Err(anyhow::anyhow!(
            "ACP manages its own conversation; a native handoff assertion requires its current ID and an explicit --store"
        ).context(ResumeRefused));
    }
    inst.source_profile = storage.profile().to_owned();
    let (binding_snapshot, binding) = match &new_intent {
        crate::session::ResumeIntent::Use(sid) => {
            let inputs = serde_json::to_value(&inst)?;
            let binding = inst
                .asserted_resume_binding(sid, body.store.as_deref())
                .map_err(|error| error.context(ResumeRefused))?;
            (Some(inputs), Some(binding))
        }
        _ => (None, None),
    };
    if pending_recovery.is_none()
        && inst.is_structured()
        && !binding
            .as_ref()
            .and_then(|binding| binding.execution.as_ref())
            .is_some_and(|execution| {
                crate::session::capture::store::transcript_layout(&execution.agent).is_some()
            })
    {
        return Err(anyhow::anyhow!(
            "This agent's conversation can't continue in Terminal view, so nothing was linked. The conversation stays in Structured view."
        )
        .context(ResumeRefused));
    }
    let snapshot = inst;
    let carry_approval = if pending_recovery.is_some() {
        match crate::session::initial_launch::check(id, snapshot.lifecycle_generation, None) {
            Ok(()) => true,
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::session::initial_launch::Refused>(),
                    Some(crate::session::initial_launch::Refused::ChangedSetup)
                ) =>
            {
                false
            }
            Err(error) => return Err(error.context(ResumeRefused)),
        }
    } else {
        false
    };
    let mut carried_generation = None;
    store.commit_metadata(&mut |instances, _groups| {
        let result = (|| {
            let inst = instances
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            check_selection(inst, &body)?;
            anyhow::ensure!(
                inst.created_at == snapshot.created_at
                    && inst.lifecycle_generation == snapshot.lifecycle_generation
                    && inst.title == snapshot.title
                    && inst.terminal_scopes == snapshot.terminal_scopes
                    && serde_json::to_value(&inst.terminal_handoff)? == expected_handoff,
                crate::session::LifecycleReservationError::Superseded
            );
            inst.source_profile = storage.profile().to_string();
            if let Some(inputs) = &binding_snapshot {
                anyhow::ensure!(
                    serde_json::to_value(&*inst)? == *inputs,
                    crate::session::LifecycleReservationError::Superseded
                );
            }
            inst.resume_binding = binding.clone();
            inst.resume_intent = new_intent.clone();
            inst.resume_probe_failed_sid = None;
            if let Some((intent_id, stage)) = pending_recovery {
                let context = match &new_intent {
                    crate::session::ResumeIntent::Use(_) => {
                        let native_store = inst
                            .resume_binding
                            .as_ref()
                            .and_then(|binding| binding.execution.clone())
                            .context("pending handoff recovery requires a proven native store")?;
                        crate::session::TerminalHandoffContext::Keep { native_store }
                    }
                    crate::session::ResumeIntent::Cleared => {
                        crate::session::TerminalHandoffContext::Discard
                    }
                    _ => unreachable!(),
                };
                let generation = inst
                    .lifecycle_generation
                    .checked_add(1)
                    .ok_or(crate::session::LifecycleReservationError::GenerationOverflow)?;
                let target = inst.conversation_state();
                let source_acp_session_id = inst.acp_session_id.clone();
                inst.lifecycle_generation = generation;
                inst.lifecycle_reservation = None;
                let pending = inst.terminal_handoff.as_mut().expect("validated handoff");
                anyhow::ensure!(
                    pending.id == intent_id,
                    crate::session::LifecycleReservationError::Superseded
                );
                pending.generation = generation;
                pending.target_generation = generation;
                pending.context = context;
                pending.source_conversation = target.clone();
                pending.source_acp_session_id = source_acp_session_id;
                pending.set_terminal(Some(target));
                pending.launch_started = false;
                if stage == crate::session::TerminalHandoffStage::ProjectionCleanupOwed {
                    pending.stage = crate::session::TerminalHandoffStage::TerminalLaunchOwed;
                }
                // Keep pending.launch as prior-attempt evidence, not proof of an unrecorded birth.
                // Selecting a target is not new consent. Carry matching approval and leave
                // stale approval untouched, so it cannot authorize the next launch.
                carried_generation = Some(generation);
            }
            Ok(())
        })();
        result.map_err(|error: anyhow::Error| error.context(ResumeRefused))
    })?;
    if let Some(generation) = carried_generation.filter(|_| carry_approval) {
        match crate::session::initial_launch::with_resume(id, snapshot.lifecycle_generation, || {
            Ok(((), generation))
        }) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::session::initial_launch::Refused>(),
                    Some(crate::session::initial_launch::Refused::ChangedSetup)
                ) => {}
            Err(error) => {
                return Err(error
                    .context(crate::session::SessionCommitApplied)
                    .context(ResumeRefused));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod session_mutation_tests {
    use super::set_session_id_for_test;

    struct SetSessionIdArgs {
        identifier: String,
        session_id: String,
        store: Option<std::path::PathBuf>,
    }

    async fn set_session_id(profile: &str, args: SetSessionIdArgs) -> anyhow::Result<()> {
        set_session_id_for_test(profile, &args.identifier, &args.session_id, args.store).await
    }
    use crate::session::{Instance, ResumeIntent, Storage};
    use serial_test::serial;
    use tempfile::tempdir;

    const SID_A: &str = "11111111-1111-1111-1111-111111111111";
    const SID_B: &str = "22222222-2222-2222-2222-222222222222";

    fn seed(profile: &str, inst: Instance) -> (Storage, String) {
        let storage = Storage::new_unwatched(profile).unwrap();
        let id = inst.id.clone();
        storage
            .update(|rows, groups| {
                *rows = vec![inst.clone()];
                *groups =
                    crate::session::GroupTree::new_with_groups(std::slice::from_ref(&inst), &[])
                        .get_all_groups();
                Ok(())
            })
            .unwrap();
        (storage, id)
    }

    #[tokio::test]
    #[serial]
    async fn remote_resume_target_can_clear_but_cannot_select_a_host_store() {
        use super::*;

        let home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("remote target", home.path().to_str().unwrap());
        row.resume_intent = ResumeIntent::Use(SID_A.into());
        let id = row.id.clone();
        let state =
            crate::server::test_support::build_native_test_app_state(vec![row.clone()]).await;
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
        let storage = Storage::open_unwatched("default").unwrap();
        let before = std::fs::read(storage.sessions_path()).unwrap();
        let request = |store: Option<std::path::PathBuf>| {
            let mut headers = HeaderMap::new();
            headers.insert(
                crate::daemon::RUNTIME_EPOCH_HEADER,
                axum::http::HeaderValue::from_static("test"),
            );
            set_resume_target(
                State(state.clone()),
                Path(id.clone()),
                headers,
                Some(Extension(Principal::TokenHolder)),
                None,
                Some(Extension(AuthenticatedTokenHash([1; 32]))),
                Json(SetSessionIdBody {
                    expected_profile: "default".into(),
                    expected_title: row.title.clone(),
                    expected_created_at: row.created_at.to_rfc3339(),
                    expected_generation: row.lifecycle_generation,
                    expected_view: row.runtime,
                    session_id: if store.is_some() {
                        SID_B.into()
                    } else {
                        String::new()
                    },
                    store,
                }),
            )
        };
        let denied = request(Some(home.path().join("another-claude-store"))).await;
        assert_eq!(
            ApiErrorCode::from_headers(denied.status(), denied.headers(), false),
            Some(ApiErrorCode::LocalOwnerRequired)
        );
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
        let cleared = request(None).await;
        assert!(cleared.status().is_success(), "{cleared:?}");
        assert_eq!(stored(&storage, &id).resume_intent, ResumeIntent::Cleared);
    }

    #[tokio::test]
    #[serial]
    async fn local_resume_repair_survives_an_unreadable_other_profile() {
        use super::*;
        use crate::server::test_support::{
            accept_runtime_read_cache_for_test, build_native_test_app_state,
        };

        let home = crate::session::test_support::isolate_app_dir();
        let other = Storage::new_unwatched("unreadable").unwrap();
        let mut row = Instance::new("repair target", home.path().to_str().unwrap());
        row.resume_intent = ResumeIntent::Use(SID_A.into());
        let state = build_native_test_app_state(vec![row.clone()]).await;
        std::fs::write(other.sessions_path(), b"broken json").unwrap();
        accept_runtime_read_cache_for_test(&state).await;
        let degradation = state.canonical_health.read().await.clone();
        assert!(matches!(
            degradation,
            crate::daemon::RuntimeHealth::Degraded { .. }
        ));

        let mut headers = HeaderMap::new();
        headers.insert(crate::daemon::RUNTIME_EPOCH_HEADER, "test".parse().unwrap());
        let request = || {
            set_resume_target(
                State(state.clone()),
                Path(row.id.clone()),
                headers.clone(),
                Some(Extension(Principal::LocalPeer { uid: 1000 })),
                None,
                None,
                Json(SetSessionIdBody {
                    expected_profile: "default".into(),
                    expected_title: row.title.clone(),
                    expected_created_at: row.created_at.to_rfc3339(),
                    expected_generation: row.lifecycle_generation,
                    expected_view: row.runtime,
                    session_id: String::new(),
                    store: None,
                }),
            )
        };
        let storage = Storage::open_unwatched("default").unwrap();
        std::fs::remove_file(other.sessions_path()).unwrap();
        std::os::unix::fs::symlink(storage.sessions_path(), other.sessions_path()).unwrap();
        let response = request().await;
        assert_eq!(
            ApiErrorCode::from_headers(response.status(), response.headers(), false),
            Some(ApiErrorCode::ResumeTargetRefused)
        );
        assert_eq!(stored(&storage, &row.id).resume_intent, row.resume_intent);
        std::fs::remove_file(other.sessions_path()).unwrap();
        std::fs::write(other.sessions_path(), b"broken json").unwrap();

        let response = request().await;
        assert!(response.status().is_success(), "{response:?}");
        assert_eq!(
            stored(&storage, &row.id).resume_intent,
            crate::session::ResumeIntent::Cleared
        );
        assert_eq!(*state.canonical_health.read().await, degradation);
        assert_eq!(
            std::fs::read(other.sessions_path()).unwrap(),
            b"broken json"
        );
    }

    fn stored(storage: &Storage, id: &str) -> Instance {
        storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap()
    }

    #[test]
    #[serial]
    fn set_session_id_refuses_a_selected_generation_that_changed() {
        use super::{set_resume_target_in, SetSessionIdBody};
        let home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("selected", home.path().to_str().unwrap());
        row.lifecycle_generation = 2;
        let body = SetSessionIdBody {
            expected_profile: "default".into(),
            expected_title: row.title.clone(),
            expected_created_at: row.created_at.to_rfc3339(),
            expected_generation: 1,
            expected_view: row.runtime,
            session_id: String::new(),
            store: None,
        };
        let (store, id) = seed("default", row);
        let before = std::fs::read(store.sessions_path()).unwrap();
        let error = set_resume_target_in(&store, &id, body, ResumeIntent::Cleared).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(crate::session::LifecycleReservationError::Superseded)
        ));
        assert_eq!(std::fs::read(store.sessions_path()).unwrap(), before);
    }

    #[tokio::test]
    #[serial]
    async fn set_session_id_replaces_intent_and_clears_the_resume_probe_marker() {
        let temp = tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _claude = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "claude",
            "#!/bin/sh\nexit 0\n",
        );

        let mut inst = Instance::new(
            "marked_session",
            &crate::session::test_support::project_dir(temp.path()),
        );
        inst.agent_session_id = Some(SID_A.to_string());
        inst.resume_probe_failed_sid = Some(SID_A.to_string());
        let (storage, id) = seed("set-sid-clear-marker", inst);

        set_session_id(
            "set-sid-clear-marker",
            SetSessionIdArgs {
                identifier: id.clone(),
                session_id: SID_B.to_string(),
                store: None,
            },
        )
        .await
        .unwrap();

        let row = stored(&storage, &id);
        assert_eq!(row.resume_intent, ResumeIntent::Use(SID_B.to_string()));
        assert_eq!(row.resume_probe_failed_sid, None);
    }

    #[tokio::test]
    #[serial]
    async fn set_session_id_repairs_a_retired_handoff_before_birth() {
        use crate::session::{
            TerminalHandoffContext, TerminalHandoffIntent, TerminalHandoffOutcome,
            TerminalHandoffStage,
        };

        let temp = tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "repair-unborn-handoff";
        let mut row = Instance::new("handoff", temp.path().to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.source_profile = profile.into();
        row.lifecycle_generation = 1;
        row.terminal_scopes = Some(Vec::new());
        let (_, id) = seed(profile, row.clone());
        let storage = Storage::open_unwatched(profile).unwrap();
        let intent_id = uuid::Uuid::new_v4();
        row.terminal_handoff = Some(Box::new(TerminalHandoffIntent {
            id: intent_id,
            profile: profile.into(),
            profile_identity: storage.bound_profile_identity().unwrap(),
            generation: 1,
            target_generation: 1,
            stage: TerminalHandoffStage::TerminalCommitOwed,
            context: TerminalHandoffContext::Discard,
            source_acp_session_id: None,
            source_event_seq: 0,
            final_event_seq: Some(0),
            source_conversation: row.conversation_state(),
            runner: crate::session::purge_owners::RunnerCapture::Uncaptured {
                scopes: Vec::new(),
                producer_epoch: None,
                producer_id: None,
                prime: crate::acp::runner_lifecycle::PrimeOwnership::NotPrime,
            },
            unborn_fence: None,
            terminal: None,
            outcome: TerminalHandoffOutcome::Fresh,
            launch_required: true,
            launch_started: false,
            launch: None,
            selector_ended: false,
            preserve_native_history: false,
        }));
        storage
            .update(|rows, _| {
                rows[0].terminal_handoff = row.terminal_handoff.take();
                Ok(())
            })
            .unwrap();
        let _bin = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "claude",
            "#!/bin/sh\nexit 0\n",
        );
        let _takeover = super::super::tests::claude_takeover();
        use crate::session::initial_launch;
        let acceptance = initial_launch::Acceptance::capture("original daemon epoch");
        initial_launch::record(&id, 1, &acceptance).unwrap();
        let before = std::fs::read(storage.sessions_path()).unwrap();
        let error = set_session_id_for_test(profile, &id, SID_A, None)
            .await
            .unwrap_err();
        assert!(error.is::<super::ResumeRefused>(), "{error:#}");
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);

        let args = || SetSessionIdArgs {
            identifier: id.clone(),
            session_id: String::new(),
            store: None,
        };
        let accepted = initial_launch::pending(&id).unwrap();
        let fault = storage.at_launch_commit_for_test(
            &id,
            false,
            crate::session::CommitCutForTest::BeforeReplace,
            |_, _| anyhow::bail!("injected resume-target row replacement failure"),
        );
        let error = set_session_id(profile, args()).await.unwrap_err();
        assert!(format!("{error:#}").contains("injected resume-target row replacement failure"));
        drop(fault);
        assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
        assert_eq!(
            initial_launch::pending(&id).unwrap(),
            accepted,
            "failed target replacement cannot advance approval ahead of the persisted handoff"
        );
        set_session_id(profile, args()).await.unwrap();
        let repaired = stored(&storage, &id);
        let handoff = repaired.terminal_handoff.unwrap();
        assert_eq!(handoff.id, intent_id);
        assert_eq!(handoff.generation, 2);
        assert_eq!(handoff.terminal.unwrap().intent, ResumeIntent::Cleared);
        assert_eq!(
            initial_launch::pending(&id).unwrap(),
            Some(initial_launch::Admission {
                generation: 2,
                acceptance,
            }),
            "target selection carries, but never replaces, first-start consent"
        );
        storage
            .update(|rows, _| {
                rows[0].terminal_handoff.as_mut().unwrap().launch_started = true;
                Ok(())
            })
            .unwrap();
        assert!(set_session_id(profile, args()).await.is_err());
        assert_eq!(stored(&storage, &id).lifecycle_generation, 2);
        for stage in [
            TerminalHandoffStage::TerminalLaunchOwed,
            TerminalHandoffStage::ProjectionCleanupOwed,
        ] {
            storage
                .update(|rows, _| {
                    let row = &mut rows[0];
                    let conversation = serde_json::to_value(row.conversation_state())?;
                    row.runtime = crate::session::View::Terminal;
                    let handoff = row.terminal_handoff.as_mut().unwrap();
                    handoff.stage = stage;
                    handoff.launch = Some(serde_json::from_value(serde_json::json!({
                        "generation": handoff.generation,
                        "prior": conversation,
                        "launched": conversation,
                        "capture_started_at": null,
                        "omp_capture_metadata": null,
                        "confirm_desired_conversation": false,
                    }))?);
                    Ok(())
                })
                .unwrap();
            let before = std::fs::read(storage.sessions_path()).unwrap();
            let error = set_session_id(profile, args()).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("neither a pane receipt nor a pre-launch inventory")
            );
            assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
        }
    }

    #[tokio::test]
    #[serial]
    async fn set_session_id_clears_sandboxed_transcript_targets_without_rebinding() {
        let temp = tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let transcript = temp.path().join("original.jsonl");
        std::fs::write(&transcript, "saved conversation\n").unwrap();

        for tool in ["pi", "omp"] {
            let mut inst = Instance::new("sandboxed target", temp.path().to_str().unwrap());
            inst.tool = tool.into();
            inst.sandbox_info = Some(
                serde_json::from_value(serde_json::json!({
                    "enabled": true,
                    "image": "fixture",
                    "container_name": format!("clear-{tool}")
                }))
                .unwrap(),
            );
            let mut observed = crate::session::ConversationBinding::unknown(SID_A);
            observed.transcript_path = Some(transcript.clone());
            inst.agent_session_id = Some(SID_A.into());
            inst.agent_session_binding = Some(observed.clone());
            inst.resume_intent = ResumeIntent::Use(SID_B.into());
            inst.resume_binding = Some(crate::session::ConversationBinding::unknown(SID_B));
            inst.resume_probe_failed_sid = Some(SID_A.into());
            let profile = format!("clear-sandbox-{tool}");
            let (storage, id) = seed(&profile, inst);

            let before = std::fs::read(storage.sessions_path()).unwrap();
            let refusal = set_session_id(
                &profile,
                SetSessionIdArgs {
                    identifier: id.clone(),
                    session_id: SID_B.into(),
                    store: Some(transcript.clone()),
                },
            )
            .await
            .unwrap_err();
            assert!(format!("{refusal:#}")
                .contains("sandbox recovery must use its managed mounted store"));
            assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);

            set_session_id(
                &profile,
                SetSessionIdArgs {
                    identifier: id.clone(),
                    session_id: String::new(),
                    store: None,
                },
            )
            .await
            .unwrap();

            let row = stored(&storage, &id);
            assert_eq!(row.resume_intent, ResumeIntent::Cleared);
            assert!(row.resume_binding.is_none());
            assert!(row.resume_probe_failed_sid.is_none());
            assert_eq!(row.agent_session_id.as_deref(), Some(SID_A));
            assert_eq!(row.agent_session_binding, Some(observed));
            assert_eq!(
                std::fs::read_to_string(&transcript).unwrap(),
                "saved conversation\n"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn set_session_id_rejects_structured_view_session() {
        let temp = tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());

        let mut inst = Instance::new("acp_session", "/tmp/x");
        inst.runtime = crate::session::View::Structured;
        let (storage, id) = seed("acp-reject", inst);

        let _err = set_session_id(
            "acp-reject",
            SetSessionIdArgs {
                identifier: id.clone(),
                session_id: SID_A.to_string(),
                store: None,
            },
        )
        .await
        .expect_err("set-session-id must reject structured view-mode sessions");

        let row = stored(&storage, &id);
        assert_eq!(
            row.resume_intent,
            ResumeIntent::Default,
            "rejected call must not mutate intent"
        );
        assert_eq!(
            row.agent_session_id, None,
            "rejected call must not mutate sid"
        );
    }
}
