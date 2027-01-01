//! Switching a session between the terminal (tmux) and structured views.

use serde::Serialize;

use crate::acp::establishment::EstablishmentRefusal;
use crate::acp::protocol::{
    ContainerState, TerminalCheckResponse, TerminalContext, TerminalConversation, TerminalExpected,
    TerminalSwitchReason, TerminalSwitchRequest,
};
use crate::acp::state::StartupCause;
use crate::server::api::{find_instance, instance_exists};
use crate::session::initial_launch;
use crate::session::{
    Held, Instance, ManagedResumeCause, ManagedResumeRefused, ResumeAttemptPolicy, ResumeIntent,
    SessionStore, Status, TerminalContextResume, Unserved, View,
};

use super::*;

#[derive(Debug, Serialize)]
pub struct ViewSwitchResponse {
    pub session_id: String,
    pub view: View,
}

async fn view_response(state: &Arc<AppState>, session_id: String, view: View) -> Response {
    let published = match state.runtime.publish(state).await {
        Ok(published) => published,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let Some(row) = published
        .value
        .contents
        .sessions
        .iter()
        .find(|row| row.id == session_id)
    else {
        return session_not_found();
    };
    if row.view != view {
        return StatusCode::CONFLICT.into_response();
    }
    crate::server::runtime::mutation_response(
        &published.value.cursor,
        Json(ViewSwitchResponse { session_id, view }),
    )
}

fn internal_error(message: &'static str) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, message).into_response()
}

/// How a structured-view spawn seeds its transcript when the view is enabled.
struct StructuredSeed {
    stored_acp_session_id: Option<String>,
    seed_history_replay: bool,
    import_terminal: bool,
}

/// An existing `acp_session_id` is loaded (replayed only when importing).
/// Otherwise a CLI-resumable terminal transcript in `agent_session_id` is
/// carried into a seeded `session/load` (#2252), if the transcript is present.
fn resolve_structured_seed(
    cli_resumable: bool,
    acp_session_id: Option<&str>,
    agent_session_id: Option<&str>,
    import_pending: bool,
    transcript_present: bool,
) -> StructuredSeed {
    if let Some(id) = acp_session_id.filter(|id| !id.is_empty()) {
        return StructuredSeed {
            stored_acp_session_id: Some(id.to_string()),
            seed_history_replay: import_pending,
            import_terminal: false,
        };
    }
    if cli_resumable && transcript_present {
        if let Some(id) = agent_session_id.filter(|s| !s.trim().is_empty()) {
            return StructuredSeed {
                stored_acp_session_id: Some(id.to_string()),
                seed_history_replay: true,
                import_terminal: true,
            };
        }
    }
    StructuredSeed {
        stored_acp_session_id: None,
        seed_history_replay: import_pending,
        import_terminal: false,
    }
}

fn structured_seed_for(
    instance: &Instance,
    agent_name: &str,
    selected_session_id: Option<&str>,
) -> (
    StructuredSeed,
    Option<crate::session::capture::ClaudeStorePin>,
) {
    let claude_store_pin = instance.selected_claude_store_pin();
    let selected_acp_session_id = match &instance.resume_intent {
        ResumeIntent::Use(id) => Some(id.as_str()),
        ResumeIntent::Cleared => None,
        _ => instance.acp_session_id.as_deref(),
    };
    let resume_sid = if matches!(instance.resume_intent, ResumeIntent::Cleared) {
        None
    } else {
        selected_session_id.or(instance.agent_session_id.as_deref())
    };
    let registry = crate::acp::AgentRegistry::with_snapshot(&instance.launch_plugins());
    let identity = instance.execution_identity_name(&registry, agent_name);
    let cli_resumable =
        crate::agents::acp_transcript_cli_resumable(&registry, &identity, agent_name);
    let transcript_present = cli_resumable
        && selected_acp_session_id.is_none_or(str::is_empty)
        && resume_sid.is_some_and(|sid| enable_import_transcript_present(instance, &identity, sid));
    let seed = resolve_structured_seed(
        cli_resumable,
        selected_acp_session_id,
        resume_sid,
        instance.import_pending == Some(true),
        transcript_present,
    );
    (seed, claude_store_pin)
}

fn adopt_persisted_structured_instance(
    cached: Instance,
    mut persisted: Instance,
    source_profile: &str,
) -> Instance {
    persisted.source_profile = source_profile.to_owned();
    crate::server::reload::merge_runtime_fields(cached, &mut persisted);
    persisted
}

pub async fn acp_enable(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    if !instance_exists(&state, &id).await {
        return session_not_found();
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    // Serializes the transition with disable and with the deferred spawn.
    let inst_lock = state.instance_lock(&id).await;
    let _transition_guard = inst_lock.lock().await;
    let Some(mut instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let selected_conversation = instance
        .selected_claude_conversation()
        .map(|(sid, execution)| (sid.to_owned(), execution.clone()));
    let selected_binding = selected_conversation.as_ref().and_then(|_| {
        instance
            .conversation_target()
            .and_then(|(_, binding, _)| binding.cloned())
    });
    if instance.terminal_handoff.is_some() {
        return (StatusCode::CONFLICT, "terminal handoff is pending").into_response();
    }
    if instance.is_structured() {
        drop(namespace);
        return view_response(&state, id, View::Structured).await;
    }
    if let Err(blocked) = instance.ensure_startable() {
        return crate::server::api::start_blocked_response(blocked);
    }
    if let Some(refused) = crate::server::api::refuse_host_launch(instance.is_sandboxed()) {
        return refused;
    }

    // Judged on the explicit agent (or the tool), not `pick_agent_for_tool`'s
    // default fallback, which would accept every tool.
    let resolvable = {
        let profile = instance.source_profile.clone();
        let project_path = instance.repo_config_path().to_path_buf();
        let tool = instance.tool.clone();
        let agent_name = instance.agent_name.clone();
        let registry = crate::acp::AgentRegistry::with_defaults();
        tokio::task::spawn_blocking(move || {
            super::super::sessions::agent_is_acp_capable(
                &profile,
                &project_path,
                &tool,
                agent_name.as_deref(),
                &registry,
            )
        })
        .await
        .unwrap_or(false)
    };
    if !resolvable {
        return (
            StatusCode::BAD_REQUEST,
            format!(
                "no structured view agent registered for tool {:?}",
                instance.tool
            ),
        )
            .into_response();
    }

    let agent_name = pick_agent(&state, &instance, instance.agent_name.as_deref()).await;
    let (import_terminal, reservation) = match commit_structured_view(
        &state,
        &mut instance,
        selected_binding.as_ref(),
        &agent_name,
        namespace,
    )
    .await
    {
        Ok(import_terminal) => import_terminal,
        Err(response) => return response,
    };
    tracing::info!(
        target: "acp.switch",
        session = %id,
        to = "structured",
        agent = %agent_name,
        "view switched"
    );
    spawn_enabled_worker(
        state.clone(),
        instance,
        agent_name,
        selected_conversation,
        import_terminal,
        reservation,
    );
    view_response(&state, id, View::Structured).await
}

/// An explicit switch can start a conversation only when it has nothing to load or import.
fn structured_switch_needs_new(
    row: &Instance,
    seed: &StructuredSeed,
) -> Result<bool, EstablishmentRefusal> {
    if row
        .acp_establishment
        .as_ref()
        .is_some_and(|authority| authority.unresolved())
    {
        return Err(EstablishmentRefusal::Unresolved);
    }
    if seed.stored_acp_session_id.is_some() || row.selected_acp_target().is_ok() {
        return Ok(false);
    }
    // A terminal ID alone does not establish an import. An explicit switch
    // may start fresh, but must not replace pending structured work.
    if seed.seed_history_replay
        || (row.status == Status::Stopped && row.is_idle_dormant())
        || row.fork_pending.is_some()
        || matches!(
            row.resume_intent,
            ResumeIntent::Use(_) | ResumeIntent::Fork { .. }
        )
        || row.acp_session_id.as_ref().is_some_and(|id| !id.is_empty())
    {
        return Err(EstablishmentRefusal::NoSelection);
    }
    Ok(true)
}

/// Reserve the worker before committing and publishing the structured view.
async fn commit_structured_view(
    state: &Arc<AppState>,
    instance: &mut Instance,
    selected_binding: Option<&crate::session::ConversationBinding>,
    agent_name: &str,
    namespace: tokio::sync::OwnedRwLockReadGuard<()>,
) -> Result<(bool, crate::acp::supervisor::ResumeReservation), Response> {
    let inst_for_transition = instance.clone();
    let profile = instance.source_profile.clone();
    let commit_state = state.clone();
    let epoch = state.runtime.epoch().to_owned();
    let binding_for_transition = selected_binding.cloned();
    let agent_for_transition = agent_name.to_owned();
    let (inst_for_transition, agent_for_transition, kind) = tokio::task::spawn_blocking(move || {
        let (seed, _) = structured_seed_for(
            &inst_for_transition,
            &agent_for_transition,
            inst_for_transition.selected_claude_conversation().map(|(sid, _)| sid),
        );
        let kind = if seed.stored_acp_session_id.is_some()
            || inst_for_transition.selected_acp_target().is_ok()
        {
            crate::acp::supervisor::ResumeKind::Spawn
        } else {
            crate::acp::supervisor::ResumeKind::SpawnFirst
        };
        (inst_for_transition, agent_for_transition, kind)
    })
    .await
    .map_err(|error| {
        tracing::error!(target: "acp.switch", session = %instance.id, %error, "structured launch preflight failed");
        internal_error("failed to switch session to structured view")
    })?;
    // The reconciler admits before acquiring the instance lock. Reserve while
    // the row is still terminal, and keep that lease through deferred launch.
    let mut reservation = state
        .acp_supervisor
        .reserve_spawn(
            &instance.id,
            kind,
            crate::process::worker_registry::ResumeAuthority::Explicit,
        )
        .await
        .map_err(|error| supervisor_error_response("enable admission failed", &error))?;
    let cancellation = reservation.cancellation().clone();
    let transition = tokio::task::spawn_blocking(move || -> anyhow::Result<(Instance, bool)> {
        let _namespace = namespace;
        use crate::session::SessionStore;
        let storage = crate::server::session_store::NativeSessionStore::open(
            commit_state, &profile, Some(inst_for_transition.id.clone()),
        )?;
        let _lifecycle_lock = storage.storage()
            .acquire_instance_lifecycle_lock(&inst_for_transition.id)
            .map_err(|error| {
                anyhow::anyhow!("failed to acquire terminal-to-ACP lifecycle lock: {error}")
            })?;
        let source_conversation = inst_for_transition.conversation_state();
        let matches_source = |row: &Instance| {
            row.created_at == inst_for_transition.created_at
                && row.title == inst_for_transition.title
                && row.tool == inst_for_transition.tool
                && row.effective_profile() == profile
                && row.lifecycle_generation == inst_for_transition.lifecycle_generation
                && row.runtime == inst_for_transition.runtime
                && row.terminal_handoff.is_none()
                && row.project_path == inst_for_transition.project_path
                && row.agent_name == inst_for_transition.agent_name
                && row.agent_provider == inst_for_transition.agent_provider
                && row.acp_session_id == inst_for_transition.acp_session_id
                && row.fork_pending == inst_for_transition.fork_pending
                && row.import_pending == inst_for_transition.import_pending
                && row.acp_establishment == inst_for_transition.acp_establishment
                && source_conversation.matches_checkpoint(row)
        };
        let current = storage.load()?.into_iter()
            .find(|row| row.id == inst_for_transition.id)
            .ok_or(crate::session::SessionGone)?;
        current.ensure_startable()?;
        anyhow::ensure!(
            matches_source(&current),
            crate::session::LifecycleReservationError::Superseded
        );
        let (seed, _) = structured_seed_for(
            &current,
            &agent_for_transition,
            current.selected_claude_conversation().map(|(sid, _)| sid),
        );
        let start_new = structured_switch_needs_new(&current, &seed)?;
        let generation = current.lifecycle_generation.checked_add(1)
            .ok_or(crate::session::LifecycleReservationError::GenerationOverflow)?;
        anyhow::ensure!(
            !cancellation.is_cancelled(),
            SupervisorError::SpawnCancelled(inst_for_transition.id.clone())
        );
        // Again under the lock, before the terminal stops: the setting may have turned on since.
        crate::session::config::enforce_sandbox(current.is_sandboxed())?;
        initial_launch::check(&current.id, current.lifecycle_generation, Some(&epoch))?;
        if let Err(e) = inst_for_transition.kill_locked() {
            tracing::warn!(target: "acp.switch", session = %inst_for_transition.id, "kill tmux failed: {e}");
        }
        if let Err(error) = inst_for_transition.kill_ancillary_tmux_sessions_locked() {
            tracing::warn!(target: "acp.switch", session = %inst_for_transition.id, "kill ancillary tmux sessions failed: {error}");
        }
        // Still the terminal row here, so this stops the pane's scope; the
        // worker spawns after the transition, under a fresh unit name.
        inst_for_transition.release_scope()?;
        // The verified Terminal source no longer owns an ACP reload. Clear
        // the hint before committing the new Structured selection.
        crate::acp::mcp_stamp::McpStamp::release_reload(&inst_for_transition.id);
        let committed = (&storage as &dyn crate::session::SessionStore).update(|all, _groups| {
            let Some(slot) = all
                .iter_mut()
                .find(|candidate| candidate.id == inst_for_transition.id)
            else {
                anyhow::bail!(crate::session::SessionGone);
            };
            anyhow::ensure!(
                matches_source(slot),
                crate::session::LifecycleReservationError::Superseded
            );
            slot.ensure_startable()?;
            slot.runtime = View::Structured;
            slot.resume_intent.clone_from(&current.resume_intent);
            if let Some(binding) = &binding_for_transition {
                slot.agent_session_id = Some(binding.session_id.clone());
                slot.agent_session_binding = Some(binding.clone());
            }
            slot.acp_session_id.clone_from(&seed.stored_acp_session_id);
            if seed.seed_history_replay {
                slot.import_pending = Some(true);
            }
            // Structured status is event-driven and the tmux poller skips
            // structured rows, so a Running/Waiting status would never settle.
            slot.status = Status::Idle;
            slot.idle_dormant_since = None;
            slot.set_idle_entry(None);
            slot.last_error.clear();
            slot.last_error_evidence = None;
            slot.lifecycle_generation = generation;
            slot.acp_load_session_capable = None;
            if start_new {
                slot.arm_acp_establishment_for_view_switch(storage.storage())?;
            }
            let mut committed = slot.clone();
            committed.source_profile.clone_from(&profile);
            Ok((committed, seed.import_terminal))
        })?;
        // A failed or unconfirmed row commit must not advance the approval.
        initial_launch::with_resume(&current.id, current.lifecycle_generation, || {
            Ok((committed, generation))
        })
        .map_err(|error| error.context(crate::session::SessionCommitApplied))
    })
    .await;
    let id = instance.id.clone();
    let (committed, import_terminal) = match transition {
        Ok(Ok(committed)) => committed,
        Ok(Err(error)) if error.is::<crate::session::config::SandboxRequired>() => {
            return Err(crate::server::api::sandbox_policy_response(&error));
        }
        Ok(Err(error)) => {
            if let Some(error) = error.downcast_ref::<SupervisorError>() {
                return Err(supervisor_error_response("enable admission failed", error));
            }
            if error.downcast_ref::<crate::session::LifecycleReservationError>()
                == Some(&crate::session::LifecycleReservationError::Superseded)
                || error.is::<crate::session::SessionGone>()
            {
                return Err(launch_error_response("enable transition", &error));
            }
            if let Some(refusal) =
                error.downcast_ref::<crate::acp::establishment::EstablishmentRefusal>()
            {
                return Err(supervisor_error_response(
                    "enable refused",
                    &(*refusal).into(),
                ));
            }
            if let Some(refusal) = error
                .downcast_ref::<initial_launch::Refused>()
                .filter(|_| !error.is::<crate::session::SessionCommitApplied>())
            {
                return Err(initial_launch_refusal_response(refusal));
            }
            tracing::error!(target: "acp.switch", session = %id, "terminal-to-ACP transition failed: {error:#}");
            return Err(internal_error(
                "failed to switch session to structured view",
            ));
        }
        Err(join_error) => {
            tracing::error!(target: "acp.switch", session = %id, "terminal-to-ACP transition task panicked: {join_error}");
            return Err(internal_error(
                "failed to switch session to structured view",
            ));
        }
    };
    reservation.expected_lifecycle_generation = Some(committed.lifecycle_generation);
    reservation.establishment = committed.prepared_acp_retry().cloned().map(Arc::new);
    *instance = committed;
    state.runtime.publish(state).await.map_err(|error| {
        tracing::error!(target: "acp.switch", session = %id, %error, "view publication failed");
        internal_error("failed to publish structured view")
    })?;
    Ok((import_terminal, reservation))
}

/// Spawn the worker in the background so the response does not wait on a
/// container pull. Failures surface as a startup-error banner.
fn spawn_enabled_worker(
    state: Arc<AppState>,
    expected: Instance,
    agent_name: String,
    selected_conversation: Option<(String, crate::session::ExecutionBinding)>,
    import_terminal: bool,
    mut reservation: crate::acp::supervisor::ResumeReservation,
) {
    let session_id = expected.id.clone();
    let work = state.runtime.work.clone();
    work.spawn("server.acp_enable", async move {
        let exclusion = tokio::select! {
            biased;
            _ = reservation.cancellation().cancelled() => return,
            exclusion = crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &session_id, false) => {
                match exclusion {
                    Ok(exclusion) => exclusion,
                    Err(_) => return,
                }
            }
        };
        let supervisor = &state.acp_supervisor;
        let request = match deferred_enable_request(
            &state,
            &expected,
            agent_name.clone(),
            selected_conversation,
            import_terminal,
            exclusion,
            &mut reservation,
        )
        .await
        {
            None => return,
            Some(Ok(request)) => request,
            Some(Err(_)) if reservation.cancellation().is_cancelled() => return,
            Some(Err(EnableFailure::LoginRequired(blocked))) => {
                publish_login_required_if_current(
                    &state,
                    &session_id,
                    &expected.source_profile,
                    expected.lifecycle_generation,
                    &blocked,
                )
                .await;
                return;
            }
            Some(Err(EnableFailure::Other { message, cause })) => {
                tracing::warn!(target: "acp.switch", session = %session_id, %message,
                    "deferred structured launch failed");
                publish_startup_error_with_cause_if_current(&state, &session_id,
                    &expected.source_profile, expected.lifecycle_generation, message, cause, false)
                    .await;
                return;
            }
        };
        if let Err(e) = supervisor.spawn_inner(request, reservation).await {
            let message = structured_spawn_error_message(&e, &agent_name);
            tracing::warn!(target: "acp.switch", session = %session_id, "spawn after enable: {message}");
            publish_startup_error_with_cause_if_current(&state, &session_id,
                &expected.source_profile, expected.lifecycle_generation, message,
                e.startup_cause(), false).await;
        }
    });
}

/// Why an enable could not build its spawn request: the launch waits for the sandbox login,
/// or another failure with its diagnosed cause, if any.
#[derive(Debug)]
enum EnableFailure {
    LoginRequired(crate::session::SandboxLoginRequired),
    Other {
        message: String,
        cause: Option<StartupCause>,
    },
}

fn enable_import_transcript_present(instance: &Instance, identity: &str, sid: &str) -> bool {
    instance.claude_transcript_on_disk(identity, sid) != Some(false)
}

/// Built from the live row under the transition lock, since a provider switch
/// may commit while the enable waits. `None` once the session left the
/// structured view, or when its agent already runs or starts.
async fn deferred_enable_request(
    state: &Arc<AppState>,
    expected: &Instance,
    agent_name: String,
    selected_conversation: Option<(String, crate::session::ExecutionBinding)>,
    import_terminal: bool,
    exclusion: crate::server::acp_sandbox::LaunchExclusion,
    reservation: &mut crate::acp::supervisor::ResumeReservation,
) -> Option<Result<SpawnRequest, EnableFailure>> {
    let session_id = expected.id.as_str();
    if reservation.cancellation().is_cancelled() {
        return None;
    }
    let instance = find_instance(state, session_id).await.filter(|row| {
        row.is_structured()
            && row.terminal_handoff.is_none()
            && row.launch_is_finalized()
            && row.lifecycle_generation == expected.lifecycle_generation
            && row.created_at == expected.created_at
            && row.source_profile == expected.source_profile
            && row.ensure_startable().is_ok()
    })?;
    let epoch = state.runtime.epoch().to_owned();
    let bound = tokio::task::spawn_blocking(move || {
        let mut instance = instance;
        crate::server::session_spawn::bind_initial_plugins_for_launch(&mut instance, &epoch)?;
        Ok::<_, anyhow::Error>(instance)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let instance = match bound {
        Ok(instance) => instance,
        Err(error) => {
            return Some(Err(EnableFailure::Other {
                message: error.to_string(),
                cause: None,
            }));
        }
    };
    let (native, exclusion) = match launch_store_for(state, &instance, exclusion).await {
        Ok(store) => store,
        Err(_) => {
            return Some(Err(EnableFailure::Other {
                message: "session source unavailable".to_owned(),
                cause: None,
            }))
        }
    };
    let exclusion = match crate::server::acp_sandbox::admit_sandbox_launch(
        native.clone(),
        instance.clone(),
        exclusion,
        Some(agent_name.clone()),
        Vec::new(),
    )
    .await
    {
        Ok(exclusion) => exclusion,
        Err(error) => {
            if reservation.cancellation().is_cancelled() {
                return None;
            }
            if let Some(login) = error.downcast_ref::<crate::session::SandboxLoginRequired>() {
                state.session_service.sandbox_login.hold(
                    session_id,
                    crate::server::sandbox_login::LaunchOrigin::Interactive,
                    login,
                );
                return Some(Err(EnableFailure::LoginRequired(login.clone())));
            }
            tracing::warn!(target: "acp.switch", session = %session_id, "sandbox admission failed: {error:#}");
            return Some(Err(EnableFailure::Other {
                message: format!(
                    "container start failed: {}",
                    crate::server::acp_sandbox::launch_error_text(&error)
                ),
                cause: StartupCause::of_launch_error(&error),
            }));
        }
    };
    let mut admission = crate::acp::supervisor::LaunchAdmission {
        establishment: reservation.establishment.clone(),
        store: native.clone(),
        generation: instance.lifecycle_generation,
        namespace: Some(state.profile_namespace.clone()),
        native_scope: None,
    };
    let initial_plugins = instance
        .has_initial_plugins()
        .then(|| instance.launch_plugins());
    let mut instance = match exclusion
        .prepare_native_establishment(&state.acp_supervisor, &mut admission, reservation)
        .await
    {
        Ok(row) => row,
        Err(error) => {
            return Some(Err(EnableFailure::Other {
                message: error.to_string(),
                cause: None,
            }));
        }
    };
    if let Some(plugins) = initial_plugins {
        instance.bind_initial_plugins(plugins);
    }
    let (sandbox_info, exclusion) =
        match crate::server::acp_sandbox::ensure_container_for_session_with_request_env(
            native,
            instance.clone(),
            exclusion,
            Some(agent_name.clone()),
            Vec::new(),
        )
        .await
        {
            Ok(info) => info,
            Err(error) => {
                admission
                    .release_unissued_selection(reservation.lease().producer_id())
                    .await;
                tracing::warn!(target: "acp.switch", session = %session_id, "container ensure failed: {error:#}");
                return Some(Err(EnableFailure::Other {
                    message: format!(
                        "container start failed: {}",
                        crate::server::acp_sandbox::launch_error_text(&error)
                    ),
                    cause: StartupCause::of_launch_error(&error),
                }));
            }
        };
    drop(exclusion);
    // Container setup may have corrected the workdir that locates the transcript.
    if sandbox_info.is_some() {
        instance.sandbox_info.clone_from(&sandbox_info);
    }
    let (seed, claude_store_pin) = structured_seed_for(
        &instance,
        &agent_name,
        selected_conversation.as_ref().map(|(sid, _)| sid.as_str()),
    );
    let import_terminal = import_terminal
        && matches!(
            admission.establishment.as_ref().map(|attempt| &attempt.target),
            Some(crate::acp::establishment::EstablishmentTarget::Load {
                session_id,
                import: true,
            }) if instance.agent_session_id.as_ref() == Some(session_id)
        );
    if import_terminal
        && instance.agent_session_id.as_deref().is_some_and(|sid| {
            let registry = crate::acp::AgentRegistry::with_snapshot(&instance.launch_plugins());
            let identity = instance.execution_identity_name(&registry, &agent_name);
            !enable_import_transcript_present(&instance, &identity, sid)
        })
    {
        admission
            .release_unissued_selection(reservation.lease().producer_id())
            .await;
        return Some(Err(EnableFailure::Other {
            message: "terminal transcript is missing".into(),
            cause: None,
        }));
    }
    Some(Ok(SpawnRequest {
        launch_admission: Some(admission),
        stored_acp_session_id: seed.stored_acp_session_id,
        seed_history_replay: seed.seed_history_replay,
        prior_conversation: instance.acp_session_id.is_some()
            || instance.agent_session_id.is_some()
            || instance.pi_session_path.is_some()
            || selected_conversation.is_some(),
        sandbox_continuation: if import_terminal {
            crate::acp::supervisor::SandboxContinuation::ImportTerminal
        } else {
            crate::acp::supervisor::SandboxContinuation::Persisted
        },
        claude_store_pin,
        ..spawn_request_for(&instance, agent_name, sandbox_info)
    }))
}

type HandoffKey = crate::session::TerminalHandoffKey;
type HandoffIntent = crate::session::TerminalHandoffIntent;
type HandoffStage = crate::session::TerminalHandoffStage;
type HandoffContext = crate::session::TerminalHandoffContext;
type NativeHandoffStore = crate::server::session_store::NativeSessionStore;

struct HandoffReservationCapture {
    target: crate::acp::supervisor::RetirementTarget,
    runner: crate::session::purge_owners::RunnerCapture,
    may_fence_unborn: bool,
    profile_identity: (u64, u64),
}

pub(crate) enum HandoffRecovery {
    Maintenance,
    Startup,
}

struct HandoffExclusion {
    _namespace: tokio::sync::OwnedRwLockReadGuard<()>,
    _submission: tokio::sync::OwnedMutexGuard<()>,
    _instance: tokio::sync::OwnedMutexGuard<()>,
}

impl HandoffExclusion {
    async fn acquire(state: &Arc<AppState>, id: &str) -> anyhow::Result<Self> {
        let namespace = state.profile_namespace.clone().read_owned().await;
        let submission = state
            .session_service
            .prompt_submission_for_session(id)
            .await
            .ok_or(crate::session::SessionGone)?;
        let instance = state.instance_lock(id).await.lock_owned().await;
        Ok(Self {
            _namespace: namespace,
            _submission: submission,
            _instance: instance,
        })
    }
}

struct TerminalHandoff {
    native: Option<NativeHandoffStore>,
    session_id: String,
    key: Option<HandoffKey>,
    driver: Arc<crate::session::TerminalHandoffDriver>,
}

impl TerminalHandoff {
    fn new(
        native: NativeHandoffStore,
        session_id: String,
        driver: Arc<crate::session::TerminalHandoffDriver>,
    ) -> Self {
        Self {
            native: Some(native),
            session_id,
            key: None,
            driver,
        }
    }

    fn store(&self) -> &NativeHandoffStore {
        self.native.as_ref().expect("owned handoff store")
    }

    fn update_owned(
        &mut self,
        mutate: impl FnOnce(&mut Vec<Instance>) -> anyhow::Result<HandoffKey>,
    ) -> anyhow::Result<HandoffKey> {
        let mut candidate = None;
        let result = (self.store() as &dyn SessionStore).update(|rows, _| {
            let key = mutate(rows)?;
            candidate = Some(key);
            Ok(())
        });
        let landed = match &result {
            Ok(()) => true,
            Err(error) if error.is::<crate::session::SessionCommitApplied>() => true,
            Err(_) => candidate.is_some_and(|key| self.owns_on_disk(key)),
        };
        if landed {
            self.key = candidate;
        }
        result?;
        candidate.ok_or_else(|| anyhow::anyhow!("handoff mutation was not invoked"))
    }

    fn owns_on_disk(&self, key: HandoffKey) -> bool {
        if crate::migrations::ensure_schema_supported().is_err() {
            return false;
        }
        let storage = self.store().storage();
        let Ok(identity) = storage.bound_profile_identity() else {
            return false;
        };
        storage.load_complete_with_groups().is_ok_and(|(rows, _)| {
            rows.iter().any(|row| {
                row.id == self.session_id
                    && row.lifecycle_reservation_is_owned(
                        crate::session::LifecycleOperation::Launch,
                        key.generation,
                    )
                    && row.terminal_handoff.as_ref().is_some_and(|intent| {
                        intent.id == key.id
                            && intent.generation == key.generation
                            && intent.profile == storage.profile()
                            && intent.profile_identity == identity
                    })
            })
        })
    }
}

impl Drop for TerminalHandoff {
    fn drop(&mut self) {
        if let (Some(native), Some(key)) = (self.native.take(), self.key) {
            SessionStore::defer_lifecycle_release(
                native,
                self.session_id.clone(),
                crate::session::LifecycleRelease::Reservation(
                    crate::session::LifecycleOperation::Launch,
                ),
                key.generation,
                None,
            );
        }
    }
}

fn initial_launch_refusal_response(refusal: &initial_launch::Refused) -> Response {
    let code = match refusal {
        initial_launch::Refused::ChangedSetup => crate::daemon::ApiErrorCode::PluginsChanged,
        initial_launch::Refused::Unreadable { .. } => crate::daemon::ApiErrorCode::StartFailed,
    };
    crate::server::api::text_error_with_code_header(code, refusal.to_string())
}

fn handoff_unavailable(error: &anyhow::Error) -> Response {
    if let Some(refusal) = error.downcast_ref::<initial_launch::Refused>() {
        return initial_launch_refusal_response(refusal);
    }
    if let Some(refusal) = error.downcast_ref::<crate::session::UnreceiptedTerminalPane>() {
        return (StatusCode::CONFLICT, refusal.to_string()).into_response();
    }
    tracing::warn!(target: "acp.switch", %error, "terminal handoff remains pending");
    terminal_refusal(TerminalSwitchReason::HandoffPending, "")
}

fn handoff_resume_refusal(refusal: &ManagedResumeRefused) -> Response {
    let cause = refusal.0;
    let message = match cause {
        ManagedResumeCause::PreviousProbeFailed
        | ManagedResumeCause::PreviousProbeFailedInSandboxTranscript =>
            "The previous Terminal resume probe failed. Choose Fresh explicitly to start a new conversation without deleting the original.",
        _ => cause.message(),
    };
    let mut response = crate::server::api::text_error_with_code_header(
        crate::daemon::ApiErrorCode::ManagedResumeRefused(cause),
        message,
    );
    crate::server::api::set_managed_resume_cause(&mut response, cause);
    response
}

/// A failure before any switch is reserved. No switch code: none is in flight.
fn switch_unavailable(error: &anyhow::Error, message: &'static str) -> Response {
    tracing::warn!(target: "acp.switch", %error, "{message}");
    (StatusCode::SERVICE_UNAVAILABLE, message).into_response()
}

const CHECK_UNAVAILABLE: &str = "Couldn't check the switch to Terminal view; retry shortly";
const SWITCH_UNAVAILABLE: &str = "Couldn't start the switch to Terminal view; retry shortly";

const COMMAND_SELECTOR_CONFLICT: &str = "This Session's command picks a conversation with its own session flag, and AoE holds one for it too; remove the session flag from its command or arguments to switch";
/// A handoff owed from before the refusal above, whose launch the command's own session selector
/// refused; it ended in Terminal view. Clearing AoE's id is a way out only there; Structured view
/// refuses that clear.
#[derive(Debug, thiserror::Error)]
#[error("{}", Instance::handoff_refused(.0))]
struct CommandSelectorEnded(String);

/// A coded refusal, so a client can show the matching dialog state. The body
/// stays plain text because the current web client shows it as it is.
fn terminal_refusal(reason: TerminalSwitchReason, agent: &str) -> Response {
    use TerminalSwitchReason::*;
    let message = match reason {
        AgentNotResumable => "This agent can't carry the conversation into Terminal view".into(),
        NoConversationYet => "There is no conversation to carry into Terminal view yet".into(),
        EarlierConversation => {
            "Terminal view resumes this Session's conversation from before Structured view".into()
        }
        ConversationNotBound => format!(
            "This Session's conversation can't be carried into Terminal view: {}",
            crate::session::UNBOUND_STORE_HINT
        ),
        Sandboxed => "This Session runs in a sandbox, so its conversation can't be carried into Terminal view. If the container is stopped, start it with `aoe acp restart <session>` and switch again".into(),
        HandoffPending => "A view switch is still finishing; retry shortly".into(),
        NoTerminalTool => {
            format!("{agent} has no terminal tool; switch to another agent before terminal view")
        }
        ContextUnconfirmed => "The conversation is still being saved; retry shortly".into(),
        SessionChanged => "The Session changed during the switch; retry".into(),
        PlanChanged => "What this switch does changed since you checked; review it and confirm again".into(),
        NotStructured => "This Session isn't in Structured view".into(),
        CommandSelectsConversation => {
            "This Session's command picks its own conversation; switch without a choice, or remove the session flag from its command".into()
        }
        CommandSelectorConflict => COMMAND_SELECTOR_CONFLICT.into(),
        SandboxStartFailed => "This Session's sandbox container did not start".into(),
        ResumeUnverifiable => "Terminal view cannot verify this Session's earlier conversation; restore its agent store, or clear it with `aoe session set-session-id <session> \"\"`".into(),
    };
    crate::server::api::text_error_with_code_header(
        crate::daemon::ApiErrorCode::TerminalSwitchRefused(reason),
        message,
    )
}

/// The refusal for a sandbox container that did not come up before a switch to Terminal view
/// reserved anything. Errors with their own coded response keep it.
fn sandbox_preflight_refusal(error: &anyhow::Error) -> Response {
    use crate::session::{
        BeforeStartHookError, LifecycleReservationError, NativeStoreUnavailable,
        SandboxLoginRequired, SandboxLoginUnsupported, SessionGone,
    };
    if error.is::<SandboxLoginRequired>()
        || error.is::<SandboxLoginUnsupported>()
        || error.is::<BeforeStartHookError>()
        || error.is::<SessionGone>()
        || error.is::<LifecycleReservationError>()
        || error.is::<NativeStoreUnavailable>()
    {
        return launch_error_response("sandbox container for Terminal view", error);
    }
    tracing::warn!(target: "acp.switch", %error, "sandbox container did not start before the switch");
    crate::server::api::text_error_with_code_header(
        crate::daemon::ApiErrorCode::TerminalSwitchRefused(
            TerminalSwitchReason::SandboxStartFailed,
        ),
        format!("The sandbox container did not start: {error:#}"),
    )
}

/// What a switch to Terminal view would do with the conversation. The check and
/// the switch both read this, so the dialog never promises what the switch refuses.
#[derive(Debug)]
enum TerminalPlan {
    Continues {
        native_store: crate::session::ExecutionBinding,
    },
    /// No ACP conversation yet, but the row's stored target resumes; the switch keeps the row as is.
    ResumesEarlier,
    StartsFresh(TerminalSwitchReason),
    Blocked(TerminalSwitchReason),
    /// The row's command carries its own native session selector, so the launch follows it
    /// whatever AoE records. Holds what a switch with no choice does.
    CommandDecides(Box<TerminalPlan>),
}

impl TerminalPlan {
    /// The plan as AoE sees it, without the command's own selector.
    fn agent_plan(&self) -> &Self {
        match self {
            Self::CommandDecides(plan) => plan,
            plan => plan,
        }
    }
}

fn handoff_context(
    plan: TerminalPlan,
    conversation: Option<TerminalConversation>,
) -> Result<HandoffContext, TerminalSwitchReason> {
    match (plan, conversation) {
        (TerminalPlan::Blocked(reason), _) => Err(reason),
        (TerminalPlan::CommandDecides(_), Some(_)) => {
            Err(TerminalSwitchReason::CommandSelectsConversation)
        }
        (TerminalPlan::CommandDecides(plan), None) => handoff_context(*plan, None),
        (TerminalPlan::Continues { native_store }, None | Some(TerminalConversation::Continue)) => {
            Ok(HandoffContext::Keep { native_store })
        }
        (_, Some(TerminalConversation::Fresh)) => Ok(HandoffContext::Discard),
        (TerminalPlan::ResumesEarlier, None | Some(TerminalConversation::Continue)) => {
            Ok(HandoffContext::Discard)
        }
        (TerminalPlan::StartsFresh(reason), Some(TerminalConversation::Continue)) => Err(reason),
        // Without a choice, only an Agent or Session with nothing to carry starts fresh.
        (
            TerminalPlan::StartsFresh(
                reason @ (TerminalSwitchReason::ConversationNotBound
                | TerminalSwitchReason::Sandboxed
                | TerminalSwitchReason::ResumeUnverifiable),
            ),
            None,
        ) => Err(reason),
        (TerminalPlan::StartsFresh(_), None) => Ok(HandoffContext::Discard),
    }
}

/// The outcome a reservation records. An earlier conversation retires as `Discard`, so it
/// records whether that continues.
fn recorded_outcome(
    plan: &TerminalPlan,
    conversation: Option<TerminalConversation>,
) -> Option<TerminalConversation> {
    match (plan.agent_plan(), conversation) {
        (_, Some(TerminalConversation::Fresh)) => Some(TerminalConversation::Fresh),
        (TerminalPlan::ResumesEarlier, _) => Some(TerminalConversation::Continue),
        _ => None,
    }
}

/// What a persisted handoff does with the conversation, as it recorded.
fn handoff_outcome(outcome: crate::session::TerminalHandoffOutcome) -> TerminalConversation {
    match outcome {
        crate::session::TerminalHandoffOutcome::Continue => TerminalConversation::Continue,
        crate::session::TerminalHandoffOutcome::Fresh => TerminalConversation::Fresh,
    }
}

/// Whether driving a persisted handoff gives the caller what it asked for. No choice drives any.
fn pending_handoff_honours(
    outcome: TerminalConversation,
    conversation: Option<TerminalConversation>,
) -> bool {
    conversation.is_none_or(|asked| asked == outcome)
}

async fn sandbox_stopped(id: &str, instance: &Instance) -> bool {
    instance.is_sandboxed() && !super::install::container_running(id).await
}

async fn terminal_plan(
    state: &Arc<AppState>,
    id: &str,
    instance: &Instance,
    agent: &str,
    source_event_seq: u64,
) -> anyhow::Result<TerminalPlan> {
    let mut plan = agent_terminal_plan(state, id, instance, agent, source_event_seq).await?;
    // A stopped container's store can't be read, so starting fresh could drop a conversation
    // that exists inside it.
    if matches!(plan, TerminalPlan::StartsFresh(_)) && sandbox_stopped(id, instance).await {
        plan = TerminalPlan::Blocked(TerminalSwitchReason::Sandboxed);
    }
    Ok(match plan {
        TerminalPlan::Blocked(_) => plan,
        // Retirement replaces a pending rebind's command and conversation, so the old command's
        // selector never reaches the launch.
        plan if instance.terminal_rebind_pending => plan,
        plan if instance.command_session_selector().is_some() => {
            // The launch refuses the selector beside AoE's own conversation, so refuse before
            // retirement rather than leave the switch owed. A row that can't start owes no launch.
            if instance.ensure_startable().is_ok()
                && command_selector_conflicts(
                    instance,
                    matches!(plan, TerminalPlan::Continues { .. }),
                )
            {
                TerminalPlan::Blocked(TerminalSwitchReason::CommandSelectorConflict)
            } else {
                TerminalPlan::CommandDecides(Box::new(plan))
            }
        }
        TerminalPlan::ResumesEarlier => {
            let mut instance = instance.clone();
            let launchable = tokio::task::spawn_blocking(move || {
                if instance
                    .tmux_session()
                    .is_ok_and(|session| session.exists_live() && !session.is_pane_dead())
                {
                    return true;
                }
                // A row that owes no launch has nothing to attest.
                if instance.ensure_startable().is_err() {
                    return true;
                }
                if instance.is_sandboxed() {
                    // A stopped container's store is unreadable until it starts, so the switch
                    // attests it after the pre-flight.
                    if !crate::containers::DockerContainer::from_session_id(&instance.id)
                        .is_running()
                        .unwrap_or(false)
                    {
                        return true;
                    }
                    instance.adopt_live_container_workdir();
                }
                instance.terminal_resume_attested()
            })
            .await
            .unwrap_or(false);
            if launchable {
                plan
            } else {
                TerminalPlan::StartsFresh(TerminalSwitchReason::ResumeUnverifiable)
            }
        }
        plan => plan,
    })
}

/// Whether the launch refuses `row`'s command selector beside AoE's own conversation. A switch
/// that `keeps_target` commits one; otherwise the row's own state decides.
fn command_selector_conflicts(row: &Instance, keeps_target: bool) -> bool {
    if keeps_target {
        row.command_session_selector().is_some()
    } else {
        row.command_selector_refuses_launch()
    }
}

async fn agent_terminal_plan(
    state: &Arc<AppState>,
    id: &str,
    instance: &Instance,
    agent: &str,
    source_event_seq: u64,
) -> anyhow::Result<TerminalPlan> {
    use TerminalSwitchReason::*;
    let mut resolved = None;
    if instance.terminal_rebind_pending {
        // The switch rebinds the row to the destination agent's tool first, so this case alone
        // resolves from the agent rather than from the row's own command.
        return Ok(
            if crate::agents::terminal_tool_for_acp_agent(agent).is_none() {
                TerminalPlan::Blocked(NoTerminalTool)
            } else {
                TerminalPlan::StartsFresh(AgentNotResumable)
            },
        );
    }
    // Whatever the agent's own terminal tool, a switch that leaves this row as it is launches
    // the row's own command, and one that resolves nothing would only land in a bare shell.
    if !instance.terminal_launch_resolves_command() {
        return Ok(TerminalPlan::Blocked(NoTerminalTool));
    }
    // A stored conversation the Terminal launch itself would resume.
    let resumes_earlier = instance.conversation_target().is_some()
        && matches!(
            instance.terminal_context_resume_cached_with(|| {
                resolved.insert(crate::session::resume_profile_config(
                    &instance.source_profile,
                ))
            }),
            TerminalContextResume::Available
                | TerminalContextResume::RuntimeCheckRequired
                | TerminalContextResume::ForkPending
                | TerminalContextResume::PreviousFailure
        );
    let registry = crate::acp::AgentRegistry::with_defaults();
    if !instance.terminal_resumes_acp_transcript(&registry, agent) {
        return Ok(if resumes_earlier {
            TerminalPlan::ResumesEarlier
        } else {
            TerminalPlan::StartsFresh(AgentNotResumable)
        });
    }
    let Some(sid) = instance.acp_session_id.as_deref() else {
        return Ok(if resumes_earlier {
            TerminalPlan::ResumesEarlier
        } else {
            TerminalPlan::StartsFresh(NoConversationYet)
        });
    };
    let latest = state
        .acp_event_store
        .handoff_context_event(id, 0, source_event_seq)?;
    // A view switch records the Terminal conversation before any worker has loaded it, so
    // Terminal can still resume it. Without the marker, only a sandbox's single store makes
    // that safe: on a host, the id may belong to another store.
    let unloaded = resumes_earlier
        && matches!(instance.conversation_target(), Some((target, _, false)) if target == sid)
        && (instance.import_pending == Some(true) || (instance.is_sandboxed() && latest.is_none()));
    match latest {
        Some((_, crate::acp::Event::AcpSessionAssigned { acp_session_id, .. }))
            if acp_session_id == sid => {}
        Some(_) if !unloaded => return Ok(TerminalPlan::Blocked(ContextUnconfirmed)),
        _ => {}
    }
    let worker = state.acp_supervisor.native_handoff_store(id, sid).await;
    let native_store = match instance.terminal_keep_context_state(worker.as_ref()) {
        Ok(target) => target.resume_binding.and_then(|binding| binding.execution),
        Err(error) => {
            tracing::debug!(target: "acp.switch", session = %id, %error, "conversation not carried into terminal");
            None
        }
    };
    Ok(match native_store {
        Some(native_store) => TerminalPlan::Continues { native_store },
        None if unloaded => TerminalPlan::ResumesEarlier,
        None if instance.is_sandboxed() => TerminalPlan::StartsFresh(Sandboxed),
        None => TerminalPlan::StartsFresh(ConversationNotBound),
    })
}

impl TerminalPlan {
    /// What the check reports, and what a switch's `expected` is compared with.
    fn summary(&self) -> TerminalExpected {
        let (context, reason) = match self {
            TerminalPlan::Continues { .. } => (TerminalContext::Continues, None),
            TerminalPlan::ResumesEarlier => (
                TerminalContext::Continues,
                Some(TerminalSwitchReason::EarlierConversation),
            ),
            TerminalPlan::StartsFresh(reason) => (TerminalContext::StartsFresh, Some(*reason)),
            TerminalPlan::Blocked(reason) => (TerminalContext::Blocked, Some(*reason)),
            TerminalPlan::CommandDecides(_) => (
                TerminalContext::CommandDecides,
                Some(TerminalSwitchReason::CommandSelectsConversation),
            ),
        };
        TerminalExpected { context, reason }
    }
}

/// `GET /api/sessions/{id}/acp/terminal-check`: what a switch to Terminal view
/// would do with the conversation, read before the dialog opens. Advisory: the
/// switch decides again under its locks.
pub async fn acp_terminal_check(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if !instance.is_structured() {
        return terminal_refusal(TerminalSwitchReason::NotStructured, "");
    }
    let agent = pick_agent(&state, &instance, instance.agent_name.as_deref()).await;
    let plan = if instance.terminal_handoff.is_some() {
        TerminalPlan::Blocked(TerminalSwitchReason::HandoffPending)
    } else {
        let source_event_seq = match state.acp_event_store.highest_seq(&id) {
            Ok(seq) => seq,
            Err(error) => return switch_unavailable(&error, CHECK_UNAVAILABLE),
        };
        match terminal_plan(&state, &id, &instance, &agent, source_event_seq).await {
            Ok(plan) => plan,
            Err(error) => return switch_unavailable(&error, CHECK_UNAVAILABLE),
        }
    };
    let TerminalExpected { context, reason } = plan.summary();
    let container = if instance.is_sandboxed() {
        Some(if super::install::container_running(&id).await {
            ContainerState::Running
        } else {
            ContainerState::Stopped
        })
    } else {
        None
    };
    Json(TerminalCheckResponse {
        context,
        reason,
        agent,
        container,
    })
    .into_response()
}

fn matching_handoff<'a>(
    row: &'a mut Instance,
    profile: &str,
    profile_identity: (u64, u64),
    key: HandoffKey,
) -> anyhow::Result<&'a mut HandoffIntent> {
    anyhow::ensure!(
        row.lifecycle_generation == key.generation,
        crate::session::LifecycleReservationError::Superseded
    );
    let intent = row
        .terminal_handoff
        .as_mut()
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    anyhow::ensure!(
        intent.id == key.id
            && intent.generation == key.generation
            && intent.target_generation <= key.generation
            && intent.profile == profile
            && intent.profile_identity == profile_identity,
        crate::session::LifecycleReservationError::Superseded
    );
    Ok(intent)
}

async fn load_handoff_row(
    state: &Arc<AppState>,
    profile: &str,
    id: &str,
) -> anyhow::Result<(NativeHandoffStore, Instance)> {
    let load_state = state.clone();
    let load_profile = profile.to_owned();
    let load_id = id.to_owned();
    let (native, mut row) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut native = NativeHandoffStore::open(load_state, &load_profile, None)?;
        let mut row = native
            .load()?
            .into_iter()
            .find(|row| row.id == load_id)
            .ok_or(crate::session::SessionGone)?;
        row.source_profile = load_profile;
        if row
            .terminal_handoff
            .as_ref()
            .is_some_and(|intent| intent.stage != HandoffStage::RetirementPending)
        {
            native.set_status_id(load_id);
        }
        Ok((native, row))
    })
    .await??;
    if let Some(prior) = find_instance(state, id).await.filter(|prior| {
        prior.source_profile == profile && prior.lifecycle_generation <= row.lifecycle_generation
    }) {
        row.capture_poller.adopt_reload(
            &prior.capture_poller,
            prior.held(),
            Held::new(&row.tool, row.active_execution.as_ref()),
            Unserved::Leave,
        );
    }
    Ok((native, row))
}

fn handoff_key(row: &Instance) -> anyhow::Result<HandoffKey> {
    let intent = row
        .terminal_handoff
        .as_ref()
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    anyhow::ensure!(
        intent.generation == row.lifecycle_generation,
        crate::session::LifecycleReservationError::Superseded
    );
    Ok(HandoffKey {
        id: intent.id,
        generation: intent.generation,
    })
}

fn claim_handoff_in(
    mut owner: TerminalHandoff,
    expected: HandoffKey,
    epoch: &str,
    mut target: crate::acp::supervisor::RetirementTarget,
) -> anyhow::Result<TerminalHandoff> {
    use crate::session::{LifecycleOperation, LifecycleReservation, LifecycleReservationError};
    let profile = owner.store().storage().profile().to_owned();
    let identity = owner.store().storage().bound_profile_identity()?;
    let id = owner.session_id.clone();
    anyhow::ensure!(
        owner.driver.session_id() == id.as_str(),
        LifecycleReservationError::Superseded
    );
    let _title = crate::session::acquire_session_title_lock(&id)?;
    let _lifecycle = owner
        .store()
        .storage()
        .acquire_instance_lifecycle_lock(&id)?;
    let observation_storage = crate::session::Storage::open_reference(&profile)?;
    anyhow::ensure!(
        observation_storage.bound_profile_identity()? == identity,
        LifecycleReservationError::Superseded
    );
    let mut prepared_scope = None;
    let mut carry_approval = false;
    let claimed = owner.update_owned(|rows| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == id)
            .ok_or(crate::session::SessionGone)?;
        let intent = matching_handoff(row, &profile, identity, expected)?;
        intent.ensure_retirement_target(&id, &mut target)?;
        let can_settle_without_launch = match intent.stage {
            HandoffStage::RetirementPending | HandoffStage::TerminalCommitOwed => {
                intent.launch.is_none()
            }
            HandoffStage::TerminalLaunchOwed => intent
                .launch
                .as_ref()
                .is_some_and(|launch| launch.receipt.is_some()),
            HandoffStage::ProjectionCleanupOwed => true,
        };
        carry_approval =
            match crate::session::initial_launch::check(&id, expected.generation, Some(epoch)) {
                Ok(()) => true,
                Err(error)
                    if can_settle_without_launch
                        && matches!(
                            error.downcast_ref::<crate::session::initial_launch::Refused>(),
                            Some(crate::session::initial_launch::Refused::ChangedSetup)
                        ) =>
                {
                    // Fence the previous owner without carrying stale approval forward.
                    // Each stage still requires its own retirement or pane proof.
                    anyhow::ensure!(
                        row.lifecycle_reservation.is_none()
                            || row.lifecycle_reservation_is_owned(
                                LifecycleOperation::Launch,
                                expected.generation
                            ),
                        LifecycleReservationError::Superseded
                    );
                    false
                }
                Err(error) => return Err(error),
            };
        let generation = row
            .lifecycle_generation
            .checked_add(1)
            .ok_or(LifecycleReservationError::GenerationOverflow)?;
        row.lifecycle_generation = generation;
        row.lifecycle_reservation = Some(LifecycleReservation {
            op: LifecycleOperation::Launch,
            generation,
            at: crate::time::Timestamp::now(),
            owner: None,
        });
        row.rebase_acp_generation(&observation_storage)?;
        row.terminal_handoff
            .as_mut()
            .expect("validated handoff")
            .generation = generation;
        if target.lease.as_ref().is_some_and(|lease| {
            lease
                .retirement()
                .has_handoff_identity_scope(expected, target.identity, row)
        }) && row.terminal_handoff.as_ref().is_some_and(|intent| {
            intent.stage == HandoffStage::RetirementPending
                && intent.source_conversation.matches(row)
                && matches!((&intent.runner, target.identity),
                    (crate::session::purge_owners::RunnerCapture::Captured {
                        pid, generation, birth_fingerprint, ..
                    }, Some(actor)) if *pid == actor.pid && *generation == actor.generation
                        && *birth_fingerprint == actor.birth_fingerprint)
        }) {
            if let (Some(lease), Some(actor)) = (&target.lease, target.identity) {
                prepared_scope = Some(
                    lease.retirement().prepare_handoff_identity_scope(
                        row,
                        &observation_storage,
                        actor,
                        lease
                            .native_scope()
                            .map_err(|_| anyhow::anyhow!("native source unavailable"))?
                            .map(|scope| scope.context),
                    )?,
                );
            }
        }
        Ok(HandoffKey {
            id: expected.id,
            generation,
        })
    });
    if owner.key.is_some() {
        if let (Some(lease), Some(scope)) = (&target.lease, prepared_scope) {
            lease.retirement().record_handoff_identity_scope(scope);
        }
    }
    let claimed = claimed?;
    if carry_approval {
        crate::session::initial_launch::with_resume(&id, expected.generation, || {
            Ok(((), claimed.generation))
        })
        .map_err(|error| error.context(crate::session::SessionCommitApplied))?;
    }
    Ok(owner)
}

fn check_continuing_handoff(
    row: &Instance,
    context: &HandoffContext,
    policy: ResumeAttemptPolicy,
) -> anyhow::Result<()> {
    match context {
        HandoffContext::Keep { native_store } => {
            row.check_kept_terminal_resume(native_store, policy)
        }
        // A stopped Structured worker can leave an earlier Terminal conversation to resume.
        HandoffContext::Discard => row.check_resume_attempt(policy),
    }
}

/// The failed target can be the Structured worker's conversation or an earlier Terminal one.
fn has_failed_terminal_target(row: &Instance) -> bool {
    row.resume_probe_failed_sid
        .as_deref()
        .is_some_and(|failed| {
            row.acp_session_id.as_deref() == Some(failed)
                || row
                    .conversation_target()
                    .is_some_and(|(target, _, _)| target == failed)
        })
}

fn reserve_handoff_in(
    native: NativeHandoffStore,
    expected: &Instance,
    context: HandoffContext,
    (recorded, preserve_native_history): (Option<TerminalConversation>, bool),
    source_event_seq: u64,
    capture: HandoffReservationCapture,
    driver: Arc<crate::session::TerminalHandoffDriver>,
) -> anyhow::Result<TerminalHandoff> {
    use crate::session::{LifecycleOperation, LifecycleReservationError};
    anyhow::ensure!(
        driver.session_id() == expected.id.as_str(),
        LifecycleReservationError::Superseded
    );
    let mut owner = TerminalHandoff::new(native, expected.id.clone(), driver);
    let profile = owner.store().storage().profile().to_owned();
    let identity = owner.store().storage().bound_profile_identity()?;
    let HandoffReservationCapture {
        target,
        mut runner,
        may_fence_unborn,
        profile_identity,
    } = capture;
    anyhow::ensure!(
        identity == profile_identity,
        LifecycleReservationError::Superseded
    );
    runner.bind_retirement(&target)?;
    if let crate::session::purge_owners::RunnerCapture::Captured {
        generation,
        birth_fingerprint,
        prime,
        ..
    } = &runner
    {
        anyhow::ensure!(*generation != 0 && birth_fingerprint.is_some()
            && !matches!(prime, crate::acp::runner_lifecycle::PrimeOwnership::Unresolved),
            "original physical producer lacks complete birth/generation/Prime authority; no handoff reserved");
    }
    if target
        .lease
        .as_ref()
        .is_some_and(|lease| lease.was_cancelled_before_birth())
    {
        runner = runner.completed(&target)?;
    }
    let unborn_producer = match &runner {
        crate::session::purge_owners::RunnerCapture::Uncaptured {
            producer_epoch: Some(epoch),
            producer_id: Some(id),
            scopes,
            ..
        } => {
            anyhow::ensure!(
                may_fence_unborn && scopes.is_empty(),
                "original unborn producer has no bounded native birth fence"
            );
            Some((*epoch, *id))
        }
        _ => None,
    };
    let launch_required = expected.ensure_startable().is_ok();
    let revival = if launch_required {
        expected.capture_revival_target()
    } else {
        Ok(None)
    };
    let intent_id = uuid::Uuid::new_v4();
    let observation_storage = crate::session::Storage::open_reference(&profile)?;
    anyhow::ensure!(
        observation_storage.bound_profile_identity()? == identity,
        LifecycleReservationError::Superseded
    );
    let _title = crate::session::acquire_session_title_lock(&expected.id)?;
    let _lifecycle = owner
        .store()
        .storage()
        .acquire_instance_lifecycle_lock(&expected.id)?;
    crate::session::initial_launch::check(&expected.id, expected.lifecycle_generation, None)?;
    let mut prepared_scope = None;
    let reserved = owner.update_owned(|rows| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == expected.id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            row.terminal_handoff.is_none()
                && row.runtime == View::Structured
                && row.lifecycle_generation == expected.lifecycle_generation
                && row.acp_session_id == expected.acp_session_id
                && row.agent_name == expected.agent_name
                && row.terminal_rebind_pending == expected.terminal_rebind_pending
                && row.ensure_startable().is_ok() == launch_required
                && expected.conversation_state().matches(row),
            LifecycleReservationError::Superseded
        );
        match revival?.map(|target| target.state) {
            None | Some(crate::tmux::utils::PaneProbe::Dead) => {}
            Some(crate::tmux::utils::PaneProbe::Alive) => {
                return Err(crate::session::UnreceiptedTerminalPane.into());
            }
            Some(_) => {
                return Err(crate::session::LaunchIndeterminateCause::ObservationFailed.into());
            }
        }
        crate::session::config::enforce_sandbox(row.is_sandboxed())?;
        if launch_required
            && (matches!(&context, HandoffContext::Keep { .. })
                || recorded == Some(TerminalConversation::Continue))
        {
            check_continuing_handoff(row, &context, ResumeAttemptPolicy::ExplicitTerminalHandoff)?;
        }
        let source_generation = row.lifecycle_generation;
        let generation = row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )?;
        row.rebase_acp_generation(&observation_storage)?;
        let unborn_fence = unborn_producer.map(|(producer_epoch, producer_id)| {
            crate::session::TerminalHandoffUnbornFence {
                producer_epoch,
                producer_id,
                source_generation,
                fence_generation: generation,
            }
        });
        let terminal = recorded.map(|outcome| match outcome {
            TerminalConversation::Fresh => fresh_terminal_target(row.conversation_state()),
            TerminalConversation::Continue => row.conversation_state(),
        });
        let outcome = crate::session::TerminalHandoffOutcome::of(&context, terminal.as_ref());
        row.terminal_handoff = Some(Box::new(HandoffIntent {
            id: intent_id,
            profile,
            profile_identity: identity,
            generation,
            target_generation: generation,
            stage: HandoffStage::RetirementPending,
            context,
            source_acp_session_id: row.acp_session_id.clone(),
            source_event_seq,
            final_event_seq: None,
            source_conversation: row.conversation_state(),
            runner,
            unborn_fence,
            terminal,
            outcome,
            preserve_native_history: recorded == Some(TerminalConversation::Fresh)
                && (preserve_native_history || has_failed_terminal_target(row)),
            launch_required,
            launch_started: false,
            selector_ended: false,
            launch: None,
        }));
        if let (Some(lease), Some(identity)) = (&target.lease, target.identity) {
            prepared_scope = Some(
                lease.retirement().prepare_handoff_identity_scope(
                    row,
                    &observation_storage,
                    identity,
                    lease
                        .native_scope()
                        .map_err(|_| anyhow::anyhow!("native source unavailable"))?
                        .map(|scope| scope.context),
                )?,
            );
        }
        Ok(HandoffKey {
            id: intent_id,
            generation,
        })
    });
    if owner.key.is_some() {
        if let (Some(lease), Some(scope)) = (&target.lease, prepared_scope) {
            lease.retirement().record_handoff_identity_scope(scope);
        }
    }
    let reserved = reserved.and_then(|key| {
        crate::session::initial_launch::with_resume(
            &expected.id,
            expected.lifecycle_generation,
            || Ok(((), key.generation)),
        )
        .map_err(|error| error.context(crate::session::SessionCommitApplied))
    });
    match reserved {
        Ok(()) => Ok(owner),
        Err(error) if owner.key.is_some() => Err(error.context(HandoffReserved)),
        Err(error) => Err(error),
    }
}

/// A reservation failure after the handoff landed on disk, so the switch is in flight.
#[derive(Debug)]
struct HandoffReserved;

impl std::fmt::Display for HandoffReserved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("terminal handoff reserved")
    }
}

/// A chosen fresh start keeps the row and resumes nothing, like `set-session-id SESSION ""`.
fn fresh_terminal_target(
    mut state: crate::session::ConversationState,
) -> crate::session::ConversationState {
    state.intent = ResumeIntent::Cleared;
    state.resume_binding = None;
    state
}

fn checkpoint_handoff_binding_in(
    native: &NativeHandoffStore,
    state: &Arc<AppState>,
    session_id: &str,
    key: HandoffKey,
    target: &crate::acp::supervisor::RetirementTarget,
) -> anyhow::Result<()> {
    use crate::session::{LifecycleOperation, LifecycleReservationError};
    let mut row = native
        .load()?
        .into_iter()
        .find(|row| row.id == session_id)
        .ok_or(crate::session::SessionGone)?;
    let intent = matching_handoff(
        &mut row,
        native.storage().profile(),
        native.storage().bound_profile_identity()?,
        key,
    )?
    .clone();
    anyhow::ensure!(
        matches!(
            intent.stage,
            HandoffStage::RetirementPending | HandoffStage::TerminalCommitOwed
        ) && row.is_structured()
            && row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, key.generation)
            && intent.source_conversation.matches_checkpoint(&row),
        LifecycleReservationError::Superseded
    );
    if let Some(lease) = &target.lease {
        // A handoff reuses its captured original checkpoint, never an ambient replacement.
        anyhow::ensure!(
            lease.retirement().establishment_projection().is_none()
                || lease.retirement().binding_checkpoint().is_some(),
            crate::acp::establishment::EstablishmentRefusal::Unconfirmed
        );
    }
    let retirement = crate::server::acp_events::BindingRetirement::prepare_captured(
        state,
        target.clone(),
        &row,
        native.storage(),
    )?;
    retirement.commit_under_native_lock(native)
}

fn record_retired_handoff_in(
    native: &crate::server::session_store::NativeSessionStore,
    session_id: &str,
    key: HandoffKey,
    completed_runner: crate::session::purge_owners::RunnerCapture,
    final_event_seq: u64,
) -> anyhow::Result<()> {
    use crate::session::{
        LifecycleOperation, LifecycleReservationError, TerminalHandoffContext, TerminalHandoffStage,
    };
    let profile = native.storage().profile();
    let profile_identity = native.storage().bound_profile_identity()?;
    let mut target_error = None;
    (native as &dyn SessionStore).update(|rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == session_id)
            .ok_or(crate::session::SessionGone)?;
        let intent = matching_handoff(row, profile, profile_identity, key)?.clone();
        anyhow::ensure!(
            intent.stage == TerminalHandoffStage::RetirementPending
                && row.runtime == View::Structured
                && row.tool == intent.source_conversation.tool
                && row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, key.generation)
                && intent.source_conversation.matches_checkpoint(row),
            LifecycleReservationError::Superseded
        );
        let terminal = match &intent.context {
            TerminalHandoffContext::Keep { native_store } => {
                match row.terminal_keep_context_state(Some(native_store)) {
                    Ok(terminal) => Some(terminal),
                    Err(error) => {
                        target_error = Some(error);
                        None
                    }
                }
            }
            TerminalHandoffContext::Discard => {
                let chosen_fresh = intent
                    .terminal
                    .as_ref()
                    .is_some_and(|target| target.intent == ResumeIntent::Cleared);
                if row.terminal_rebind_pending {
                    row.rebind_for_terminal_launch()?;
                }
                // Rebuild the recorded choice from the retired row.
                let terminal = row.conversation_state();
                Some(if chosen_fresh || !row.declaration_resumes() {
                    fresh_terminal_target(terminal)
                } else {
                    terminal
                })
            }
        };
        intent.ensure_original_stopped(session_id)?;
        row.status = Status::Stopped;
        let source = row.conversation_state();
        let source_acp_session_id = row.acp_session_id.clone();
        let intent = row.terminal_handoff.as_mut().expect("validated handoff");
        intent.source_conversation = source;
        intent.source_acp_session_id = source_acp_session_id;
        intent.runner = completed_runner;
        intent.set_terminal(terminal);
        intent.final_event_seq = Some(final_event_seq);
        intent.stage = TerminalHandoffStage::TerminalCommitOwed;
        Ok(())
    })?;
    if let Some(error) = target_error {
        return Err(
            error.context("original retirement is durable, but its native target needs recovery")
        );
    }
    Ok(())
}

fn commit_terminal_in(
    native: &crate::server::session_store::NativeSessionStore,
    session_id: &str,
    key: HandoffKey,
) -> anyhow::Result<()> {
    use crate::session::{LifecycleOperation, LifecycleReservationError, TerminalHandoffStage};
    let profile = native.storage().profile();
    let profile_identity = native.storage().bound_profile_identity()?;
    (native as &dyn SessionStore).update(|rows, _| {
        let row = rows.iter_mut().find(|row| row.id == session_id)
            .ok_or(crate::session::SessionGone)?;
        let intent = matching_handoff(row, profile, profile_identity, key)?.clone();
        anyhow::ensure!(intent.stage == TerminalHandoffStage::TerminalCommitOwed
            && row.runtime == View::Structured
            && row.acp_session_id == intent.source_acp_session_id
            && intent.source_conversation.matches(row)
            && row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, key.generation),
            LifecycleReservationError::Superseded);
        let terminal = match intent.terminal {
            Some(terminal) => terminal,
            None => match &intent.context {
                crate::session::TerminalHandoffContext::Keep { native_store } =>
                    row.terminal_keep_context_state(Some(native_store)).map_err(|error|
                        error.context("kept target is unavailable; restore its native store or explicitly choose a target with aoe session set-session-id"))?,
                crate::session::TerminalHandoffContext::Discard => row.conversation_state(),
            },
        };
        row.adopt_conversation_state(terminal);
        row.runtime = View::Terminal;
        row.acp_session_id = None;
        row.acp_establishment = None;
        row.import_pending = None;
        row.fork_pending = None;
        row.acp_load_session_capable = None;
        row.status = Status::Stopped;
        row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, key.generation);
        let intent = row.terminal_handoff.as_mut().expect("validated handoff");
        intent.stage = if intent.launch_required {
            TerminalHandoffStage::TerminalLaunchOwed
        } else {
            TerminalHandoffStage::ProjectionCleanupOwed
        };
        Ok(())
    })
}

/// A prepared payload is not a birth receipt. The existing no-launch transition is
/// only for a still-blocked row; it neither adopts a pane nor attests a missing birth.
fn ensure_handoff_launch_receipt(row: &Instance, key: HandoffKey) -> anyhow::Result<()> {
    let intent = row
        .terminal_handoff
        .as_ref()
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    anyhow::ensure!(
        row.runtime == View::Terminal
            && row.lifecycle_generation == key.generation
            && intent.id == key.id
            && intent.generation == key.generation
            && intent.target_generation <= key.generation,
        crate::session::LifecycleReservationError::Superseded
    );
    if intent.selector_ended && intent.launch.is_none() {
        return Ok(());
    }
    if !intent.launch_required && !intent.launch_started && intent.launch.is_none() {
        anyhow::ensure!(
            row.ensure_startable().is_err(),
            crate::session::LaunchIndeterminateCause::OwnershipUnproven
        );
        return Ok(());
    }
    let launch = intent
        .launch
        .as_ref()
        .ok_or(crate::session::LaunchIndeterminateCause::OwnershipUnproven)?;
    anyhow::ensure!(
        launch.receipt.is_some()
            && launch.generation >= intent.target_generation
            && launch.generation <= key.generation,
        crate::session::LaunchIndeterminateCause::OwnershipUnproven
    );
    Ok(())
}
/// A session id whose next handoff removal runs this hook before canonical adoption.
#[cfg(test)]
type RemovalAdoptionHook = (String, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static BEFORE_REMOVAL_ADOPTION: std::sync::Mutex<Option<RemovalAdoptionHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn arm_removal_adoption_hook(session_id: &str) {
    let mut armed = BEFORE_REMOVAL_ADOPTION.lock().unwrap();
    if armed.as_ref().is_some_and(|(id, _)| id == session_id) {
        let (_, hook) = armed.take().unwrap();
        crate::server::session_store::before_next_adoption_for_test(hook);
    }
}

fn finish_handoff_in(
    native: &crate::server::session_store::NativeSessionStore,
    session_id: &str,
    key: HandoffKey,
) -> anyhow::Result<()> {
    #[cfg(test)]
    arm_removal_adoption_hook(session_id);
    use crate::session::{LifecycleOperation, LifecycleReservationError, TerminalHandoffStage};
    let profile = native.storage().profile();
    let profile_identity = native.storage().bound_profile_identity()?;
    let result = (native as &dyn SessionStore).update(|rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == session_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            row.runtime == View::Terminal,
            LifecycleReservationError::Superseded
        );
        ensure_handoff_launch_receipt(row, key)?;
        let intent = matching_handoff(row, profile, profile_identity, key)?;
        anyhow::ensure!(
            intent.stage == TerminalHandoffStage::ProjectionCleanupOwed,
            LifecycleReservationError::Superseded
        );
        row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, key.generation);
        row.terminal_handoff = None;
        Ok(())
    });
    if result.is_ok()
        || result
            .as_ref()
            .is_err_and(|error| error.is::<crate::session::SessionCommitApplied>())
    {
        handoff_backoff::clear(key.id);
    }
    result
}

/// An empty body keeps the pre-check behaviour: no `conversation` choice, no `expected` plan.
fn terminal_switch_request(body: &[u8]) -> Result<TerminalSwitchRequest, Response> {
    if body.is_empty() {
        return Ok(TerminalSwitchRequest::default());
    }
    serde_json::from_slice::<TerminalSwitchRequest>(body).map_err(|_| {
            crate::server::api::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "Expected no body, or a JSON body like {\"conversation\": \"continue\"} or {\"conversation\": \"fresh\"}",
            )
        })
}

pub async fn acp_disable(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let request = match terminal_switch_request(&body) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let work = state.runtime.work.clone();
    match work
        .run("server.acp_disable", async move {
            terminal_handoff_request(state, id, request).await
        })
        .await
    {
        Ok(response) => response,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn terminal_handoff_request(
    state: Arc<AppState>,
    id: String,
    request: TerminalSwitchRequest,
) -> Response {
    let TerminalSwitchRequest {
        conversation,
        expected,
        preserve_native_history,
    } = request;
    let preserve_native_history =
        conversation == Some(TerminalConversation::Fresh) && preserve_native_history;
    if let Some(response) = read_only_block(&state) {
        return response;
    }
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let driver = match crate::session::try_acquire_terminal_handoff_driver(&id) {
        Ok(Some(driver)) => Arc::new(driver),
        Ok(None) => {
            return handoff_unavailable(&anyhow::anyhow!("terminal handoff driver is active"))
        }
        Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
    };
    let mut exclusion = match HandoffExclusion::acquire(&state, &id).await {
        Ok(exclusion) => exclusion,
        Err(error) if error.is::<crate::session::SessionGone>() => return session_not_found(),
        Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
    };
    let Some(cached) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let profile = cached.source_profile.clone();
    let source_event_seq = state.acp_event_store.highest_seq(&id);
    let (native, durable) = match load_handoff_row(&state, &profile, &id).await {
        Ok(loaded) => loaded,
        Err(error) if error.is::<crate::session::SessionGone>() => return session_not_found(),
        Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
    };
    let Some(cached) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    if cached.source_profile != profile {
        return terminal_refusal(TerminalSwitchReason::SessionChanged, "");
    }
    if durable.runtime == View::Terminal && durable.terminal_handoff.is_none() {
        drop(exclusion);
        return view_response(&state, id, View::Terminal).await;
    }
    let source_event_seq = match source_event_seq {
        Ok(seq) => seq,
        Err(error) if durable.terminal_handoff.is_some() => return handoff_unavailable(&error),
        Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
    };
    let (key, owner) = if let Some(pending) = durable.terminal_handoff.as_ref() {
        // The pending switch's retirement may already be durable, so a different choice is refused, not adopted.
        // A command that picks its own conversation refuses any choice, as before reservation.
        if conversation.is_some() && durable.command_session_selector().is_some() {
            return terminal_refusal(TerminalSwitchReason::CommandSelectsConversation, "");
        }
        let outcome = handoff_outcome(pending.outcome);
        if preserve_native_history && !pending.preserve_native_history {
            return crate::server::api::text_error_with_code_header(
                crate::daemon::ApiErrorCode::TerminalSwitchRefused(
                    TerminalSwitchReason::HandoffPending,
                ),
                "A switch that did not opt to preserve native history is already finishing",
            );
        }
        if !pending_handoff_honours(outcome, conversation) {
            let in_flight = match outcome {
                TerminalConversation::Continue => "keeps the conversation",
                TerminalConversation::Fresh => "starts a new conversation",
            };
            return crate::server::api::text_error_with_code_header(
                crate::daemon::ApiErrorCode::TerminalSwitchRefused(
                    TerminalSwitchReason::HandoffPending,
                ),
                format!("A switch that {in_flight} is already finishing; it completes on its own"),
            );
        }
        // Nothing has stopped yet; recovery then drops the switch.
        if pending.stage == HandoffStage::RetirementPending
            && pending.unborn_fence.is_none()
            && state.acp_supervisor.has_unstopped_worker(&id)
        {
            if let Some(refused) = crate::server::api::refuse_host_launch(durable.is_sandboxed()) {
                return refused;
            }
        }
        let key = match handoff_key(&durable) {
            Ok(key) => key,
            Err(error) => return handoff_unavailable(&error),
        };
        (key, None)
    } else {
        if let Some(refused) = crate::server::api::refuse_host_launch(durable.is_sandboxed()) {
            return refused;
        }
        if cached.is_structured()
            && (cached.runtime != durable.runtime
                || cached.acp_session_id != durable.acp_session_id
                || !cached.conversation_state().matches(&durable))
        {
            return terminal_refusal(TerminalSwitchReason::SessionChanged, "");
        }
        let instance = adopt_persisted_structured_instance(cached, durable, &profile);
        let agent = pick_agent(&state, &instance, instance.agent_name.as_deref()).await;
        let plan = match terminal_plan(&state, &id, &instance, &agent, source_event_seq).await {
            Ok(plan) => plan,
            Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
        };
        if expected.is_some_and(|expected| expected != plan.summary()) {
            return terminal_refusal(TerminalSwitchReason::PlanChanged, &agent);
        }
        // `fresh` over a conversation the plan keeps would discard what a stopped sandbox holds.
        if conversation == Some(TerminalConversation::Fresh)
            && !matches!(plan, TerminalPlan::Blocked(_))
            && sandbox_stopped(&id, &instance).await
        {
            return terminal_refusal(TerminalSwitchReason::Sandboxed, &agent);
        }
        let recorded = recorded_outcome(&plan, conversation);
        let attest_after_container = matches!(plan, TerminalPlan::ResumesEarlier)
            && conversation != Some(TerminalConversation::Fresh);
        let context = match handoff_context(plan, conversation) {
            Ok(context) => context,
            Err(reason) => return terminal_refusal(reason, &agent),
        };
        // Leave live panes untouched; reservation checks whether the switch can proceed.
        let adopts_live_pane = {
            let instance = instance.clone();
            tokio::task::spawn_blocking(move || {
                instance
                    .tmux_session()
                    .is_ok_and(|session| session.exists_live() && !session.is_pane_dead())
            })
            .await
            .unwrap_or(false)
        };
        if instance.is_sandboxed() && instance.ensure_startable().is_ok() && !adopts_live_pane {
            // Check before running sandbox preparation; reservation rechecks under native
            // lifecycle exclusion after it.
            let launching = instance.clone();
            let epoch = state.runtime.epoch().to_owned();
            let mut launching = match tokio::task::spawn_blocking(move || {
                let mut launching = launching;
                crate::server::session_spawn::bind_initial_plugins_for_launch(
                    &mut launching,
                    &epoch,
                )?;
                Ok::<_, anyhow::Error>(launching)
            })
            .await
            {
                Ok(Ok(launching)) => launching,
                Ok(Err(error)) => return handoff_unavailable(&error),
                Err(error) => return switch_unavailable(&error.into(), SWITCH_UNAVAILABLE),
            };
            // Bring the container up while the Session is still in Structured view, so a
            // failure refuses the switch. A row that owes no launch has no container to start.
            // The launch exclusion replaces the handoff's.
            // The Terminal launch runs after retirement, and the login gate counts only what
            // that launch forwards.
            launching.runtime = View::Terminal;
            launching.terminal_destination_preflight = true;
            if launching.terminal_rebind_pending {
                // Admit the destination tool, which retirement would otherwise set later.
                if let Err(error) = launching.rebind_for_terminal_launch() {
                    return (StatusCode::CONFLICT, format!("{error:#}")).into_response();
                }
            }
            drop(exclusion);
            let launch = match crate::server::acp_sandbox::LaunchExclusion::acquire(
                state.clone(),
                &id,
                true,
            )
            .await
            {
                Ok(launch) => launch,
                Err(error) if error.is::<crate::session::SessionGone>() => {
                    return session_not_found()
                }
                Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
            };
            let (store, launch) = match launch_store_for(&state, &launching, launch).await {
                Ok(opened) => opened,
                Err(response) => return response,
            };
            let attesting = attest_after_container.then(|| launching.clone());
            match crate::server::acp_sandbox::ensure_container_for_session(store, launching, launch)
                .await
            {
                Ok((info, launch)) => {
                    // Under the launch exclusion, against the workdir the build pinned.
                    let attested = match attesting {
                        Some(mut launching) => {
                            launching.sandbox_info = info;
                            tokio::task::spawn_blocking(move || {
                                launching.terminal_resume_attested()
                            })
                            .await
                            .unwrap_or(false)
                        }
                        None => true,
                    };
                    drop(launch);
                    if !attested {
                        return terminal_refusal(TerminalSwitchReason::ResumeUnverifiable, &agent);
                    }
                }
                Err(error) if error.is::<crate::session::DestinationContainerDeferred>() => {}
                Err(error) => return sandbox_preflight_refusal(&error),
            }
            exclusion = match HandoffExclusion::acquire(&state, &id).await {
                Ok(exclusion) => exclusion,
                Err(error) if error.is::<crate::session::SessionGone>() => {
                    return session_not_found()
                }
                Err(error) => return switch_unavailable(&error, SWITCH_UNAVAILABLE),
            };
        }
        let capture = match capture_handoff_reservation(&state, &native, &instance).await {
            Ok(capture) => capture,
            Err(error) => return handoff_unavailable(&error),
        };
        let reserve_driver = driver.clone();
        let reserved = tokio::task::spawn_blocking(move || {
            reserve_handoff_in(
                native,
                &instance,
                context,
                (recorded, preserve_native_history),
                source_event_seq,
                capture,
                reserve_driver,
            )
        })
        .await;
        let owner = match reserved {
            Ok(Ok(owner)) => owner,
            Ok(Err(error))
                if error.is::<HandoffReserved>()
                    || error.is::<crate::session::initial_launch::Refused>() =>
            {
                return handoff_unavailable(&error)
            }
            Ok(Err(error)) if error.is::<crate::session::config::SandboxRequired>() => {
                return crate::server::api::sandbox_policy_response(&error);
            }
            Ok(Err(error)) if error.is::<crate::session::UnreceiptedTerminalPane>() => {
                return (StatusCode::CONFLICT, error.to_string()).into_response()
            }
            Ok(Err(error)) if error.is::<crate::session::LifecycleReservationError>() => {
                return (StatusCode::CONFLICT, format!("{error:#}")).into_response()
            }
            Ok(Err(error)) => {
                if let Some(refusal) = error.downcast_ref::<ManagedResumeRefused>() {
                    return handoff_resume_refusal(refusal);
                }
                return switch_unavailable(&error, SWITCH_UNAVAILABLE);
            }
            Err(error) => return handoff_unavailable(&anyhow::Error::new(error)),
        };
        let key = owner.key.expect("landed reservation");
        (key, Some(owner))
    };
    let target = HandoffTarget {
        id: id.clone(),
        profile,
        intent_id: key.id,
    };
    match drive_terminal_handoff(
        state.clone(),
        target.clone(),
        Some(exclusion),
        owner,
        driver.clone(),
        true,
        ResumeAttemptPolicy::ExplicitTerminalHandoff,
    )
    .await
    {
        Ok(()) => {
            tracing::info!(target: "acp.switch", session = %id, to = "terminal", "view switched");
            view_response(&state, id, View::Terminal).await
        }
        Err(error) if error.is::<crate::session::config::SandboxRequired>() => {
            crate::server::api::sandbox_policy_response(&error)
        }
        Err(error) if error.is::<crate::session::initial_launch::Refused>() => {
            if let Err(cleanup) = discard_failed_handoff(state, target, driver, &error).await {
                tracing::warn!(target: "acp.switch", session = %id, %cleanup,
                    "could not settle a refused first-start handoff");
            }
            handoff_unavailable(&error)
        }
        Err(error) => {
            if let Some(refusal) = error.downcast_ref::<ManagedResumeRefused>() {
                return handoff_resume_refusal(refusal);
            }
            match error.downcast_ref::<CommandSelectorEnded>() {
                Some(ended) => crate::server::api::text_error_with_code_header(
                    crate::daemon::ApiErrorCode::TerminalSwitchRefused(
                        TerminalSwitchReason::CommandSelectorConflict,
                    ),
                    ended.to_string(),
                ),
                None => handoff_unavailable(&error),
            }
        }
    }
}

#[derive(Clone)]
struct HandoffTarget {
    id: String,
    profile: String,
    intent_id: uuid::Uuid,
}

#[cfg(test)]
static HANDOFF_REGISTRY_WAIT_OBSERVED: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

async fn observe_handoff_registry<T>(
    id: &str,
    mut capture: impl FnMut() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    // Only observation may repeat; callers enter title/lifecycle locks after this wait.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match capture() {
            Err(error)
                if error.is::<crate::process::worker_registry::RegistryBusy>()
                    || error
                        .downcast_ref::<crate::acp::supervisor::SupervisorError>()
                        .is_some_and(|error| error.is_registry_busy()) =>
            {
                #[cfg(test)]
                if let Some(entered) = HANDOFF_REGISTRY_WAIT_OBSERVED.lock().unwrap().take() {
                    _ = entered.send(());
                }
                drop(crate::process::worker_registry::registry_lock_until(id, deadline).await?);
            }
            result => return result,
        }
    }
}

async fn capture_handoff_retirement(
    state: &AppState,
    id: &str,
) -> anyhow::Result<crate::acp::supervisor::RetirementTarget> {
    observe_handoff_registry(id, || {
        state
            .acp_supervisor
            .capture_retirement(id)
            .map_err(Into::into)
    })
    .await
}

async fn capture_handoff_reservation(
    state: &AppState,
    native: &NativeHandoffStore,
    expected: &Instance,
) -> anyhow::Result<HandoffReservationCapture> {
    let profile_identity = native.storage().bound_profile_identity()?;
    // A stale first-start approval refuses before anything is retired. The reservation
    // revalidates it under the lifecycle lock; the Daemon epoch cannot change meanwhile.
    let (id, generation, epoch) = (
        expected.id.clone(),
        expected.lifecycle_generation,
        state.runtime.epoch().to_owned(),
    );
    tokio::task::spawn_blocking(move || {
        crate::session::initial_launch::check(&id, generation, Some(&epoch))
    })
    .await??;
    let mut captured = None;
    observe_handoff_registry(&expected.id, || {
        if captured.is_none() {
            captured = Some(state.acp_supervisor.capture_handoff_retirement(
                &expected.id,
                native.storage().profile(),
                profile_identity,
                expected.lifecycle_generation,
            )?);
        }
        // A contended registry may delay the runner observation, not replace its producer.
        let runner = crate::session::purge_owners::capture_runner_checked(&expected.id)?;
        let (target, may_fence_unborn) = captured.take().expect("qualified producer");
        Ok(HandoffReservationCapture {
            target,
            runner,
            may_fence_unborn,
            profile_identity,
        })
    })
    .await
}

fn drive_terminal_handoff(
    state: Arc<AppState>,
    target: HandoffTarget,
    mut exclusion: Option<HandoffExclusion>,
    mut owner: Option<TerminalHandoff>,
    driver: Arc<crate::session::TerminalHandoffDriver>,
    allow_retry: bool,
    policy: ResumeAttemptPolicy,
) -> impl std::future::Future<Output = anyhow::Result<()>> + Send {
    // Keep staged handoff state off the tracked-task admission stack.
    Box::pin(async move {
        let HandoffTarget {
            id,
            profile,
            intent_id,
        } = target;
        anyhow::ensure!(
            driver.session_id() == id.as_str(),
            crate::session::LifecycleReservationError::Superseded
        );
        let mut claimed = owner.is_some();
        loop {
            if exclusion.is_none() {
                exclusion = Some(HandoffExclusion::acquire(&state, &id).await?);
            }
            let (native, mut row) = load_handoff_row(&state, &profile, &id).await?;
            if row.terminal_handoff.is_none() {
                handoff_backoff::clear(intent_id);
                anyhow::ensure!(
                    row.runtime == View::Terminal,
                    crate::session::LifecycleReservationError::Superseded
                );
                return Ok(());
            }
            let key = handoff_key(&row)?;
            let identity = native.storage().bound_profile_identity()?;
            let intent = matching_handoff(&mut row, &profile, identity, key)?.clone();
            anyhow::ensure!(
                intent.id == intent_id,
                crate::session::LifecycleReservationError::Superseded
            );
            match intent.stage {
                _ if !claimed => {
                    let claim_target = capture_handoff_retirement(&state, &id).await?;
                    // An archived or trashed row refuses the launch for good, and a claim bumps
                    // the lifecycle generation, so end the attempt before it claims anything.
                    match intent.stage {
                        HandoffStage::TerminalLaunchOwed => row.ensure_startable()?,
                        // Once a stop or durable birth fence has begun, finish the retirement.
                        HandoffStage::RetirementPending
                            if intent.unborn_fence.is_none()
                                && state.acp_supervisor.has_unstopped_worker(&id) =>
                        {
                            crate::session::config::enforce_sandbox(row.is_sandboxed())?
                        }
                        _ => {}
                    }
                    let unclaimed = TerminalHandoff::new(native, id.clone(), driver.clone());
                    let epoch = state.runtime.epoch().to_owned();
                    owner = Some(
                        tokio::task::spawn_blocking(move || {
                            claim_handoff_in(unclaimed, key, &epoch, claim_target)
                        })
                        .await??,
                    );
                    claimed = true;
                }
                HandoffStage::RetirementPending => {
                    let mut held = owner.take().expect("claimed handoff");
                    anyhow::ensure!(
                        held.key == Some(key),
                        crate::session::LifecycleReservationError::Superseded
                    );
                    let mut target = capture_handoff_retirement(&state, &id).await?;
                    // New switches arrive claimed. Recheck after the registry wait, before stop.
                    if intent.unborn_fence.is_none()
                        && state.acp_supervisor.has_unstopped_worker(&id)
                    {
                        crate::session::config::enforce_sandbox(row.is_sandboxed())?;
                        if intent.launch_required
                            && handoff_outcome(intent.outcome) == TerminalConversation::Continue
                        {
                            let (latest_store, mut latest) =
                                load_handoff_row(&state, &profile, &id).await?;
                            let pending = matching_handoff(&mut latest, &profile, identity, key)?;
                            anyhow::ensure!(
                                pending.stage == HandoffStage::RetirementPending,
                                crate::session::LifecycleReservationError::Superseded,
                            );
                            if let Err(error) =
                                check_continuing_handoff(&latest, &intent.context, policy)
                            {
                                if let Some(refusal) = error.downcast_ref::<ManagedResumeRefused>()
                                {
                                    let state = state.clone();
                                    let id = id.clone();
                                    let refusal = HandoffPolicyRefusal::ManagedResume(refusal.0);
                                    tokio::task::spawn_blocking(move || {
                                        discard_superseded_handoff_in(
                                            &state,
                                            latest_store,
                                            &id,
                                            intent_id,
                                            Some(refusal),
                                            false,
                                        )
                                    })
                                    .await??;
                                }
                                return Err(error);
                            }
                        }
                    }
                    intent.ensure_retirement_target(&id, &mut target)?;
                    let deadline = std::time::Duration::from_secs(5);
                    // Continue and failed-resume recovery both retain native history.
                    if handoff_outcome(intent.outcome) == TerminalConversation::Fresh
                        && !intent.preserve_native_history
                    {
                        state
                            .acp_supervisor
                            .shutdown_captured_and_delete_and_wait(&id, &target, deadline)
                            .await?;
                    } else {
                        state
                            .acp_supervisor
                            .shutdown_captured_and_wait(&id, &target, deadline)
                            .await?;
                    }
                    let completed = intent.completed_runner(&id, &target)?;
                    if intent.unborn_fence.is_some() && target.lease.is_none() {
                        intent.ensure_original_stopped(&id)?;
                        let already = state
                            .acp_event_store
                            .handoff_stopped_after(&id, intent.source_event_seq)?;
                        state
                            .acp_supervisor
                            .complete_unowned_fenced_handoff(&id, already)
                            .await?;
                    }
                    let final_seq = state.acp_event_store.highest_seq(&id)?;
                    held.native
                        .as_mut()
                        .expect("owned store")
                        .set_status_id(id.clone());
                    let save_id = id.clone();
                    let save_state = state.clone();
                    let retired_target = target.clone();
                    owner = Some(
                        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                            let _title = crate::session::acquire_session_title_lock(&save_id)?;
                            let _lifecycle = held
                                .store()
                                .storage()
                                .acquire_instance_lifecycle_lock(&save_id)?;
                            checkpoint_handoff_binding_in(
                                held.store(),
                                &save_state,
                                &save_id,
                                key,
                                &retired_target,
                            )?;
                            record_retired_handoff_in(
                                held.store(),
                                &save_id,
                                key,
                                completed,
                                final_seq,
                            )?;
                            Ok(held)
                        })
                        .await??,
                    );
                    state.acp_supervisor.acknowledge_retirement(&target)?;
                }
                HandoffStage::TerminalCommitOwed => {
                    let held = owner.take().expect("claimed handoff");
                    anyhow::ensure!(
                        held.key == Some(key),
                        crate::session::LifecycleReservationError::Superseded
                    );
                    let mut target = capture_handoff_retirement(&state, &id).await?;
                    intent.ensure_retirement_target(&id, &mut target)?;
                    intent.ensure_original_stopped(&id)?;
                    let save_id = id.clone();
                    let save_state = state.clone();
                    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                        let _title = crate::session::acquire_session_title_lock(&save_id)?;
                        let _lifecycle = held
                            .store()
                            .storage()
                            .acquire_instance_lifecycle_lock(&save_id)?;
                        checkpoint_handoff_binding_in(
                            held.store(),
                            &save_state,
                            &save_id,
                            key,
                            &target,
                        )?;
                        save_state.acp_supervisor.acknowledge_retirement(&target)?;
                        commit_terminal_in(held.store(), &save_id, key)
                    })
                    .await??;
                }
                HandoffStage::TerminalLaunchOwed => {
                    drop(owner.take());
                    drop(exclusion.take());
                    let launch_state = state.clone();
                    let launch_id = id.clone();
                    let launch_driver = driver.clone();
                    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                        let mut held =
                            TerminalHandoff::new(native, launch_id.clone(), launch_driver);
                        use crate::session::initial_launch::{self, Refused};
                        let epoch = launch_state.runtime.epoch();
                        let receipted = intent
                            .launch
                            .as_ref()
                            .is_some_and(|launch| launch.receipt.is_some());
                        let stale =
                            match initial_launch::check(&launch_id, key.generation, Some(epoch)) {
                                Ok(()) => None,
                                Err(error)
                                    if receipted
                                        && matches!(
                                            error.downcast_ref::<Refused>(),
                                            Some(Refused::ChangedSetup)
                                        ) =>
                                {
                                    Some(error)
                                }
                                Err(error) => return Err(error),
                            };
                        // A selector conflict cannot dispose of a receipted pane. Let the native
                        // path adopt an exact live birth, or settle a stale approval as Stopped.
                        use crate::tmux::utils::PaneProbe;
                        let ended =
                            if command_selector_conflicts(&row, false) {
                                let _lifecycle = held
                                    .store()
                                    .storage()
                                    .acquire_instance_lifecycle_lock(&launch_id)?;
                                match row.capture_revival_target()?.map(|target| target.state) {
                                    None | Some(PaneProbe::Dead | PaneProbe::Missing) => {
                                        if let Some(error) = stale {
                                            return Err(error);
                                        }
                                        true
                                    }
                                    Some(PaneProbe::Alive) => false,
                                    Some(PaneProbe::Unknown) => return Err(
                                        crate::session::LaunchIndeterminateCause::ObservationFailed
                                            .into(),
                                    ),
                                }
                            } else {
                                false
                            };
                        let result = if ended {
                            Ok(())
                        } else {
                            row.start_terminal_handoff_in(
                                held.store(),
                                key,
                                &held.driver,
                                allow_retry,
                                policy,
                                epoch,
                            )
                        };
                        let attempt = HandoffKey {
                            id: key.id,
                            generation: row.lifecycle_generation,
                        };
                        if held.owns_on_disk(attempt) {
                            held.key = Some(attempt);
                        }
                        result?;
                        let _exclusion = tokio::runtime::Handle::current()
                            .block_on(HandoffExclusion::acquire(&launch_state, &launch_id))?;
                        let _title = crate::session::acquire_session_title_lock(&launch_id)?;
                        let _lifecycle = held
                            .store()
                            .storage()
                            .acquire_instance_lifecycle_lock(&launch_id)?;
                        if ended {
                            anyhow::ensure!(
                                matches!(
                                    row.capture_revival_target()?.map(|target| target.state),
                                    None | Some(PaneProbe::Dead | PaneProbe::Missing)
                                ),
                                crate::session::LaunchIndeterminateCause::OwnershipUnproven
                            );
                        }
                        let pane_alive = if !ended {
                            ensure_handoff_launch_receipt(&row, attempt)?;
                            let launch = row
                                .terminal_handoff
                                .as_ref()
                                .and_then(|intent| intent.launch.as_ref())
                                .ok_or(
                                    crate::session::LaunchIndeterminateCause::OwnershipUnproven,
                                )?;
                            let terminal = row.tmux_session()?;
                            let probe = Instance::ensure_terminal_handoff_pane_matches(
                                terminal.name(),
                                attempt,
                                launch,
                            )?;
                            held.store().adopt_runtime_fields(&row)?;
                            held.store().refresh_pane_observations(&row)?;
                            probe == PaneProbe::Alive
                        } else {
                            false
                        };
                        let identity = held.store().storage().bound_profile_identity()?;
                        let profile = held.store().storage().profile();
                        (held.store() as &dyn SessionStore).update(|rows, _| {
                            let row = rows
                                .iter_mut()
                                .find(|row| row.id == launch_id)
                                .ok_or(crate::session::SessionGone)?;
                            anyhow::ensure!(
                                row.runtime == View::Terminal,
                                crate::session::LifecycleReservationError::Superseded
                            );
                            let intent = matching_handoff(row, profile, identity, attempt)?;
                            anyhow::ensure!(
                                intent.stage == HandoffStage::TerminalLaunchOwed,
                                crate::session::LifecycleReservationError::Superseded
                            );
                            anyhow::ensure!(
                                !ended || intent.launch.is_none(),
                                crate::session::LaunchIndeterminateCause::OwnershipUnproven
                            );
                            intent.stage = HandoffStage::ProjectionCleanupOwed;
                            if ended {
                                intent.selector_ended = true;
                                row.status = Status::Error;
                            } else if pane_alive
                                && matches!(row.status, Status::Stopped | Status::Error)
                            {
                                // A prior interrupted attempt may have left a failed status.
                                row.status = Status::Starting;
                            }
                            Ok(())
                        })?;
                        Ok(())
                    })
                    .await??;
                }
                HandoffStage::ProjectionCleanupOwed => {
                    drop(owner.take());
                    let cleanup_state = state.clone();
                    let mut target = capture_handoff_retirement(&state, &id).await?;
                    let cleanup_id = id.clone();
                    let cleanup_driver = driver.clone();
                    let ended = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
                        let _driver = cleanup_driver;
                        let _title = crate::session::acquire_session_title_lock(&cleanup_id)?;
                        let _lifecycle = native
                            .storage()
                            .acquire_instance_lifecycle_lock(&cleanup_id)?;
                        let mut current = native
                            .load()?
                            .into_iter()
                            .find(|row| row.id == cleanup_id)
                            .ok_or(crate::session::SessionGone)?;
                        ensure_handoff_launch_receipt(&current, key)?;
                        if let Some(launch) = current
                            .terminal_handoff
                            .as_ref()
                            .and_then(|intent| intent.launch.as_ref())
                        {
                            let terminal = current.tmux_session()?;
                            Instance::ensure_terminal_handoff_pane_matches(
                                terminal.name(),
                                key,
                                launch,
                            )?;
                        }
                        let identity = native.storage().bound_profile_identity()?;
                        let recorded = matching_handoff(
                            &mut current,
                            native.storage().profile(),
                            identity,
                            key,
                        )?;
                        anyhow::ensure!(
                            recorded.stage == HandoffStage::ProjectionCleanupOwed,
                            crate::session::LifecycleReservationError::Superseded
                        );
                        // Read from disk, so a cleanup resumed after a failure or a restart still
                        // reports the ending.
                        let ended = recorded.selector_ended;
                        recorded.ensure_original_stopped(&cleanup_id)?;
                        recorded.ensure_retirement_target(&cleanup_id, &mut target)?;
                        cleanup_state
                            .acp_supervisor
                            .acknowledge_retirement(&target)?;
                        crate::server::api::sessions::forget_structured_topic(
                            &cleanup_state,
                            &cleanup_id,
                            true,
                        )?;
                        match finish_handoff_in(&native, &cleanup_id, key) {
                            Ok(()) => {}
                            // The removal is on disk; only canonical adoption failed, which
                            // `update_owned` also counts as landed. A retry finds no handoff, so
                            // this is the last chance to report the ending.
                            Err(error)
                                if ended && error.is::<crate::session::SessionCommitApplied>() =>
                            {
                                tracing::warn!(target: "acp.switch", session = %cleanup_id, %error, "ended handoff removed before canonical adoption failed");
                            }
                            Err(error) => return Err(error),
                        }
                        if ended {
                            // Runtime only: kept on the published row, which the commit just
                            // replaced, never on disk.
                            current.terminal_handoff = None;
                            current.status = Status::Error;
                            current.last_error.set(Instance::handoff_refused(&cleanup_id));
                            if let Err(error) = native.adopt_runtime_fields(&current) {
                                tracing::warn!(target: "acp.switch", session = %cleanup_id, %error, "ended handoff's remedy not published");
                            }
                        }
                        Ok(ended)
                    })
                    .await??;
                    return if ended {
                        Err(CommandSelectorEnded(id.clone()).into())
                    } else {
                        Ok(())
                    };
                }
            }
        }
    })
}

#[derive(Debug)]
enum SupersededHandoff {
    Dropped,
    Gone,
    Pending,
}

#[derive(Clone, Copy)]
enum HandoffPolicyRefusal {
    Sandbox(crate::session::config::SandboxRequired),
    ManagedResume(ManagedResumeCause),
}

impl HandoffPolicyRefusal {
    fn from_error(error: &anyhow::Error) -> Option<Self> {
        if let Some(refusal) = error.downcast_ref::<crate::session::config::SandboxRequired>() {
            Some(Self::Sandbox(*refusal))
        } else {
            error
                .downcast_ref::<ManagedResumeRefused>()
                .map(|refusal| Self::ManagedResume(refusal.0))
        }
    }

    fn reason(self) -> String {
        match self {
            Self::Sandbox(refusal) => refusal.to_string(),
            Self::ManagedResume(cause) => cause.message().to_owned(),
        }
    }
}

/// Whether a failed drive may end the stored handoff, including a refused first birth.
fn handoff_may_have_ended(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<crate::session::LifecycleReservationError>(),
        Some(crate::session::LifecycleReservationError::Superseded)
    ) || error.is::<crate::session::StartBlocked>()
        || HandoffPolicyRefusal::from_error(error).is_some()
        || error.is::<crate::session::initial_launch::Refused>()
}

async fn discard_failed_handoff(
    state: Arc<AppState>,
    target: HandoffTarget,
    driver: Arc<crate::session::TerminalHandoffDriver>,
    error: &anyhow::Error,
) -> anyhow::Result<SupersededHandoff> {
    let policy_refusal = HandoffPolicyRefusal::from_error(error);
    let initial_launch_refusal = error.is::<crate::session::initial_launch::Refused>();
    tokio::task::spawn_blocking(move || {
        let _driver = driver;
        let _exclusion = tokio::runtime::Handle::current()
            .block_on(HandoffExclusion::acquire(&state, &target.id))?;
        let native = NativeHandoffStore::open(state.clone(), &target.profile, None)?;
        discard_superseded_handoff_in(
            &state,
            native,
            &target.id,
            target.intent_id,
            policy_refusal,
            initial_launch_refusal,
        )
    })
    .await?
}

/// End only the matching refused or superseded handoff. Preserve a newer owner's status.
/// A first-start refusal can end a Terminal launch with no live pane, preserving its
/// approval, topic and undelivered work.
fn discard_superseded_handoff_in(
    state: &AppState,
    mut native: NativeHandoffStore,
    session_id: &str,
    intent_id: uuid::Uuid,
    policy_refusal: Option<HandoffPolicyRefusal>,
    initial_launch_refusal: bool,
) -> anyhow::Result<SupersededHandoff> {
    use crate::session::{LifecycleOperation, LifecycleReservationError};

    let _title = crate::session::acquire_session_title_lock(session_id)?;
    let _lifecycle = native
        .storage()
        .acquire_instance_lifecycle_lock(session_id)?;
    let Some(current) = native.load()?.into_iter().find(|row| row.id == session_id) else {
        return Ok(SupersededHandoff::Gone);
    };
    let Some(intent) = current
        .terminal_handoff
        .as_ref()
        .filter(|intent| intent.id == intent_id)
    else {
        return Ok(SupersededHandoff::Gone);
    };
    let initial_refusal = if initial_launch_refusal {
        if current.runtime != View::Terminal
            || intent.generation != current.lifecycle_generation
            || intent.stage != HandoffStage::TerminalLaunchOwed
            || current.unproven_native_birth_generation.is_some()
            || intent
                .launch
                .as_ref()
                .is_some_and(|launch| launch.receipt.is_none())
            || intent.profile != native.storage().profile()
            || intent.profile_identity != native.storage().bound_profile_identity()?
            || (current.lifecycle_reservation.is_some()
                && !current
                    .lifecycle_reservation_is_owned(LifecycleOperation::Launch, intent.generation))
        {
            return Ok(SupersededHandoff::Pending);
        }
        let error = match crate::session::initial_launch::check(
            session_id,
            current.lifecycle_generation,
            Some(state.runtime.epoch()),
        ) {
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::session::initial_launch::Refused>(),
                    Some(crate::session::initial_launch::Refused::ChangedSetup)
                ) =>
            {
                error
            }
            _ => return Ok(SupersededHandoff::Pending),
        };
        intent.ensure_original_stopped(session_id)?;
        // A refusal is not evidence that dispatch never took place. Keep unknown
        // attempts fenced and require exact proof that a receipted pane is dead or gone.
        use crate::tmux::utils::PaneProbe;
        let revival = current.capture_revival_target()?;
        match (
            intent.launch.as_ref(),
            revival.as_ref().map(|target| target.state),
        ) {
            (None, None) => {}
            (Some(launch), observed) if launch.receipt.is_some() => {
                let receipt = launch.receipt.as_deref().expect("receipted launch");
                match observed {
                    Some(PaneProbe::Dead) => {
                        if Instance::ensure_terminal_handoff_pane_matches(
                            current.tmux_session()?.name(),
                            handoff_key(&current)?,
                            launch,
                        )? != PaneProbe::Dead
                        {
                            return Ok(SupersededHandoff::Pending);
                        }
                    }
                    None => {
                        let inventory = crate::tmux::utils::capture_pane_birth_inventory(
                            Some(&receipt.server.socket),
                            &crate::tmux::TmuxCommandDeadline::new(),
                        )?;
                        if inventory.receipt_present(receipt)? {
                            return Ok(SupersededHandoff::Pending);
                        }
                    }
                    _ => return Ok(SupersededHandoff::Pending),
                }
            }
            _ => return Ok(SupersededHandoff::Pending),
        }
        Some(error)
    } else {
        None
    };
    let policy_owns_intent = !initial_launch_refusal
        && policy_refusal.is_some()
        && intent.generation == current.lifecycle_generation;
    let keep_worker = policy_owns_intent
        && intent.stage == HandoffStage::RetirementPending
        && intent.unborn_fence.is_none()
        && state.acp_supervisor.has_unstopped_worker(session_id);
    let refused_launch = if policy_owns_intent
        && intent.stage == HandoffStage::TerminalLaunchOwed
        && current.runtime == View::Terminal
    {
        match policy_refusal {
            Some(HandoffPolicyRefusal::Sandbox(_)) => intent
                .launch
                .as_ref()
                .is_none_or(|launch| launch.receipt.is_some()),
            Some(HandoffPolicyRefusal::ManagedResume(_)) => {
                !intent.launch_started
                    && intent.launch.is_none()
                    && matches!(
                        current.capture_revival_target()?.map(|target| target.state),
                        None | Some(
                            crate::tmux::utils::PaneProbe::Dead
                                | crate::tmux::utils::PaneProbe::Missing
                        )
                    )
            }
            None => false,
        }
    } else {
        false
    };
    let reason = if let Some(refused) = initial_refusal.as_ref() {
        refused.to_string()
    } else if intent.generation != current.lifecycle_generation {
        "a newer change to the Session replaced the switch".to_owned()
    } else if let Some(blocked) = (intent.stage == HandoffStage::TerminalLaunchOwed)
        .then(|| current.ensure_startable().err())
        .flatten()
    {
        blocked.to_string()
    } else if let Some(refused) = policy_refusal.filter(|_| keep_worker || refused_launch) {
        refused.reason()
    } else {
        return Ok(SupersededHandoff::Pending);
    };
    // The handoff's own launch reservation never keeps the status from the failure. A policy
    // refusal before retirement leaves the original worker running, so its status stands.
    let owns_status = !keep_worker
        && (current.lifecycle_reservation_is_owned(LifecycleOperation::Launch, intent.generation)
            || !current
                .lifecycle_reservation
                .as_ref()
                .is_some_and(|reservation| reservation.generation == current.lifecycle_generation));
    if owns_status {
        native.set_status_id(session_id.to_owned());
    }
    let rebase = keep_worker
        .then(|| {
            state
                .acp_supervisor
                .prepare_unretired_handoff_rebase(&current, native.storage())
        })
        .transpose()?;
    // The Terminal view is committed, so the cleanup stage this refusal skips is owed here.
    if refused_launch {
        intent.ensure_original_stopped(session_id)?;
        crate::server::api::sessions::forget_structured_topic(state, session_id, true)?;
    }
    #[cfg(test)]
    arm_removal_adoption_hook(session_id);
    let discard = (&native as &dyn SessionStore).update(|rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == session_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            row.lifecycle_generation == current.lifecycle_generation
                && row.lifecycle_reservation == current.lifecycle_reservation
                && row.terminal_handoff.as_ref().is_some_and(|pending| {
                    pending.id == intent_id && pending.generation == intent.generation
                }),
            LifecycleReservationError::Superseded
        );
        row.terminal_handoff = None;
        row.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, intent.generation);
        if owns_status {
            row.status = if initial_refusal.is_some() {
                Status::Stopped
            } else {
                Status::Error
            };
        }
        Ok(())
    });
    let landed = discard.is_ok()
        || discard
            .as_ref()
            .is_err_and(|error| error.is::<crate::session::SessionCommitApplied>());
    if landed {
        if let Some(rebase) = rebase {
            rebase()?;
        }
    }
    if landed && owns_status {
        let message = if initial_refusal.is_some() {
            state
                .acp_supervisor
                .publish_startup_error(session_id, reason.clone());
            reason
        } else {
            Instance::handoff_dropped(&reason)
        };
        // Runtime only, like the selector-ended switch's: the commit just published the status.
        if let Err(error) = native.adopt_last_error(&current, message) {
            tracing::warn!(target: "acp.switch", session = %session_id, %error, "dropped handoff's reason not published");
        }
    }
    discard?;
    Ok(SupersededHandoff::Dropped)
}

/// Retry bookkeeping for handoffs that keep failing for a reason other than supersession.
mod handoff_backoff {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    /// Consecutive failures retried at the maintenance cadence before backing off.
    pub(super) const FREE_RETRIES: u32 = 5;
    const BASE: Duration = Duration::from_secs(1);
    const CAP: Duration = Duration::from_secs(300);

    static FAILURES: Mutex<Option<HashMap<Uuid, (u32, Instant)>>> = Mutex::new(None);

    pub(super) fn due(id: Uuid, now: Instant) -> bool {
        let map = FAILURES.lock().unwrap();
        map.as_ref()
            .and_then(|m| m.get(&id))
            .is_none_or(|(_, next)| now >= *next)
    }

    pub(super) fn record_failure(id: Uuid, now: Instant) {
        let mut map = FAILURES.lock().unwrap();
        let entry = map
            .get_or_insert_with(HashMap::new)
            .entry(id)
            .or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
        let delay = match entry.0.checked_sub(FREE_RETRIES) {
            None => Duration::ZERO,
            Some(over) => BASE.saturating_mul(1u32 << over.min(9)).min(CAP),
        };
        entry.1 = now + delay;
    }

    pub(super) fn clear(id: Uuid) {
        if let Some(map) = FAILURES.lock().unwrap().as_mut() {
            map.remove(&id);
        }
    }

    /// Forget every intent that is no longer pending, such as one whose session was deleted
    /// while it backed off.
    pub(super) fn retain(pending: &[Uuid]) {
        if let Some(map) = FAILURES.lock().unwrap().as_mut() {
            map.retain(|id, _| pending.contains(id));
        }
    }
}

pub(crate) async fn recover_pending_terminal_handoffs(
    state: &Arc<AppState>,
    mode: HandoffRecovery,
) {
    if state.read_only
        || state.cityhall_mode
        || *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy
    {
        return;
    }
    let startup = matches!(mode, HandoffRecovery::Startup);
    let pending: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter_map(|row| {
            row.terminal_handoff
                .as_ref()
                .map(|intent| (row.id.clone(), row.source_profile.clone(), intent.id))
        })
        .collect();
    handoff_backoff::retain(
        &pending
            .iter()
            .map(|(.., intent_id)| *intent_id)
            .collect::<Vec<_>>(),
    );
    for (id, profile, intent_id) in pending {
        if !startup && !handoff_backoff::due(intent_id, std::time::Instant::now()) {
            continue;
        }
        let driver = match crate::session::try_acquire_terminal_handoff_driver(&id) {
            Ok(Some(driver)) => Arc::new(driver),
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(target: "acp.switch", session = %id, %error, "handoff driver lock unavailable");
                continue;
            }
        };
        let recovery_state = state.clone();
        let work = state.runtime.work.clone();
        let log_id = id.clone();
        let log_profile = profile.clone();
        let log_driver = driver.clone();
        let result = work
            .run("server.terminal_handoff_recovery", async move {
                drive_terminal_handoff(
                    recovery_state,
                    HandoffTarget {
                        id,
                        profile,
                        intent_id,
                    },
                    None,
                    None,
                    driver,
                    startup,
                    ResumeAttemptPolicy::Automatic,
                )
                .await
            })
            .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) if error.is::<CommandSelectorEnded>() => {
                tracing::warn!(target: "acp.switch", session = %log_id, %error,
                    "persisted terminal handoff ended without a launch")
            }
            Ok(Err(error)) if handoff_may_have_ended(&error) => {
                let discard = discard_failed_handoff(
                    state.clone(),
                    HandoffTarget {
                        id: log_id.clone(),
                        profile: log_profile,
                        intent_id,
                    },
                    log_driver,
                    &error,
                )
                .await;
                match discard {
                    Ok(SupersededHandoff::Gone) => handoff_backoff::clear(intent_id),
                    Ok(SupersededHandoff::Dropped) => {
                        handoff_backoff::clear(intent_id);
                        tracing::warn!(target: "acp.switch", session = %log_id, %error,
                            "terminal handoff dropped");
                    }
                    Err(error) if error.is::<crate::session::SessionCommitApplied>() => {
                        handoff_backoff::clear(intent_id);
                        tracing::warn!(target: "acp.switch", session = %log_id, %error,
                            "terminal handoff dropped before canonical adoption failed");
                    }
                    other => {
                        handoff_backoff::record_failure(intent_id, std::time::Instant::now());
                        tracing::warn!(target: "acp.switch", session = %log_id, %error,
                            discard = ?other,
                            "terminal handoff remains pending");
                    }
                }
            }
            Ok(Err(error)) if error.is::<crate::session::SessionGone>() => {
                handoff_backoff::clear(intent_id);
            }
            Ok(Err(error)) => {
                if !error.is::<crate::session::SessionCommitApplied>() {
                    handoff_backoff::record_failure(intent_id, std::time::Instant::now());
                }
                tracing::warn!(target: "acp.switch", session = %log_id, %error,
                    "persisted terminal handoff remains pending")
            }
            Err(_) => break,
        }
    }
}

pub(crate) async fn publish_startup_error_if_current(
    state: &Arc<AppState>,
    session_id: &str,
    profile: &str,
    generation: u64,
    message: String,
) -> bool {
    publish_startup_error_with_cause_if_current(
        state, session_id, profile, generation, message, None, false,
    )
    .await
}

/// As [`publish_startup_error_if_current`], naming the cause for clients that act on it;
/// `scheduled_wake` marks a launch that ran only to deliver a due scheduled prompt.
pub(crate) async fn publish_startup_error_with_cause_if_current(
    state: &Arc<AppState>,
    session_id: &str,
    profile: &str,
    generation: u64,
    message: String,
    cause: Option<StartupCause>,
    scheduled_wake: bool,
) -> bool {
    let admission = admit_startup_error(state, session_id, profile, generation).await;
    if admission.is_some() {
        state
            .acp_supervisor
            .publish_launch_error(session_id, message, cause, scheduled_wake);
    }
    admission.is_some()
}

/// The guards to publish a startup error under, while the row is still the one that launched.
pub(crate) async fn admit_startup_error<'a>(
    state: &'a Arc<AppState>,
    session_id: &str,
    profile: &str,
    generation: u64,
) -> Option<(
    tokio::sync::RwLockReadGuard<'a, ()>,
    tokio::sync::OwnedMutexGuard<()>,
)> {
    let namespace = state.profile_namespace.read().await;
    let instance = state.instance_lock(session_id).await.lock_owned().await;
    launch_is_current(state, session_id, profile, generation)
        .await
        .then_some((namespace, instance))
}

/// Whether the row is still the one that launched. Callers hold the session's instance lock.
pub(super) async fn launch_is_current(
    state: &AppState,
    session_id: &str,
    profile: &str,
    generation: u64,
) -> bool {
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return false;
    }
    state.instances.read().await.iter().any(|row| {
        row.id == session_id
            && row.source_profile == profile
            && row.lifecycle_generation == generation
            && row.is_structured()
            && row.terminal_handoff.is_none()
    })
}

/// The startup error of a launch held for the sandbox login, published only while that
/// launch is still the session's current one.
pub(crate) async fn publish_login_required_if_current(
    state: &Arc<AppState>,
    session_id: &str,
    profile: &str,
    generation: u64,
    blocked: &crate::session::SandboxLoginRequired,
) -> bool {
    publish_startup_error_with_cause_if_current(
        state,
        session_id,
        profile,
        generation,
        blocked.to_string(),
        Some(blocked.startup_cause()),
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn reserve_test_enable(
        state: &AppState,
        id: &str,
    ) -> crate::acp::supervisor::ResumeReservation {
        state
            .acp_supervisor
            .reserve_spawn(
                id,
                crate::acp::supervisor::ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
            .unwrap()
    }

    fn handoff_test_event_store(session_id: &str) -> Arc<crate::acp::event_store::EventStore> {
        let db_path = crate::session::get_app_dir()
            .expect("isolated app directory")
            .join(format!("acp-events-{session_id}.db"));
        Arc::new(
            crate::acp::event_store::EventStore::open(&db_path, 100, Default::default())
                .expect("event store"),
        )
    }

    fn handoff_test_app_state(prior: Vec<Instance>) -> Arc<AppState> {
        let event_store = handoff_test_event_store(&prior[0].id);
        crate::server::test_support::build_test_app_state_impl_with_event_store(
            prior,
            Vec::new(),
            Vec::new(),
            None,
            Some(event_store),
            |_| {},
            |supervisor| supervisor,
        )
    }

    async fn pending_handoff(
        row: &Instance,
        pid: u32,
        control: Arc<crate::acp::runner_lifecycle::test_support::FakeProcessControl>,
        original_birth: Option<crate::process::ProcessBirthIdentity>,
    ) -> (
        Arc<AppState>,
        crate::acp::supervisor::test_support::Gate,
        tokio::task::JoinHandle<Result<(), SupervisorError>>,
        crate::acp::runner_lifecycle::Lease,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        pending_handoff_with_event_store(row, pid, control, original_birth, None).await
    }

    async fn pending_handoff_with_event_store(
        row: &Instance,
        pid: u32,
        control: Arc<crate::acp::runner_lifecycle::test_support::FakeProcessControl>,
        original_birth: Option<crate::process::ProcessBirthIdentity>,
        event_store: Option<Arc<crate::acp::event_store::EventStore>>,
    ) -> (
        Arc<AppState>,
        crate::acp::supervisor::test_support::Gate,
        tokio::task::JoinHandle<Result<(), SupervisorError>>,
        crate::acp::runner_lifecycle::Lease,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use crate::acp::supervisor::test_support::{recording_gated_launcher, Gate};
        let gate = Gate::default();
        let (launcher, deleted) =
            recording_gated_launcher(&gate, pid, &row.id, "gated-native-session", original_birth);
        let (state, spawner, lease) =
            handoff_producer_with_launcher(row, control, event_store, launcher).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("the admitted original producer must reach its handshake gate");
        (state, gate, spawner, lease, deleted)
    }

    async fn handoff_producer_with_launcher(
        row: &Instance,
        control: Arc<crate::acp::runner_lifecycle::test_support::FakeProcessControl>,
        event_store: Option<Arc<crate::acp::event_store::EventStore>>,
        launcher: crate::acp::supervisor::Launcher,
    ) -> (
        Arc<AppState>,
        tokio::task::JoinHandle<Result<(), SupervisorError>>,
        crate::acp::runner_lifecycle::Lease,
    ) {
        let mut row = row.clone();
        if row.selected_acp_target().is_err() {
            use crate::acp::establishment::{
                EstablishmentExpected, EstablishmentRecovery, EstablishmentRecoveryAction,
            };
            let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
            let recovery = EstablishmentRecovery {
                expected: EstablishmentExpected::capture(&row, &storage).unwrap(),
                action: EstablishmentRecoveryAction::Fresh,
            };
            row.arm_acp_establishment(&storage, Some(&recovery))
                .unwrap();
        }
        crate::server::test_support::seed_instances_on_disk_for_test(
            &row.source_profile,
            vec![row.clone()],
        );
        let event_store = event_store.unwrap_or_else(|| handoff_test_event_store(&row.id));
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            None,
            Some(event_store),
            |_| {},
            |supervisor| {
                supervisor
                    .with_process_control(control)
                    .with_launcher(launcher)
            },
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut reservation = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
            .unwrap();
        let lease = reservation.lease().clone();
        let exclusion =
            crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &row.id, true)
                .await
                .unwrap();
        let (storage, exclusion) = launch_store_for(&state, &row, exclusion).await.unwrap();
        let mut admission = crate::acp::supervisor::LaunchAdmission {
            establishment: row
                .acp_establishment
                .as_ref()
                .and_then(crate::acp::establishment::AcpEstablishment::attempt)
                .cloned()
                .map(Arc::new),
            store: storage,
            generation: row.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
            native_scope: None,
        };
        let row = exclusion
            .prepare_native_establishment(&state.acp_supervisor, &mut admission, &mut reservation)
            .await
            .unwrap();
        let request = SpawnRequest {
            launch_admission: Some(admission),
            ..spawn_request_for(&row, "claude".into(), None)
        };
        drop(exclusion);
        let supervisor = state.acp_supervisor.clone();
        let spawner =
            tokio::spawn(async move { supervisor.spawn_inner(request, reservation).await });
        (state, spawner, lease)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn disable_after_agent_switch_rebinds_the_terminal_tool() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        let project = tempfile::tempdir()?;
        let switched = |title: &str, command: &str, sid: Option<&str>| {
            let mut row = Instance::new(title, project.path().to_str().unwrap());
            row.tool = "claude".into();
            row.runtime = View::Structured;
            row.source_profile = "default".into();
            row.agent_name = Some("codex".into());
            row.terminal_rebind_pending = true;
            row.command = command.into();
            row.extra_args = "--old-arg".into();
            row.agent_session_id = sid.map(Into::into);
            row
        };
        // The rebind replaces the old command and conversation, so the old selector beside
        // AoE's old id never reaches the launch.
        let rows = [
            switched("switched agent", "claude --old", None),
            switched(
                "switched agent, old selector",
                "claude --resume old-id",
                Some("sid-old"),
            ),
        ];
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_command_override
                .insert("codex".into(), "sleep".into());
            config
                .session
                .agent_extra_args
                .insert("codex".into(), "60".into());
        })?;
        let _panes: Vec<_> = rows
            .iter()
            .map(|row| {
                crate::tmux::test_helpers::TmuxTestSession::from_name(
                    crate::tmux::Session::generate_name(&row.id, &row.title),
                )
            })
            .collect();
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.to_vec());
        let state = crate::server::test_support::build_test_app_state(rows.to_vec());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        for row in &rows {
            let checked = acp_terminal_check(State(state.clone()), Path(row.id.clone())).await;
            let checked = response_json(checked).await?.1;
            assert_eq!(
                checked["context"], "starts_fresh",
                "{}: {checked}",
                row.title
            );
            assert_eq!(checked["reason"], "agent_not_resumable", "{}", row.title);
            let response = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                Default::default(),
            )
            .await
            .into_response();
            let (status, json) = response_json(response).await?;
            assert_eq!(status, StatusCode::OK, "{}: {json}", row.title);
            let stored = crate::session::Storage::open_unwatched("default")?.load()?;
            let stored = stored.iter().find(|r| r.id == row.id).unwrap();
            assert_eq!(stored.runtime, View::Terminal, "{}", row.title);
            assert_eq!(stored.tool, "codex");
            assert_eq!(stored.command, "sleep");
            assert_eq!(stored.extra_args, "60");
            assert_eq!(stored.agent_session_id, None, "{}", row.title);
            assert!(!stored.terminal_rebind_pending);
        }
        Ok(())
    }

    async fn reserve_unborn_handoff_producer(
        state: &Arc<AppState>,
        row: &Instance,
    ) -> anyhow::Result<crate::acp::supervisor::ResumeReservation> {
        let producer = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await?;
        let store = Arc::new(crate::session::Storage::open_unwatched(
            &row.source_profile,
        )?);
        let native_scope = Some(crate::acp::state::NativeObservationScope::capture(
            row, &store,
        )?);
        producer
            .lease()
            .set_admission(Some(crate::acp::supervisor::LaunchAdmission {
                store,
                generation: row.lifecycle_generation,
                namespace: Some(state.profile_namespace.clone()),
                establishment: None,
                native_scope,
            }));
        Ok(producer)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn disable_without_context_retires_an_unborn_producer_without_journal_debt(
    ) -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        let project = tempfile::tempdir()?;
        let mut row = Instance::new("unborn terminal handoff", project.path().to_str().unwrap());
        row.runtime = View::Structured;
        row.source_profile = "default".into();
        row.command = "sleep 60".into();
        assert!(
            row.acp_session_id.is_none(),
            "this transition has no context to keep"
        );
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&row.id, &row.title),
        );
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = handoff_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let producer = reserve_unborn_handoff_producer(&state, &row).await?;
        let lease = producer.lease().clone();
        let storage = Arc::new(crate::session::Storage::open_unwatched(
            &row.source_profile,
        )?);
        let native_scope = Some(crate::acp::state::NativeObservationScope::capture(
            &row, &storage,
        )?);
        lease.set_admission(Some(crate::acp::supervisor::LaunchAdmission {
            establishment: None,
            store: storage,
            generation: row.lifecycle_generation,
            namespace: Some(state.profile_namespace.clone()),
            native_scope,
        }));
        let cancellation = lease.cancellation().clone();
        let disabling = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            Default::default(),
        );
        tokio::pin!(disabling);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                response = &mut disabling => anyhow::bail!("terminal handoff answered before producer settlement: {}", response.into_response().status()),
                _ = cancellation.cancelled() => Ok::<_, anyhow::Error>(()),
            }
        }).await??;
        assert!(futures_util::poll!(&mut disabling).is_pending());
        drop(producer);
        assert!(lease.was_cancelled_before_birth());
        assert!(lease.spawned_runner().is_none());
        assert_eq!(
            lease.prime(),
            crate::acp::runner_lifecycle::PrimeOwnership::NotPrime
        );
        state.acp_supervisor.retry_pending_teardowns().await;
        let response = tokio::time::timeout(std::time::Duration::from_secs(10), disabling)
            .await?
            .into_response();
        if response.status() != StatusCode::OK {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            anyhow::bail!(
                "no-context terminal handoff failed with {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        assert!(response
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        let storage = crate::session::Storage::open_unwatched("default")?;
        let stored = storage.load()?;
        let terminal = stored
            .iter()
            .find(|candidate| candidate.id == row.id)
            .unwrap();
        assert_eq!(terminal.runtime, View::Terminal);
        assert!(terminal.lifecycle_generation > row.lifecycle_generation);
        assert!(terminal.lifecycle_reservation.is_none());
        let snapshot = state.runtime.snapshot(&state).await?;
        let terminal = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|candidate| candidate.id == row.id)
            .unwrap();
        assert_eq!(terminal.view, View::Terminal);
        assert_eq!(
            terminal.agent_pane.state,
            crate::session::PanePresence::Alive
        );
        state.acp_supervisor.forget_session(&row.id)?;
        {
            let registry = crate::process::worker_registry::registry_lock_until(
                &row.id,
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
            )
            .await?;
            assert!(registry.record()?.is_none());
            assert!(state.acp_supervisor.current_lease(&row.id).is_none());
            assert!(lease.original_constructor_completed());
        }
        let next = state
            .acp_supervisor
            .reserve_spawn(
                &row.id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await?;
        let next_lease = next.lease().clone();
        drop(next);
        let registry = crate::process::worker_registry::registry_lock_until(
            &row.id,
            tokio::time::Instant::now() + std::time::Duration::from_secs(3),
        )
        .await?;
        assert!(registry.record()?.is_none());
        assert!(state.acp_supervisor.current_lease(&row.id).is_none());
        assert!(next_lease.original_constructor_completed());
        Ok(())
    }

    /// Interrupt a real fenced retirement at the requested durable stage.
    async fn interrupt_unborn_terminal_handoff(
        state: &Arc<AppState>,
        row: &Instance,
        producer: crate::acp::supervisor::ResumeReservation,
        stage: HandoffStage,
    ) -> anyhow::Result<()> {
        let cancellation = producer.lease().cancellation().clone();
        let driver =
            Arc::new(crate::session::try_acquire_terminal_handoff_driver(&row.id)?.unwrap());
        let (native, expected) = load_handoff_row(state, &row.source_profile, &row.id).await?;
        let source_event_seq = state.acp_event_store.highest_seq_checked(&row.id)?;
        let capture = capture_handoff_reservation(state, &native, &expected).await?;
        let owner = tokio::task::spawn_blocking(move || {
            reserve_handoff_in(
                native,
                &expected,
                HandoffContext::Discard,
                (Some(TerminalConversation::Fresh), false),
                source_event_seq,
                capture,
                driver,
            )
        })
        .await??;
        let key = owner.key.unwrap();
        let intent = owner
            .store()
            .storage()
            .load()?
            .into_iter()
            .find(|candidate| candidate.id == row.id)
            .unwrap()
            .terminal_handoff
            .unwrap();
        let mut target = state.acp_supervisor.capture_retirement(&row.id)?;
        intent.ensure_retirement_target(&row.id, &mut target)?;
        let stopping = state.acp_supervisor.shutdown_captured_and_delete_and_wait(
            &row.id,
            &target,
            std::time::Duration::from_secs(5),
        );
        tokio::pin!(stopping);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                stopped = &mut stopping => anyhow::bail!("producer settled before its reservation was dropped: {stopped:?}"),
                () = cancellation.cancelled() => Ok::<_, anyhow::Error>(()),
            }
        })
        .await??;
        drop(producer);
        state.acp_supervisor.retry_pending_teardowns().await;
        stopping.await?;
        let completed = intent.completed_runner(&row.id, &target)?;
        if stage == HandoffStage::RetirementPending {
            drop(owner);
            state.runtime.work.drain().await;
            return Ok(());
        }
        let final_seq = state.acp_event_store.highest_seq_checked(&row.id)?;
        let save_id = row.id.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let _title = crate::session::acquire_session_title_lock(&save_id)?;
            let _lifecycle = owner
                .store()
                .storage()
                .acquire_instance_lifecycle_lock(&save_id)?;
            record_retired_handoff_in(owner.store(), &save_id, key, completed, final_seq)?;
            if stage == HandoffStage::TerminalLaunchOwed {
                commit_terminal_in(owner.store(), &save_id, key)?;
            }
            drop(_lifecycle);
            drop(_title);
            drop(owner);
            Ok(())
        })
        .await??;
        state.acp_supervisor.acknowledge_retirement(&target)?;
        state.runtime.work.drain().await;
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn handoff_row_replacement_failures_never_advance_first_start_approval(
    ) -> anyhow::Result<()> {
        use crate::session::initial_launch;
        for claim in [false, true] {
            let _home = crate::session::test_support::isolate_app_dir();
            let _registry = crate::plugin::install_test_registry(Vec::new());
            let project = tempfile::tempdir()?;
            let mut row = Instance::new("handoff row cut", project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = View::Structured;
            // No Terminal launch is owed, so this metadata proof never needs tmux.
            row.archive();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state = handoff_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let acceptance = initial_launch::Acceptance::capture(state.runtime.epoch());
            initial_launch::record(&row.id, row.lifecycle_generation, &acceptance)?;
            let producer = reserve_unborn_handoff_producer(&state, &row).await?;
            let driver =
                Arc::new(crate::session::try_acquire_terminal_handoff_driver(&row.id)?.unwrap());
            let (native, expected) = load_handoff_row(&state, "default", &row.id).await?;
            let capture = capture_handoff_reservation(&state, &native, &expected).await?;
            let storage = crate::session::Storage::open_unwatched("default")?;
            let mut fault = (!claim).then(|| {
                storage.at_launch_commit_for_test(
                    &row.id,
                    true,
                    crate::session::CommitCutForTest::BeforeReplace,
                    |_, _| anyhow::bail!("injected handoff reservation replacement failure"),
                )
            });
            let reserved = tokio::task::spawn_blocking(move || {
                reserve_handoff_in(
                    native,
                    &expected,
                    HandoffContext::Discard,
                    (None, false),
                    0,
                    capture,
                    driver,
                )
            })
            .await?;
            if claim {
                let owner = reserved?;
                let expected = owner.key.unwrap();
                let target = capture_handoff_retirement(&state, &row.id).await?;
                let epoch = state.runtime.epoch().to_owned();
                let accepted = initial_launch::pending(&row.id)?;
                fault = Some(storage.at_launch_commit_for_test(
                    &row.id,
                    true,
                    crate::session::CommitCutForTest::BeforeReplace,
                    |_, _| anyhow::bail!("injected handoff claim replacement failure"),
                ));
                let error = tokio::task::spawn_blocking(move || {
                    claim_handoff_in(owner, expected, &epoch, target)
                })
                .await?
                .err()
                .expect("claim must reach its failing row replacement");
                assert!(format!("{error:#}").contains("injected handoff claim replacement failure"));
                drop(fault);
                let current = storage
                    .load()?
                    .into_iter()
                    .find(|r| r.id == row.id)
                    .unwrap();
                assert_eq!(current.lifecycle_generation, expected.generation);
                assert_eq!(
                    current.terminal_handoff.as_ref().unwrap().generation,
                    expected.generation
                );
                assert_eq!(initial_launch::pending(&row.id)?, accepted);
            } else {
                let error = reserved
                    .err()
                    .expect("reservation must reach its failing row replacement");
                assert!(format!("{error:#}")
                    .contains("injected handoff reservation replacement failure"));
                drop(fault);
                let current = storage
                    .load()?
                    .into_iter()
                    .find(|r| r.id == row.id)
                    .unwrap();
                assert_eq!(current.lifecycle_generation, row.lifecycle_generation);
                assert!(current.terminal_handoff.is_none());
                assert_eq!(
                    initial_launch::pending(&row.id)?,
                    Some(initial_launch::Admission {
                        generation: row.lifecycle_generation,
                        acceptance,
                    })
                );
            }
            assert!(producer.lease().spawned_runner().is_none());
            drop(producer);
            state.runtime.work.drain().await;
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unborn_terminal_handoff_preserves_first_start_approval() -> anyhow::Result<()> {
        use crate::session::initial_launch;
        use crate::session::TerminalHandoffStage::{
            RetirementPending, TerminalCommitOwed, TerminalLaunchOwed,
        };
        const RELOAD_AT_BIRTH: &str = "registry reload at BeforeBirth";
        let switches = [
            ("unchanged switch", None, false, false, false),
            #[cfg(debug_assertions)]
            (
                RELOAD_AT_BIRTH,
                Some(TerminalLaunchOwed),
                false,
                false,
                false,
            ),
            ("changed switch", None, true, false, false),
            (
                "unchanged recovery",
                Some(TerminalLaunchOwed),
                false,
                false,
                false,
            ),
            ("changed retry", Some(TerminalLaunchOwed), true, false, true),
        ];
        let interrupted = [RetirementPending, TerminalCommitOwed, TerminalLaunchOwed]
            .into_iter()
            .flat_map(|stage| {
                [
                    ("registry reload", Some(stage), true, false, false),
                    ("Daemon restart", Some(stage), false, true, false),
                ]
            });
        for (cause, stage, changed, restarted, retry) in switches.into_iter().chain(interrupted) {
            let case = format!("{cause} {stage:?}");
            let owed = stage.is_some();
            let reload_at_birth = cause == RELOAD_AT_BIRTH;
            let _restore_registry = if reload_at_birth {
                Some(crate::plugin::ReloadRegistryOnDrop)
            } else {
                None
            };
            let _home = crate::session::test_support::isolate_app_dir();
            let mut registry = if reload_at_birth {
                // The physical birth hook must be able to acquire the real reload lock.
                crate::plugin::reload_registry();
                None
            } else {
                Some(crate::plugin::install_test_registry(Vec::new()))
            };
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })?;
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.agent_hooks = false;
                config.session.smart_rename = false;
            })?;
            let project = tempfile::tempdir()?;
            let mut row = Instance::new(&case, project.path().to_str().unwrap());
            row.runtime = View::Structured;
            row.status = Status::Stopped;
            row.source_profile = "default".into();
            row.command = "sleep 60".into();
            let initial_turn = crate::session::PendingInitialTurn::for_test(
                "Keep this initial turn exactly.\nSecond line.",
            );
            row.pending_initial_turn = Some(initial_turn.clone());
            let name = crate::tmux::Session::generate_name(&row.id, &row.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let mut state = handoff_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let acceptance = initial_launch::Acceptance::capture(state.runtime.epoch());
            initial_launch::record(&row.id, row.lifecycle_generation, &acceptance)?;
            state
                .session_service
                .enqueue_prompt_durably(
                    &row.id,
                    "queued-after-initial".into(),
                    "Keep this queued work too".into(),
                    Vec::new(),
                    None,
                    Default::default(),
                    crate::server::session_service::QueueAdmission::Explicit,
                )
                .await
                .map_err(|error| anyhow::anyhow!("queue fixture failed: {error:?}"))?;
            let storage = crate::session::Storage::open_unwatched("default")?;
            if let Some(stage) = stage {
                let producer = reserve_unborn_handoff_producer(&state, &row).await?;
                interrupt_unborn_terminal_handoff(&state, &row, producer, stage).await?;
                let current = storage
                    .load()?
                    .into_iter()
                    .find(|r| r.id == row.id)
                    .unwrap();
                let intent = current.terminal_handoff.as_ref().unwrap();
                assert_eq!(intent.stage, stage, "{case}");
                assert!(intent.launch.is_none(), "{case}");
                assert!(intent.unborn_fence.is_some(), "{case}");
                assert_eq!(
                    intent.final_event_seq.is_some(),
                    stage != RetirementPending,
                    "{case}"
                );
                assert!(
                    !crate::tmux::Session::from_name(&name).exists_live(),
                    "{case}"
                );
                assert_eq!(
                    current.lifecycle_generation,
                    row.lifecycle_generation + 1,
                    "{case}"
                );
                assert_eq!(
                    initial_launch::pending(&row.id)?,
                    Some(initial_launch::Admission {
                        generation: current.lifecycle_generation,
                        acceptance: acceptance.clone(),
                    }),
                    "{case}"
                );
            }
            let before = storage
                .load()?
                .into_iter()
                .find(|r| r.id == row.id)
                .unwrap();
            let queue = serde_json::to_value(&before.queued_prompts)?;
            assert_eq!(before.queued_prompts.len(), 1, "{case}");
            if changed {
                drop(registry.take());
                registry = Some(crate::plugin::install_test_registry(Vec::new()));
            }
            let sentinel = state.acp_event_store.highest_seq_checked(&row.id)? + 1;
            state.acp_event_store.record(
                &row.id,
                sentinel,
                &crate::acp::Event::Stopped {
                    reason: "retained structured topic".into(),
                    initiator: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )?;
            state.acp_supervisor.observe_stored_seq(&row.id, sentinel);
            if restarted {
                let old_epoch = state.runtime.epoch().to_owned();
                let recovered =
                    crate::server::test_support::build_test_app_state_impl_with_event_store(
                        storage.load()?,
                        Vec::new(),
                        Vec::new(),
                        None,
                        Some(state.acp_event_store.clone()),
                        |_| {},
                        |supervisor| supervisor,
                    );
                crate::server::test_support::refresh_canonical_metadata_for_test(&recovered).await;
                recovered
                    .acp_supervisor
                    .hydrate_seqs([(row.id.clone(), sentinel)]);
                assert_ne!(recovered.runtime.epoch(), old_epoch, "{case}");
                state = recovered;
            }
            let journal_path =
                crate::session::get_app_dir()?.join("initial-launch-admissions.json");
            let journal = std::fs::read(&journal_path)?;
            let fail_adoption = restarted && stage == Some(TerminalLaunchOwed);
            if fail_adoption {
                // Unreadable approval is not changed setup: the switch stays owed.
                std::fs::write(&journal_path, b"{")?;
                recover_pending_terminal_handoffs(&state, HandoffRecovery::Startup).await;
                state.runtime.work.drain().await;
                let kept = storage
                    .load()?
                    .into_iter()
                    .find(|r| r.id == row.id)
                    .unwrap();
                assert!(kept.terminal_handoff.is_some(), "{case}");
                std::fs::write(&journal_path, &journal)?;
                let failing = state.clone();
                *BEFORE_REMOVAL_ADOPTION.lock().unwrap() = Some((
                    row.id.clone(),
                    Box::new(move || {
                        failing
                            .canonical_metadata
                            .blocking_write()
                            .profiles
                            .retain(|profile| profile.name != "default");
                    }),
                ));
            }
            #[cfg(debug_assertions)]
            let birth_gate = reload_at_birth.then(|| {
                let (entered, observed) = tokio::sync::oneshot::channel();
                let id = row.id.clone();
                Instance::before_terminal_birth_for_test(row.id.clone(), move || {
                    let current = crate::session::Storage::open_unwatched("default")
                        .unwrap()
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap();
                    let payload = current
                        .terminal_handoff
                        .as_ref()
                        .unwrap()
                        .launch
                        .as_ref()
                        .unwrap();
                    assert_eq!(payload.generation, current.lifecycle_generation);
                    assert!(payload.receipt.is_none());
                    assert!(payload.birth_inventory.is_some());
                    assert!(!current.tmux_session().unwrap().exists_live());
                    crate::plugin::reload_registry();
                    entered.send(payload.generation).unwrap();
                });
                observed
            });
            if owed && !retry {
                recover_pending_terminal_handoffs(
                    &state,
                    if restarted {
                        HandoffRecovery::Startup
                    } else {
                        HandoffRecovery::Maintenance
                    },
                )
                .await;
            } else {
                let response = Box::pin(acp_disable(
                    State(state.clone()),
                    Path(row.id.clone()),
                    Default::default(),
                ))
                .await
                .into_response();
                let status = response.status();
                if changed {
                    assert_eq!(status, StatusCode::CONFLICT, "{case}");
                    assert_eq!(
                        response.headers()[crate::daemon::ERROR_CODE_HEADER],
                        "plugins_changed",
                        "{case}"
                    );
                    assert_eq!(
                        response.headers()[axum::http::header::CONTENT_TYPE],
                        "text/plain; charset=utf-8",
                        "{case}"
                    );
                    let body = axum::body::to_bytes(response.into_body(), 8192).await?;
                    assert_eq!(&body[..], b"The agent setup changed since this Session's first start was approved. Start the Session explicitly to approve the current setup.", "{case}");
                } else if !status.is_success() {
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
                    anyhow::bail!("{case}: {status}: {}", String::from_utf8_lossy(&body));
                }
            }
            state.runtime.work.drain().await;
            let current = storage
                .load()?
                .into_iter()
                .find(|r| r.id == row.id)
                .unwrap();
            if !changed && !restarted && !reload_at_birth {
                assert!(
                    crate::tmux::Session::from_name(&name).exists_live(),
                    "{case}"
                );
                assert!(current.terminal_handoff.is_none(), "{case}");
                assert!(initial_launch::pending(&row.id)?.is_none(), "{case}");
                assert_eq!(
                    current.lifecycle_generation,
                    row.lifecycle_generation + if owed { 3 } else { 2 },
                    "{case}"
                );
                continue;
            }
            #[cfg(debug_assertions)]
            if let Some(mut gate) = birth_gate {
                assert_eq!(gate.try_recv()?, current.lifecycle_generation, "{case}");
                assert_eq!(
                    initial_launch::pending(&row.id)?,
                    Some(initial_launch::Admission {
                        generation: current.lifecycle_generation,
                        acceptance,
                    }),
                    "{case}"
                );
            }
            if !reload_at_birth {
                assert_eq!(std::fs::read(&journal_path)?, journal, "{case}");
            }
            assert_eq!(current.pending_initial_turn, Some(initial_turn), "{case}");
            assert_eq!(
                serde_json::to_value(&current.queued_prompts)?,
                queue,
                "{case}"
            );
            assert_eq!(current.status, Status::Stopped, "{case}");
            let reclaimed_metadata = matches!(stage, Some(RetirementPending | TerminalCommitOwed));
            assert_eq!(
                current.lifecycle_generation,
                before.lifecycle_generation
                    + u64::from(reclaimed_metadata)
                    + 2 * u64::from(reload_at_birth),
                "{case}"
            );
            assert_eq!(
                current.runtime,
                if owed {
                    View::Terminal
                } else {
                    View::Structured
                },
                "{case}"
            );
            assert!(current.terminal_handoff.is_none(), "{case}");
            assert!(current.lifecycle_reservation.is_none(), "{case}");
            assert!(
                !crate::tmux::Session::from_name(&name).exists_live(),
                "{case}"
            );
            let events = state.acp_event_store.replay_from(&row.id, 0)?;
            assert!(events.iter().any(|stored| stored.seq == sentinel), "{case}");
            if owed {
                assert!(
                    events.iter().any(|stored| matches!(&*stored.event,
                        crate::acp::Event::AgentStartupError { message, .. }
                            if message.contains("agent setup changed")
                    )),
                    "{case}"
                );
            }
            if fail_adoption {
                assert!(
                    !state
                        .canonical_metadata
                        .read()
                        .await
                        .profiles
                        .iter()
                        .any(|profile| profile.name == "default"),
                    "removal adoption was interrupted"
                );
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
            }
            if owed && !retry {
                // Recovering the switch never approved launch. The explicit request can now.
                let response = if restarted || reload_at_birth {
                    Box::pin(crate::server::api::sessions::start_session(
                        State(state.clone()),
                        Path(row.id.clone()),
                        axum::http::HeaderMap::new(),
                        None,
                        Ok(None),
                    ))
                    .await
                    .into_response()
                } else {
                    Box::pin(crate::server::api::sessions::restart_session(
                        State(state.clone()),
                        Path(row.id.clone()),
                        axum::http::HeaderMap::new(),
                        Ok(None),
                    ))
                    .await
                };
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
                assert!(
                    status.is_success(),
                    "{case}: {status}: {}",
                    String::from_utf8_lossy(&body)
                );
                assert!(initial_launch::pending(&row.id)?.is_none(), "{case}");
                assert!(
                    crate::tmux::Session::from_name(&name).exists_live(),
                    "{case}"
                );
                state.runtime.work.drain().await;
            }
            drop(registry);
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn disable_retires_a_pending_handshake_before_publishing_terminal() -> anyhow::Result<()>
    {
        pending_handshake_handoff(false).await
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn pane_created_during_retirement_refuses_adoption_on_retry() -> anyhow::Result<()> {
        pending_handshake_handoff(true).await
    }

    #[cfg(unix)]
    async fn pending_handshake_handoff(create_external_pane: bool) -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::{test_support::FakeProcessControl, ProcessControl};
        use crate::process::worker_registry;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().unwrap();
        let original_birth = crate::process::process_birth_identity(pid)?
            .expect("owned child has a live process birth identity");
        let fingerprint = crate::process::process_birth_fingerprint(&original_birth);
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(pid);
        let project = tempfile::tempdir()?;
        let mut row = Instance::new("pending terminal handoff", project.path().to_str().unwrap());
        row.runtime = View::Structured;
        row.source_profile = "default".into();
        row.command = "sleep 60".into();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&row.id, &row.title),
        );
        let (state, gate, spawner, lease, deleted) =
            pending_handoff(&row, pid, control.clone(), Some(original_birth)).await;
        let original = lease
            .spawned_runner()
            .expect("the original producer recorded its proof");
        assert_eq!(original.pid, pid);
        assert_eq!(original.generation, lease.epoch());
        assert_eq!(original.birth_fingerprint, Some(fingerprint));
        assert_eq!(
            crate::acp::runner_lifecycle::RunnerIdentity::from_record(
                &worker_registry::load_strict(&row.id)?.unwrap(),
            ),
            original,
        );
        let enabled = acp_enable(State(state.clone()), Path(row.id.clone()))
            .await
            .into_response();
        assert_eq!(enabled.status(), StatusCode::OK);
        assert!(enabled
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        let sampled = worker_registry::load(&row.id)?.unwrap();
        assert!(
            worker_registry::is_record_live(&sampled),
            "the pre-handoff repair sample is genuinely live"
        );
        let peer = Instance::new(
            "peer committed during startup",
            project.path().to_str().unwrap(),
        );
        let storage = crate::session::Storage::new_unwatched(&row.source_profile)?;
        storage.update(|rows, _| {
            rows.push(peer.clone());
            Ok(())
        })?;
        let disabling = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            Default::default(),
        );
        tokio::pin!(disabling);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    response = &mut disabling => panic!("disable answered before retirement: {}", response.into_response().status()),
                    _ = tokio::task::yield_now() => {
                        if state.acp_supervisor.test_cancel_requested(&lease) { break; }
                    }
                }
            }
        }).await?;
        let transition = state.instance_lock(&row.id).await;
        assert!(
            transition.try_lock().is_err(),
            "handoff still owns the view exclusion"
        );
        let during_epoch = state.mutation_epoch.load(Ordering::SeqCst);
        let during_metadata = state.canonical_metadata.read().await.clone();
        crate::server::reload::reload_state_instances_from_disk(
            &state,
            (storage.load()?).into(),
            vec![(sampled.clone(), "gated-native-session".into())],
            crate::server::state::StatusSource::DiskOnly,
            during_epoch,
            Ok(during_metadata),
            Default::default(),
        )
        .await;
        assert!(
            state
                .instances
                .read()
                .await
                .iter()
                .find(|session| session.id == row.id)
                .unwrap()
                .is_structured(),
            "reload respects the actual pending handoff exclusion"
        );
        assert!(storage
            .load()?
            .iter()
            .find(|session| session.id == row.id)
            .unwrap()
            .is_structured());
        assert!(storage
            .load()?
            .iter()
            .find(|session| session.id == row.id)
            .unwrap()
            .lifecycle_reservation
            .is_some());
        gate.open.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                response = &mut disabling => panic!(
                    "disable answered before physical retirement: {}",
                    response.into_response().status(),
                ),
                _ = control.terminated() => {}
            }
        })
        .await?;
        assert!(control.signals().contains(&(pid, "TERM")));
        assert!(
            child.try_wait()?.is_none(),
            "the original child still executes before physical retirement"
        );
        assert!(futures_util::poll!(&mut disabling).is_pending());
        let external_pane = if create_external_pane {
            let name = crate::tmux::Session::generate_name(&row.id, &row.title);
            let mut args: Vec<String> = ["new-session", "-d", "-s", &name, "sleep 600"]
                .map(String::from)
                .into();
            crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
            assert!(crate::tmux::tmux_command().args(&args).status()?.success());
            let pane = crate::tmux::first_pane_id(&name).expect("external pane exists");
            Some((name, pane))
        } else {
            None
        };
        child.start_kill()?;
        child.wait().await?;
        control.exit(pid);
        let response = tokio::time::timeout(Duration::from_secs(10), disabling)
            .await?
            .into_response();
        if let Some((name, pane)) = external_pane {
            assert!(spawner.await?.is_err());
            assert!(worker_registry::load(&row.id)?.is_none());
            assert!(!state.acp_supervisor.is_owned(&row.id).await);
            let retry = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                Default::default(),
            )
            .await
            .into_response();
            for refusal in [response, retry] {
                assert_eq!(refusal.status(), StatusCode::CONFLICT);
                let body = axum::body::to_bytes(refusal.into_body(), 8192).await?;
                assert!(std::str::from_utf8(&body)?.contains("close it when safe"));
            }
            let stored = storage
                .load()?
                .into_iter()
                .find(|r| r.id == row.id)
                .unwrap();
            assert_eq!(stored.runtime, View::Terminal);
            let handoff = stored.terminal_handoff.unwrap();
            assert_eq!(handoff.stage, HandoffStage::TerminalLaunchOwed);
            assert!(handoff.launch.is_none());
            assert_eq!(
                crate::tmux::first_pane_id(&name).as_deref(),
                Some(pane.as_str())
            );
            return Ok(());
        }
        if response.status() != StatusCode::OK {
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            anyhow::bail!(
                "disable refused with {status}: {}",
                String::from_utf8_lossy(&body)
            );
        }
        let epoch = response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER]
            .to_str()?
            .to_owned();
        let revision = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
            .to_str()?
            .parse::<u64>()?;
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["view"], "terminal");
        assert!(
            spawner.await?.is_err(),
            "the pending structured launch was refused"
        );
        assert!(
            deleted.load(Ordering::SeqCst),
            "permanent cancellation deletes the late native transcript"
        );
        assert!(control.signals().contains(&(pid, "TERM")));
        assert!(
            !control.is_alive(crate::acp::runner_lifecycle::RunnerIdentity::from_record(
                &sampled,
            ))
        );
        assert!(worker_registry::load(&row.id)?.is_none());
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(epoch, snapshot.value.cursor.epoch);
        assert!(snapshot.value.cursor.revision >= revision);
        let terminal = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|session| session.id == row.id)
            .unwrap();
        assert_eq!(terminal.view, View::Terminal);
        assert!(terminal.lifecycle_generation > row.lifecycle_generation);
        let published_start = (
            terminal.lifecycle_generation,
            Status::from_api_str(&terminal.status),
        );
        assert!(terminal.lifecycle_reservation.is_none());
        assert_eq!(
            terminal.agent_pane.state,
            crate::session::PanePresence::Alive
        );
        assert_eq!(
            terminal.agent_pane.tmux_session.as_deref(),
            Some(crate::tmux::Session::generate_name(&row.id, &row.title).as_str())
        );
        assert!(
            snapshot
                .value
                .contents
                .sessions
                .iter()
                .any(|session| session.id == peer.id),
            "the complete committed profile was adopted"
        );
        let persisted = storage.load()?;
        let terminal = persisted
            .iter()
            .find(|session| session.id == row.id)
            .unwrap();
        assert_eq!(terminal.runtime, View::Terminal);
        assert!(terminal.lifecycle_generation > row.lifecycle_generation);
        let terminal_generation = terminal.lifecycle_generation;
        assert_eq!(
            published_start,
            (terminal.lifecycle_generation, Some(terminal.status)),
            "the receipt publishes the committed native start status and generation"
        );
        assert!(terminal.lifecycle_reservation.is_none());
        let epoch_before_reload = state.mutation_epoch.load(Ordering::SeqCst);
        let metadata = state.canonical_metadata.read().await.clone();
        crate::server::reload::reload_state_instances_from_disk(
            &state,
            (persisted).into(),
            vec![(sampled, "gated-native-session".into())],
            crate::server::state::StatusSource::DiskOnly,
            epoch_before_reload,
            Ok(metadata),
            Default::default(),
        )
        .await;
        assert!(
            !state
                .instances
                .read()
                .await
                .iter()
                .find(|session| session.id == row.id)
                .unwrap()
                .is_structured(),
            "a stale live sample cannot resurrect the retired structured runner"
        );
        assert!(!storage
            .load()?
            .iter()
            .find(|session| session.id == row.id)
            .unwrap()
            .is_structured());
        let idempotent = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            Default::default(),
        )
        .await
        .into_response();
        assert_eq!(idempotent.status(), StatusCode::OK);
        assert!(idempotent
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        assert_eq!(
            storage
                .load()?
                .iter()
                .find(|session| session.id == row.id)
                .unwrap()
                .lifecycle_generation,
            terminal_generation,
            "idempotent disable does not launch again"
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn disable_request_cancellation_preserves_runtime_owned_handoff() -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
        use crate::process::worker_registry;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        let project = tempfile::tempdir()?;
        let mut row = Instance::new(
            "cancelled terminal handoff",
            project.path().to_str().unwrap(),
        );
        row.runtime = View::Structured;
        row.source_profile = "default".into();
        row.command = "sleep 60".into();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&row.id, &row.title),
        );
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().expect("owned original runner");
        let birth =
            crate::process::process_birth_identity(pid)?.expect("owned original runner birth");
        let fingerprint = crate::process::process_birth_fingerprint(&birth);
        let mut control_child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let control_pid = control_child.id().expect("independent control process");
        let control_birth = crate::process::process_birth_identity(control_pid)?
            .expect("independent control process birth");
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(pid);
        let (state, gate, spawner, lease, deleted) =
            pending_handoff(&row, pid, control.clone(), Some(birth)).await;
        let original = lease
            .spawned_runner()
            .expect("the original producer recorded its proof");
        assert_eq!(original.pid, pid);
        assert_eq!(original.generation, lease.epoch());
        assert_eq!(original.birth_fingerprint, Some(fingerprint));
        assert_eq!(
            crate::acp::runner_lifecycle::RunnerIdentity::from_record(
                &worker_registry::load_strict(&row.id)?.unwrap(),
            ),
            original,
        );
        let storage = crate::session::Storage::open_unwatched("default")?;
        let mut peer = Instance::new("independent handoff row", project.path().to_str().unwrap());
        peer.source_profile = "default".into();
        storage.update(|rows, _| {
            rows.push(peer.clone());
            Ok(())
        })?;

        let mut disabling = tokio::spawn({
            let state = state.clone();
            let id = row.id.clone();
            async move {
                acp_disable(State(state), Path(id), Default::default())
                    .await
                    .into_response()
            }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                response = &mut disabling => panic!(
                    "disable answered before original-producer cancellation: {}",
                    response.expect("disable task must not panic").status(),
                ),
                _ = lease.cancellation().cancelled() => {}
            }
        })
        .await?;
        assert!(state.acp_supervisor.test_cancel_requested(&lease));
        let reserved = storage
            .load()?
            .into_iter()
            .find(|session| session.id == row.id)
            .unwrap();
        assert!(reserved.is_structured());
        let key = handoff_key(&reserved)?;
        assert!(reserved.lifecycle_reservation_is_owned(
            crate::session::LifecycleOperation::Launch,
            key.generation
        ));
        assert_eq!(
            reserved.terminal_handoff.as_ref().unwrap().stage,
            HandoffStage::RetirementPending
        );
        assert!(child.try_wait()?.is_none());
        assert!(!spawner.is_finished());
        disabling.abort();
        assert!(disabling.await.unwrap_err().is_cancelled());

        // Cancelling the HTTP waiter does not cancel admitted runtime work.
        let durable = storage
            .load()?
            .into_iter()
            .find(|session| session.id == row.id)
            .unwrap();
        assert!(durable.is_structured());
        assert_eq!(handoff_key(&durable)?, key);
        assert!(durable.lifecycle_reservation_is_owned(
            crate::session::LifecycleOperation::Launch,
            key.generation
        ));
        assert!(crate::session::try_acquire_terminal_handoff_driver(&row.id)?.is_none());
        let pending = tokio::time::timeout(
            Duration::from_secs(5),
            acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                Default::default(),
            ),
        )
        .await?
        .into_response();
        assert_eq!(pending.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!pending
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(
            snapshot
                .value
                .contents
                .sessions
                .iter()
                .find(|session| session.id == row.id)
                .unwrap()
                .view,
            View::Structured
        );

        gate.open.notify_one();
        tokio::time::timeout(Duration::from_secs(5), control.terminated()).await?;
        assert!(
            control.signals().contains(&(pid, "TERM")),
            "runtime-owned work continues after HTTP cancellation"
        );
        assert!(
            child.try_wait()?.is_none(),
            "no physical completion has happened yet"
        );
        let durable = storage
            .load()?
            .into_iter()
            .find(|session| session.id == row.id)
            .unwrap();
        assert!(durable.is_structured());
        assert_eq!(handoff_key(&durable)?, key);
        assert!(durable.lifecycle_reservation_is_owned(
            crate::session::LifecycleOperation::Launch,
            key.generation
        ));
        child.start_kill()?;
        child.wait().await?;
        control.exit(pid);
        assert!(tokio::time::timeout(Duration::from_secs(10), spawner)
            .await??
            .is_err());
        tokio::time::timeout(Duration::from_secs(10), state.runtime.work.drain()).await?;
        assert!(deleted.load(Ordering::SeqCst));
        assert!(worker_registry::load_strict(&row.id)?.is_none());
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
        assert!(state
            .acp_supervisor
            .capture_retirement(&row.id)?
            .lease
            .is_none());
        let stored = storage.load()?;
        let terminal = stored.iter().find(|session| session.id == row.id).unwrap();
        assert_eq!(terminal.runtime, View::Terminal);
        assert!(terminal.lifecycle_generation > key.generation);
        assert!(terminal.terminal_handoff.is_none());
        assert!(terminal.lifecycle_reservation.is_none());
        let persisted_peer = stored.iter().find(|session| session.id == peer.id).unwrap();
        assert_eq!(persisted_peer.title, peer.title);
        assert_eq!(persisted_peer.runtime, peer.runtime);
        assert_eq!(
            persisted_peer.lifecycle_generation,
            peer.lifecycle_generation
        );
        assert!(persisted_peer.terminal_handoff.is_none());
        assert!(persisted_peer.lifecycle_reservation.is_none());
        assert!(control
            .signals()
            .iter()
            .all(|(signalled, _)| *signalled == pid));
        assert!(
            control_child.try_wait()?.is_none(),
            "the independent process must remain alive"
        );
        assert_eq!(
            crate::process::process_birth_identity(control_pid)?,
            Some(control_birth)
        );

        let response = tokio::time::timeout(
            Duration::from_secs(10),
            acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                Default::default(),
            ),
        )
        .await?
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let epoch = response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER]
            .to_str()?
            .to_owned();
        let revision = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
            .to_str()?
            .parse::<u64>()?;
        let body: serde_json::Value =
            serde_json::from_slice(&axum::body::to_bytes(response.into_body(), usize::MAX).await?)?;
        assert_eq!(body["view"], "terminal");
        let snapshot = state.runtime.snapshot(&state).await?;
        assert_eq!(snapshot.value.cursor.epoch, epoch);
        assert!(snapshot.value.cursor.revision >= revision);
        let terminal = snapshot
            .value
            .contents
            .sessions
            .iter()
            .find(|session| session.id == row.id)
            .unwrap();
        assert_eq!(terminal.view, View::Terminal);
        assert_eq!(
            terminal.agent_pane.state,
            crate::session::PanePresence::Alive
        );
        assert!(snapshot
            .value
            .contents
            .sessions
            .iter()
            .any(|session| session.id == peer.id
                && session.view == peer.runtime
                && session.lifecycle_generation == peer.lifecycle_generation));
        control_child.start_kill()?;
        control_child.wait().await?;
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn keep_handoff_resumes_late_original_native_sid_from_its_verified_store(
    ) -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::ProcessControl as _;
        use crate::server::managed::with_managed;
        use crate::session::ConversationProvenance;
        use std::time::Duration;
        with_managed(|scope| Box::pin(async move {
            crate::session::config::update_app_state(|state| state.has_acknowledged_agent_hooks = true).unwrap();
            let project = scope.tempdir();
            let selected_root = scope.tempdir();
            let selected = selected_root.path().canonicalize().unwrap();
            crate::session::config::update_config(|config| {
                config.session.agent_config_dir.insert(
                    "claude".into(),
                    selected.to_string_lossy().into_owned(),
                );
            }).unwrap();
            scope.save_environment(&["CLAUDE_CONFIG_DIR"]);
            std::env::set_var("CLAUDE_CONFIG_DIR", &selected);
            let initial_sid = "11111111-1111-4111-8111-111111111111";
            let final_sid = "22222222-2222-4222-8222-222222222222";
            let encoded = crate::session::capture::encode_claude_project_path(project.path().to_str().unwrap());
            let transcripts = selected.join("projects").join(&encoded);
            std::fs::create_dir_all(&transcripts).unwrap();
            let initial_bytes = format!(
                "{{\"sessionId\":\"{initial_sid}\",\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"original retained context\"}}}}\n");
            let final_bytes = format!(
                "{{\"sessionId\":\"{final_sid}\",\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"explicit original reset context\"}}}}\n");
            let initial_transcript = transcripts.join(format!("{initial_sid}.jsonl"));
            let final_transcript = transcripts.join(format!("{final_sid}.jsonl"));
            std::fs::write(&initial_transcript, &initial_bytes).unwrap();
            std::fs::write(&final_transcript, &final_bytes).unwrap();
            let default_transcripts = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
                .join(".claude/projects").join(&encoded);
            std::fs::create_dir_all(&default_transcripts).unwrap();
            std::fs::write(default_transcripts.join(format!("{final_sid}.jsonl")), b"wrong store\n").unwrap();
            let mut news = 0;
            let (config, native) = scope.native_peer(project.path().into(), "claude", "claude", move |request| {
                let id = request.get("id")?;
                match request["method"].as_str().unwrap() {
                    "initialize" => Some(serde_json::json!({"jsonrpc":"2.0","id":id,
                        "result":{"protocolVersion":1,"agentCapabilities":{}}})),
                    "session/new" => {
                        news += 1;
                        assert!(news <= 2, "handoff cannot create a replacement Native conversation");
                        Some(serde_json::json!({"jsonrpc":"2.0","id":id,
                            "result":{"sessionId":if news == 1 { initial_sid } else { final_sid }}}))
                    },
                    "session/cancel" => None,
                    other => panic!("Keep handoff cannot load, prompt, or reset another ACP actor: {other}"),
                }
            });
            let mut frames = scope.state.acp_events_tx.subscribe();
            let client = scope.spawn(config, "keep-real-original-store").await.unwrap();
            client.ready().await;
            let state = scope.state.clone();
            let id = client.id.clone();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if find_instance(&state, &id).await.is_some_and(|row| row.launch_is_finalized()) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }).await.expect("the actual creation finalizes before explicit Fresh");
            let creation = tokio::time::timeout(
                Duration::from_secs(10), state.session_service.prompt_submission(&id),
            ).await.expect("the original factory releases creation submission custody");
            drop(creation);
            let original = client.lease.spawned_runner().expect("real original runner birth");
            client.reset_session("clear").await.expect("explicit Fresh on the actual original");
            client.ready().await;
            let final_frame = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let frame = frames.recv().await.unwrap();
                    if frame.session_id == id && matches!(frame.event.as_ref(),
                        crate::acp::Event::AcpSessionAssigned { acp_session_id, connection_ready: true, native_subject: Some(_) }
                        if acp_session_id == final_sid)
                    {
                        break frame;
                    }
                }
            }).await.expect("the final assignment comes from its actual Native reset receipt");
            let before = find_instance(&state, &id).await.unwrap();
            let native_store = before.agent_session_binding.as_ref().unwrap().execution.clone().unwrap();
            assert_eq!(native_store.stores, vec![selected.clone()]);
            assert_eq!(before.acp_session_id.as_deref(), Some(final_sid));
            let pane_name = crate::tmux::Session::generate_name(&id, &before.title);
            let _terminal = crate::tmux::test_helpers::TmuxTestSession::from_name(pane_name.clone());
            let births = project.path().join("terminal-births");
            let resumed = project.path().join("resumed-native-transcript");
            let resumed_sid = project.path().join("resumed-native-sid");
            let quote = |path: &std::path::Path| crate::session::environment::shell_escape(path.to_str().unwrap());
            // This native fixture consumes the launch's actual selector and store.
            // It cannot succeed on a fresh launch or by echoing the expected test ID.
            let script = format!(
                "#!/bin/sh\nset -eu\ncase \"${{1-}}\" in\n  --help) printf '  -r, --resume <id>\\n'; exit 0 ;;\n  --version) printf '2.1.0 (Claude Code)\\n'; exit 0 ;;\nesac\nprintf x >> {}\nsid=\nwhile [ \"$#\" -gt 0 ]; do\n  case \"$1\" in\n    --resume) [ -z \"$sid\" ] || exit 90; shift; sid=$1 ;;\n  esac\n  shift\ndone\n[ -n \"$sid\" ] || exit 91\ntranscript=\"$CLAUDE_CONFIG_DIR/projects/{encoded}/$sid.jsonl\"\n[ -f \"$transcript\" ] || exit 92\ncp \"$transcript\" {}\nprintf '%s\\n' \"$sid\" > {}\nexec sleep 60\n",
                quote(&births), quote(&resumed), quote(&resumed_sid),
            );
            let command_root = scope.tempdir();
            let _claude = crate::session::test_support::install_login_shell_path_command(command_root.path(), "claude", &script);
            let set_failed_probe = |marked: bool| {
                let state = state.clone();
                let id = id.clone();
                tokio::task::spawn_blocking(move || {
                    let store = NativeHandoffStore::open(state, "test", None)?;
                    (&store as &dyn SessionStore).update(|rows, _| {
                        let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                        row.resume_probe_failed_sid = marked.then(|| final_sid.to_owned());
                        Ok(())
                    })
                })
            };
            set_failed_probe(true).await.unwrap().unwrap();
            for _ in 0..2 {
                let refusal = acp_disable(
                    State(state.clone()),
                    Path(id.clone()),
                    axum::body::Bytes::from_static(br#"{"conversation":"continue"}"#),
                ).await.into_response();
                assert_eq!(refusal.status(), StatusCode::CONFLICT);
                assert_eq!(refusal.headers()[crate::daemon::ERROR_CODE_HEADER], "managed_resume_refused");
                assert_eq!(refusal.headers()[crate::daemon::MANAGED_RESUME_CAUSE_HEADER], "previous_probe_failed");
                let (_, retained) = load_handoff_row(&state, "test", &id).await.unwrap();
                assert_eq!(retained.runtime, View::Structured);
                assert_eq!(retained.acp_session_id, before.acp_session_id);
                assert_eq!(retained.lifecycle_generation, before.lifecycle_generation);
                assert_eq!(retained.resume_probe_failed_sid.as_deref(), Some(final_sid));
                assert!(retained.terminal_handoff.is_none());
                assert!(retained.lifecycle_reservation.is_none());
                assert!(!births.exists());
                let lease = state.acp_supervisor.running_lease(&id).unwrap();
                assert_eq!(lease, client.lease);
                assert_eq!(lease.spawned_runner(), Some(original));
                assert!(crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(original));
            }
            set_failed_probe(false).await.unwrap().unwrap();
            // Delay the exact genuine publication, not a synthetic second assignment.
            // Establishment has already committed its semantic identity independently.
            let gate = crate::server::acp_events::pause_assignment_listener_for_test(&id, final_frame.seq);
            let baseline = state.acp_events_tx.receiver_count();
            let listener_state = state.clone();
            let listener = scope.spawn_helper(async move {
                crate::server::acp_events::acp_event_listener(listener_state).await;
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while state.acp_events_tx.receiver_count() <= baseline {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            state.acp_events_tx.send(final_frame).unwrap();
            tokio::time::timeout(Duration::from_secs(5), gate.arrived).await.unwrap().unwrap();
            let response = acp_disable(State(state.clone()), Path(id.clone()), Default::default()).await.into_response();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            if status != StatusCode::OK {
                let durable = crate::session::Storage::open_unwatched("test").unwrap().load().unwrap()
                    .into_iter().find(|row| row.id == id).unwrap();
                panic!("{}; stage={:?}; last_error={:?}; worker={:?}; original_constructor_completed={}",
                    String::from_utf8_lossy(&body),
                    durable.terminal_handoff.as_ref().map(|intent| intent.stage),
                    durable.last_error,
                    state.acp_supervisor.worker_state(&id).await,
                    client.lease.original_constructor_completed(),
                );
            }
            assert!(!crate::acp::runner_lifecycle::SystemProcessControl::default().is_alive(original));
            gate.release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(5), gate.applied).await.unwrap().unwrap();
            listener.abort();
            state.runtime.work.drain().await;
            tokio::time::timeout(Duration::from_secs(10), async {
                while !std::fs::read_to_string(&resumed_sid).is_ok_and(|sid| sid.trim() == final_sid) {
                    tokio::task::yield_now().await;
                }
            }).await.expect("the real terminal consumes the exact retained SID and store");
            assert_eq!(std::fs::read_to_string(&resumed).unwrap(), final_bytes);
            assert_eq!(std::fs::read_to_string(&initial_transcript).unwrap(), initial_bytes);
            assert_eq!(std::fs::read_to_string(&final_transcript).unwrap(), final_bytes);
            assert_eq!(std::fs::read(&births).unwrap(), b"x");
            let terminal = crate::session::Storage::open_unwatched("test").unwrap().load().unwrap()
                .into_iter().find(|row| row.id == id).unwrap();
            assert_eq!(terminal.runtime, View::Terminal);
            assert_eq!(terminal.agent_session_id.as_deref(), Some(final_sid));
            assert_eq!(terminal.agent_session_binding.as_ref().unwrap().provenance, ConversationProvenance::Observed);
            let (selected_sid, selected_execution) = terminal.selected_claude_conversation().unwrap();
            assert_eq!(selected_sid, final_sid);
            assert_eq!(selected_execution, &native_store);
            assert_eq!(selected_execution.exported_default_store, native_store.exported_default_store);
            assert!(terminal.terminal_handoff.is_none());
            assert!(terminal.lifecycle_reservation.is_none());
            assert!(crate::process::worker_registry::load_strict(&id).unwrap().is_none());
            assert!(!state.acp_supervisor.is_owned(&id).await);
            let pane = crate::tmux::test_helpers::only_pane_id(&pane_name);
            let terminal_pid = crate::tmux::test_helpers::pane_field(&pane, "#{pane_pid}").parse::<u32>().unwrap();
            let terminal_birth = crate::process::process_birth_identity(terminal_pid).unwrap().unwrap();
            assert_ne!(Some(crate::process::process_birth_fingerprint(&terminal_birth)), original.birth_fingerprint);
            assert_eq!(native.requests().iter().filter(|method| *method == "session/new").count(), 2,
                "only initial creation and the explicit reset may issue Native New");
            assert!(!native.requests().iter().any(|method| method == "session/load"));
            assert!(!native.requests().iter().any(|method| method == "session/prompt"));
        })).await;
        Ok(())
    }

    /// Drives a no-choice `Discard` through retirement and commit, answering the stored outcome
    /// as reserved and as retired.
    #[cfg(unix)]
    async fn retired_native_handoff_with_event_store(
        row: &Instance,
        event_store: Arc<crate::acp::event_store::EventStore>,
    ) -> anyhow::Result<(Arc<AppState>, [TerminalConversation; 2])> {
        use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().expect("owned original producer");
        let birth = crate::process::process_birth_identity(pid)?.expect("original producer birth");
        let fingerprint = crate::process::process_birth_fingerprint(&birth);
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(pid);
        let (state, gate, spawner, lease, deleted) = pending_handoff_with_event_store(
            row,
            pid,
            control.clone(),
            Some(birth),
            Some(event_store),
        )
        .await;
        let original = lease
            .spawned_runner()
            .expect("captured original physical producer");
        assert_eq!(original.pid, pid);
        assert_eq!(original.generation, lease.epoch());
        assert_eq!(original.birth_fingerprint, Some(fingerprint));
        assert_eq!(
            crate::acp::runner_lifecycle::RunnerIdentity::from_record(
                &crate::process::worker_registry::load_strict(&row.id)?.unwrap(),
            ),
            original
        );
        gate.open.notify_one();
        tokio::time::timeout(Duration::from_secs(5), spawner)
            .await??
            .expect("gated producer installs");
        let (native, expected) = load_handoff_row(&state, &row.source_profile, &row.id).await?;
        let driver =
            Arc::new(crate::session::try_acquire_terminal_handoff_driver(&row.id)?.unwrap());
        let capture = capture_handoff_reservation(&state, &native, &expected).await?;
        let floor = state.acp_event_store.highest_seq(&row.id)?;
        let owner = tokio::task::spawn_blocking(move || {
            reserve_handoff_in(
                native,
                &expected,
                HandoffContext::Discard,
                (None, false),
                floor,
                capture,
                driver,
            )
        })
        .await??;
        let key = owner.key.unwrap();
        let intent = crate::session::Storage::open_unwatched(&row.source_profile)?
            .load()?
            .into_iter()
            .find(|r| r.id == row.id)
            .unwrap()
            .terminal_handoff
            .unwrap();
        let reserved = handoff_outcome(intent.outcome);
        let mut target = state.acp_supervisor.capture_retirement(&row.id)?;
        intent.ensure_retirement_target(&row.id, &mut target)?;
        let stop_state = state.clone();
        let stop_id = row.id.clone();
        let stop_target = target.clone();
        let stopping = tokio::spawn(async move {
            stop_state
                .acp_supervisor
                .shutdown_captured_and_delete_and_wait(
                    &stop_id,
                    &stop_target,
                    Duration::from_secs(5),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), control.terminated()).await?;
        assert!(
            child.try_wait()?.is_none(),
            "signals alone cannot prove physical retirement"
        );
        child.start_kill()?;
        child.wait().await?;
        control.exit(pid);
        stopping.await??;
        assert!(deleted.load(Ordering::SeqCst));
        assert!(control
            .signals()
            .iter()
            .all(|(signalled, _)| *signalled == pid));
        let completed = intent.completed_runner(&row.id, &target)?;
        let final_seq = state.acp_event_store.highest_seq(&row.id)?;
        let save_id = row.id.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let _title = crate::session::acquire_session_title_lock(&save_id)?;
            let _lifecycle = owner
                .store()
                .storage()
                .acquire_instance_lifecycle_lock(&save_id)?;
            record_retired_handoff_in(owner.store(), &save_id, key, completed, final_seq)?;
            commit_terminal_in(owner.store(), &save_id, key)?;
            // Release exclusion before the owner's tracked exact-generation cleanup.
            drop(_lifecycle);
            drop(_title);
            drop(owner);
            Ok(())
        })
        .await??;
        state.acp_supervisor.acknowledge_retirement(&target)?;
        tokio::time::timeout(Duration::from_secs(5), state.runtime.work.drain()).await?;
        assert!(crate::process::worker_registry::load_strict(&row.id)?.is_none());
        assert!(state
            .acp_supervisor
            .capture_retirement(&row.id)?
            .lease
            .is_none());
        let retired = crate::session::Storage::open_unwatched(&row.source_profile)?
            .load()?
            .into_iter()
            .find(|r| r.id == row.id)
            .and_then(|r| r.terminal_handoff)
            .expect("the committed handoff is still owed");
        assert_eq!(retired.stage, HandoffStage::TerminalLaunchOwed);
        Ok((state, [reserved, handoff_outcome(retired.outcome)]))
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn unproven_terminal_birth_keeps_handoff_and_projection() -> anyhow::Result<()> {
        unproven_terminal_birth_at_recovery(None).await
    }

    #[cfg(unix)]
    async fn unproven_terminal_birth_at_recovery(
        recovery: Option<HandoffRecovery>,
    ) -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            crate::tmux::test_helpers::tmux_available(),
            "tmux is required"
        );
        let real_tmux = which::which("tmux")?;
        let root = tempfile::TempDir::with_prefix_in("aoe-", "/tmp")?;
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let _environment = crate::session::test_support::EnvGuard::unset(&[
            "HOME",
            "XDG_CONFIG_HOME",
            "CLAUDE_CONFIG_DIR",
        ])
        .and_set("HOME", root.path())
        .and_set("XDG_CONFIG_HOME", root.path().join(".config"))
        .and_set("CLAUDE_CONFIG_DIR", root.path().join(".claude"));
        let agent_pid_file = root.path().join("actual-host-agent.pid");
        let _agent = crate::session::test_support::install_login_shell_path_command(
            root.path(), "claude",
            &format!(
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$$\" > {}\nexec sleep 60\n",
                crate::session::environment::shell_escape_script_word(&agent_pid_file.to_string_lossy()),
            ),
        );
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.smart_rename = false;
        })?;
        let bin = root.path().join("tmux-bin");
        std::fs::create_dir(&bin)?;
        let shim = bin.join("tmux");
        let quote = crate::session::environment::shell_escape_script_word;
        std::fs::write(&shim, format!(
            "#!/bin/sh\nfor arg do\nif [ \"$arg\" = new-session ]; then {} \"$@\" >/dev/null; exit $?; fi\ndone\nexec {} \"$@\"\n",
            quote(&real_tmux.to_string_lossy()), quote(&real_tmux.to_string_lossy()),
        ))?;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
        let _path = crate::session::test_support::path_prepended(&bin);
        let mut source = Instance::new("unproven-terminal-handoff", root.path().to_str().unwrap());
        source.source_profile = "default".into();
        source.runtime = View::Structured;
        source.command = "claude".into();
        let name = crate::tmux::Session::generate_name(&source.id, &source.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        let peer =
            crate::tmux::test_helpers::TmuxTestSession::new("unrelated-preexisting-birth-peer");
        anyhow::ensure!(
            crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", peer.name(), "exec sleep 60"])
                .output()?
                .status
                .success(),
            "create a genuine unrelated pane before the launch"
        );
        let peer_pane = crate::tmux::test_helpers::only_pane_id(peer.name());
        crate::tmux::test_helpers::wait_for_pane_command(&peer_pane, "sleep");
        let peer_pid =
            crate::tmux::test_helpers::pane_field(&peer_pane, "#{pane_pid}").parse::<u32>()?;
        let peer_birth = crate::process::process_birth_identity(peer_pid)?.unwrap();
        let events = Arc::new(crate::acp::event_store::EventStore::open(
            &root.path().join("events.db"),
            100,
            Default::default(),
        )?);
        let (state, _) = retired_native_handoff_with_event_store(&source, events.clone()).await?;
        let sentinel = events.highest_seq(&source.id)? + 1;
        events.record(
            &source.id,
            sentinel,
            &crate::acp::Event::Stopped {
                reason: "projection sentinel".into(),
                initiator: None,
            },
            &crate::acp::event_sender::EventMetadata::history(),
        )?;
        let response = terminal_handoff_request(
            state.clone(),
            source.id.clone(),
            TerminalSwitchRequest::default(),
        )
        .await;
        let durable = crate::session::Storage::open_unwatched("default")?
            .load()?
            .into_iter()
            .find(|row| row.id == source.id)
            .unwrap();
        assert!(
            crate::tmux::Session::from_name(&name).exists_live(),
            "unproven birth must preserve the actual terminal"
        );
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            durable.terminal_handoff.as_ref().unwrap().stage,
            HandoffStage::TerminalLaunchOwed
        );
        assert!(
            events
                .replay_from(&source.id, 0)
                .unwrap()
                .iter()
                .any(|stored| stored.seq == sentinel),
            "unproven terminal ownership must not erase the retained projection"
        );
        assert!(
            durable.terminal_handoff.as_ref().unwrap().launch.is_some(),
            "the persisted pre-birth launch checkpoint is part of the recovery precondition"
        );
        if let Some(mode) = recovery {
            use crate::tmux::test_helpers::{only_pane_id, pane_field};
            let pane = only_pane_id(&name);
            crate::tmux::test_helpers::wait_for_pane_agent_command(&pane, &agent_pid_file, "sleep");
            let pid = pane_field(&pane, "#{pane_pid}").parse::<u32>()?;
            let birth = crate::process::process_birth_identity(pid)?
                .expect("the unproven terminal nevertheless has a real process birth");
            let storage = crate::session::Storage::open_unwatched("default")?;
            let recovered = if matches!(mode, HandoffRecovery::Startup) {
                let recovered =
                    crate::server::test_support::build_test_app_state_impl_with_event_store(
                        storage.load()?,
                        Vec::new(),
                        Vec::new(),
                        None,
                        Some(events.clone()),
                        |_| {},
                        |supervisor| supervisor,
                    );
                crate::server::test_support::refresh_canonical_metadata_for_test(&recovered).await;
                recovered
            } else {
                state
            };
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                recover_pending_terminal_handoffs(&recovered, mode),
            )
            .await?;
            let current = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert_eq!(
                current.terminal_handoff.as_ref().map(|intent| intent.stage),
                Some(HandoffStage::TerminalLaunchOwed),
                "prepared metadata and a live marker cannot replace the missing birth receipt"
            );
            assert!(
                events
                    .replay_from(&source.id, 0)?
                    .iter()
                    .any(|stored| stored.seq == sentinel),
                "recovery without a physical receipt must retain the projection"
            );
            assert_eq!(
                only_pane_id(&name),
                pane,
                "recovery must not replay the launch"
            );
            assert_eq!(crate::process::process_birth_identity(pid)?, Some(birth));
            recovered.runtime.work.drain().await;
        } else {
            state.runtime.work.drain().await;
            let storage = crate::session::Storage::open_unwatched("default")?;
            let old_key = handoff_key(&durable)?;
            let old_pane = crate::tmux::test_helpers::only_pane_id(&name);
            crate::tmux::test_helpers::wait_for_pane_agent_command(
                &old_pane,
                &agent_pid_file,
                "sleep",
            );
            let old_pid =
                crate::tmux::test_helpers::pane_field(&old_pane, "#{pane_pid}").parse::<u32>()?;
            let old_birth = crate::process::process_birth_identity(old_pid)?
                .expect("unproven birth still names a real live process");
            let (old_physical, _, _) =
                crate::tmux::utils::observe_pane(&name, &crate::tmux::TmuxCommandDeadline::new())?
                    .expect(
                    "physical original pane exists independently of its missing durable receipt",
                );
            storage.update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == source.id).unwrap();
                row.terminal_handoff.as_mut().unwrap().stage = HandoffStage::ProjectionCleanupOwed;
                Ok(())
            })?;
            let select_fresh = || async {
                if let Some(binary) = std::env::var_os("AOE_S1_OPERATOR_BINARY") {
                    let output = tokio::process::Command::new(binary)
                        .args([
                            "--profile",
                            "default",
                            "session",
                            "set-session-id",
                            source.id.as_str(),
                            "",
                        ])
                        .env(crate::tmux::TMUX_SOCKET_ENV, &old_physical.server.socket)
                        .output()
                        .await?;
                    anyhow::ensure!(
                        output.status.success(),
                        "matching normal CLI refused: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    Ok(())
                } else {
                    crate::server::api::set_session_id_for_test("default", &source.id, "", None)
                        .await
                }
            };
            assert!(select_fresh().await.is_err());
            assert!(crate::process::process_birth_is_live(old_pid, &old_birth)?);
            let refused = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert_eq!(handoff_key(&refused)?, old_key);
            assert_eq!(
                refused.terminal_handoff.as_ref().unwrap().stage,
                HandoffStage::ProjectionCleanupOwed
            );
            let renamed = "operator-moved-unproven-birth";
            let _renamed = crate::tmux::test_helpers::TmuxTestSession::from_name(renamed);
            anyhow::ensure!(
                crate::tmux::tmux_command()
                    .args(["rename-session", "-t", &name, renamed])
                    .output()?
                    .status
                    .success(),
                "rename the real unproven birth outside the AoE name prefix"
            );
            assert!(
                select_fresh().await.is_err(),
                "renaming a living unproven pane must not grant new target authority"
            );
            let unchanged = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert_eq!(handoff_key(&unchanged)?, old_key);
            assert_eq!(
                crate::tmux::test_helpers::pane_field(&old_pane, "#{pane_pid}"),
                old_pid.to_string()
            );
            assert!(crate::process::process_birth_is_live(old_pid, &old_birth)?);
            anyhow::ensure!(
                crate::tmux::tmux_command()
                    .args(["rename-session", "-t", renamed, &name])
                    .output()?
                    .status
                    .success(),
                "restore the same physical pane name before explicit operator close"
            );
            anyhow::ensure!(
                crate::tmux::tmux_command()
                    .args(["join-pane", "-s", &old_pane, "-t", &peer_pane])
                    .output()?
                    .status
                    .success(),
                "move the real unproven pane outside pane zero"
            );
            assert!(
                select_fresh().await.is_err(),
                "moving a living unproven pane must not grant new target authority"
            );
            let unmoved_target = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert_eq!(handoff_key(&unmoved_target)?, old_key);
            assert!(crate::process::process_birth_is_live(old_pid, &old_birth)?);
            drop(_path);
            anyhow::ensure!(
                crate::tmux::tmux_command()
                    .args(["kill-pane", "-t", &old_pane])
                    .output()?
                    .status
                    .success(),
                "operator must explicitly close the exact unproven pane"
            );
            assert!(crate::tmux::agent_pane_metadata_in(
                &crate::tmux::batch_pane_metadata()?,
                &source.id,
                &source.title
            )?
            .is_none());
            select_fresh().await?;
            let selected = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            let renewed = selected.terminal_handoff.as_ref().unwrap();
            assert_eq!(renewed.id, old_key.id);
            assert!(renewed.generation > old_key.generation);
            assert_eq!(renewed.target_generation, renewed.generation);
            assert_eq!(renewed.stage, HandoffStage::TerminalLaunchOwed);
            assert!(matches!(renewed.context, HandoffContext::Discard));
            assert!(renewed.launch.as_ref().unwrap().receipt.is_none());
            assert!(events
                .replay_from(&source.id, 0)?
                .iter()
                .any(|stored| stored.seq == sentinel));
            let response = terminal_handoff_request(
                state.clone(),
                source.id.clone(),
                TerminalSwitchRequest::default(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let completed = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert!(completed.terminal_handoff.is_none());
            assert!(completed.lifecycle_reservation.is_none());
            assert!(completed.lifecycle_generation > renewed.generation);
            let new_pane = crate::tmux::test_helpers::only_pane_id(&name);
            let (new_physical, _, _) =
                crate::tmux::utils::observe_pane(&name, &crate::tmux::TmuxCommandDeadline::new())?
                    .expect("new physical pane exists");
            let new_pid = new_physical.identity.pane_pid.expect("new pane PID");
            let new_birth = crate::process::process_birth_identity(new_pid)?
                .expect("new pane has a real process birth");
            assert_ne!(
                (&new_physical.server, &new_pane, new_pid, &new_birth),
                (&old_physical.server, &old_pane, old_pid, &old_birth),
                "bare pane IDs may be reused only on a different physical server or birth"
            );
            let repeat = terminal_handoff_request(
                state.clone(),
                source.id.clone(),
                TerminalSwitchRequest::default(),
            )
            .await;
            assert_eq!(repeat.status(), StatusCode::OK);
            assert_eq!(crate::tmux::test_helpers::only_pane_id(&name), new_pane);
            assert_eq!(
                crate::tmux::utils::observe_pane(&name, &crate::tmux::TmuxCommandDeadline::new(),)?
                    .unwrap()
                    .0,
                new_physical,
                "a repeated request must retain the actual new physical owner"
            );
            assert!(crate::process::process_birth_is_live(new_pid, &new_birth)?);
            assert!(events.replay_from(&source.id, 0)?.is_empty());
            assert_eq!(
                crate::tmux::test_helpers::only_pane_id(peer.name()),
                peer_pane
            );
            assert!(crate::process::process_birth_is_live(
                peer_pid,
                &peer_birth
            )?);
            state.runtime.work.drain().await;
        }
        Ok(())
    }

    /// The check promises a fresh start for such a launch, so the commit must not keep a resume.
    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn a_discard_onto_a_resume_less_launch_drops_the_asserted_resume() -> anyhow::Result<()> {
        let root = tempfile::TempDir::with_prefix_in("aoe-", "/tmp")?;
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let plugin = crate::plugin::registry::LoadedPlugin {
            manifest: toml::from_str(
                "id = \"aoe.takeover\"\nname = \"Takeover\"\nversion = \"1.0.0\"\n\
                 api_version = 75\n[[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude\"\n\
                 [agent_integrations.launch]\n",
            )?,
            enabled: true,
            trust: aoe_plugin_api::TrustLevel::Community,
            validation: crate::plugin::registry::ValidationState::Local,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: true,
        };
        let _registry = crate::plugin::install_test_registry(vec![plugin]);
        let mut source = Instance::new("resume-less", root.path().to_str().unwrap());
        source.source_profile = "default".into();
        source.runtime = View::Structured;
        source.command = "claude".into();
        source.resume_intent = ResumeIntent::Use("11111111-2222-3333-4444-555555555555".into());
        let events = Arc::new(crate::acp::event_store::EventStore::open(
            &root.path().join("events.db"),
            100,
            Default::default(),
        )?);
        retired_native_handoff_with_event_store(&source, events).await?;
        let stored = crate::session::Storage::open_unwatched("default")?.load()?;
        assert_eq!(stored[0].resume_intent, ResumeIntent::Cleared);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn durable_handoff_reconstruction_preserves_launch_and_checked_cleanup(
    ) -> anyhow::Result<()> {
        use futures_util::FutureExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        fn projection_counts(db: &rusqlite::Connection, id: &str) -> anyhow::Result<[i64; 4]> {
            let mut result = [0; 4];
            for (index, table) in [
                "acp_events",
                "acp_attachments",
                "acp_pending_attachments",
                "acp_rate_limit_budgets",
            ]
            .iter()
            .enumerate()
            {
                result[index] = db.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?1"),
                    [id],
                    |r| r.get(0),
                )?;
            }
            Ok(result)
        }
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|s| s.has_acknowledged_agent_hooks = true)?;
        for (owed, dead) in [
            (HandoffStage::TerminalLaunchOwed, false),
            (HandoffStage::TerminalLaunchOwed, true),
            (HandoffStage::ProjectionCleanupOwed, false),
        ] {
            use crate::session::initial_launch;
            let project = tempfile::tempdir()?;
            let db_path = project.path().join("original-events.db");
            let events = Arc::new(crate::acp::event_store::EventStore::open(
                &db_path,
                100,
                Default::default(),
            )?);
            let entered = project.path().join("hook-entered");
            let release = project.path().join("hook-release");
            let hooks = project.path().join("hook-count");
            let births = project.path().join("terminal-births");
            let exit_terminal = project.path().join("exit-terminal");
            let quote = |p: &std::path::Path| {
                format!("'{}'", p.display().to_string().replace('\'', "'\"'\"'"))
            };
            let hook = format!(
                "printf x >> {}; : > {}; while [ ! -e {} ]; do sleep 0.01; done",
                quote(&hooks),
                quote(&entered),
                quote(&release)
            );
            crate::session::config::update_config(|config| config.hooks.on_launch = vec![hook])?;
            let mut source =
                Instance::new("durable native handoff", project.path().to_str().unwrap());
            source.source_profile = "default".into();
            source.runtime = View::Structured;
            let terminal_tail = if dead {
                format!(
                    "while [ ! -e {} ]; do sleep 0.01; done",
                    quote(&exit_terminal)
                )
            } else {
                "exec sleep 60".into()
            };
            source.command = format!(
                "sh -c {}",
                quote(std::path::Path::new(&format!(
                    "printf x >> {}; {terminal_tail}",
                    quote(&births),
                )))
            );
            let pane_name = crate::tmux::Session::generate_name(&source.id, &source.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&pane_name);
            let (state, _) =
                retired_native_handoff_with_event_store(&source, events.clone()).await?;
            let storage = crate::session::Storage::open_unwatched("default")?;
            let mut stopped = Instance::new(
                "deliberately stopped control",
                project.path().to_str().unwrap(),
            );
            stopped.source_profile = "default".into();
            stopped.runtime = View::Terminal;
            stopped.status = Status::Stopped;
            storage.update(|rows, _| {
                rows.push(stopped.clone());
                Ok(())
            })?;
            state.instances.write().await.push(stopped.clone());
            let db = rusqlite::Connection::open(&db_path)?;
            for id in [&source.id, &stopped.id] {
                events.record(
                    id,
                    events.highest_seq(id)? + 1,
                    &crate::acp::Event::Stopped {
                        reason: "projection sentinel".into(),
                        initiator: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )?;
                db.execute("INSERT INTO acp_attachments (session_id, seq, attachment_id, kind, mime_type, name, data, created_at) VALUES (?1,1,'kept','image','image/png',NULL,X'01',0)", [id])?;
                db.execute("INSERT INTO acp_pending_attachments (session_id, ref_id, attachment_id, kind, mime_type, name, data, created_at) VALUES (?1,'ref','pending','image','image/png',NULL,X'02',0)", [id])?;
                db.execute("INSERT OR REPLACE INTO acp_rate_limit_budgets (session_id, spent, armed) VALUES (?1,2,1)", [id])?;
            }
            let counts = projection_counts(&db, &source.id)?;
            let control_counts = projection_counts(&db, &stopped.id)?;
            let (native, mut launch) = load_handoff_row(&state, "default", &source.id).await?;
            let key = handoff_key(&launch)?;
            assert_eq!(
                launch.terminal_handoff.as_ref().unwrap().stage,
                HandoffStage::TerminalLaunchOwed
            );
            let driver =
                Arc::new(crate::session::try_acquire_terminal_handoff_driver(&source.id)?.unwrap());
            let adoption_state = state.clone();
            let epoch = state.runtime.epoch().to_owned();
            let acceptance = initial_launch::Acceptance::capture(&epoch);
            initial_launch::record(&source.id, key.generation, &acceptance)?;
            let launching = tokio::task::spawn_blocking(move || -> anyhow::Result<Instance> {
                launch.start_terminal_handoff_in(
                    &native,
                    key,
                    &driver,
                    true,
                    ResumeAttemptPolicy::ExplicitTerminalHandoff,
                    &epoch,
                )?;
                assert!(launch.tmux_session()?.exists_live());
                // Reject canonical adoption after the physical terminal starts.
                crate::server::session_store::before_next_adoption_for_test(move || {
                    adoption_state
                        .canonical_metadata
                        .blocking_write()
                        .profiles
                        .retain(|profile| profile.name != "default");
                });
                let current_key = handoff_key(&launch)?;
                let identity = native.storage().bound_profile_identity()?;
                let error = (&native as &dyn SessionStore)
                    .update(|rows, _| {
                        let row = rows.iter_mut().find(|row| row.id == launch.id).unwrap();
                        matching_handoff(row, "default", identity, current_key)?.stage = owed;
                        Ok(())
                    })
                    .expect_err("missing committed profile must reject canonical adoption");
                assert!(error.is::<crate::session::SessionCommitApplied>());
                Ok(launch)
            });
            let held_checks = std::panic::AssertUnwindSafe(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !entered.exists() {
                        tokio::task::yield_now().await;
                    }
                })
                .await?;
                assert!(!launching.is_finished());
                assert!(!source.tmux_session()?.exists_live());
                let before = storage
                    .load()?
                    .into_iter()
                    .find(|row| row.id == source.id)
                    .unwrap();
                let live_key = handoff_key(&before)?;
                storage.update(|rows, _| {
                    let current = rows.iter_mut().find(|row| row.id == source.id).unwrap();
                    assert_eq!(handoff_key(current)?, live_key);
                    current.lifecycle_reservation.as_mut().unwrap().at =
                        crate::time::Timestamp::now()
                            - Instance::LIFECYCLE_RESERVATION_TTL
                            - crate::time::Duration::seconds(1);
                    Ok(())
                })?;
                // The blocked real host hook proves the live driver, not the marker age.
                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        recover_pending_terminal_handoffs(&state, HandoffRecovery::Maintenance),
                        recover_pending_terminal_handoffs(&state, HandoffRecovery::Startup),
                    );
                    use crate::daemon::{ApiErrorCode, SetSessionIdBody, RUNTIME_EPOCH_HEADER};
                    let mut headers = axum::http::HeaderMap::new();
                    headers.insert(
                        RUNTIME_EPOCH_HEADER,
                        axum::http::HeaderValue::from_static("test"),
                    );
                    let response = Box::pin(crate::server::api::set_resume_target(
                        State(state.clone()),
                        Path(source.id.clone()),
                        headers,
                        Some(axum::Extension(
                            crate::server::principal::Principal::LocalPeer { uid: 0 },
                        )),
                        None,
                        None,
                        Json(SetSessionIdBody {
                            expected_profile: "default".into(),
                            expected_title: before.title.clone(),
                            expected_created_at: before.created_at.to_rfc3339(),
                            expected_generation: before.lifecycle_generation,
                            expected_view: before.runtime,
                            session_id: "manual-native-id".into(),
                            store: None,
                        }),
                    ))
                    .await;
                    assert_eq!(
                        ApiErrorCode::from_headers(response.status(), response.headers(), false),
                        Some(ApiErrorCode::LifecycleLocked),
                    );
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
                let held = storage
                    .load()?
                    .into_iter()
                    .find(|row| row.id == source.id)
                    .unwrap();
                assert_eq!(handoff_key(&held)?, live_key);
                assert_eq!(
                    held.terminal_handoff.as_ref().unwrap().target_generation,
                    before.terminal_handoff.as_ref().unwrap().target_generation
                );
                assert_eq!(
                    held.terminal_handoff.as_ref().unwrap().stage,
                    HandoffStage::TerminalLaunchOwed
                );
                assert_eq!(std::fs::read(&hooks)?, b"x");
                assert!(!births.exists());
                assert!(crate::session::try_acquire_terminal_handoff_driver(&source.id)?.is_none());
                Ok::<_, anyhow::Error>(())
            })
            .catch_unwind()
            .await;
            std::fs::write(&release, b"release")?;
            let launched = tokio::time::timeout(Duration::from_secs(10), launching).await???;
            match held_checks {
                Ok(result) => result?,
                Err(panic) => std::panic::resume_unwind(panic),
            }
            state.runtime.work.drain().await;
            let persisted = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            let intent = persisted.terminal_handoff.as_ref().unwrap();
            assert_eq!(intent.id, key.id);
            assert_eq!(intent.stage, owed);
            intent.ensure_original_stopped(&source.id)?;
            let attempt_generation = intent
                .launch
                .as_ref()
                .expect("real launch checkpoint")
                .generation;
            let target_generation = intent.target_generation;
            let pane_id = crate::tmux::test_helpers::only_pane_id(&pane_name);
            let terminal_pid =
                crate::tmux::test_helpers::pane_field(&pane_id, "#{pane_pid}").parse::<u32>()?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !std::fs::metadata(&births).is_ok_and(|metadata| metadata.len() == 1) {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            let terminal_birth = crate::process::process_birth_identity(terminal_pid)?
                .expect("real terminal child birth");
            assert_eq!(std::fs::read(&births)?, b"x");
            assert_eq!(std::fs::read(&hooks)?, b"x");
            // Recreate the state left if approval consumption failed after proven birth.
            initial_launch::record(&source.id, attempt_generation, &acceptance)?;
            let admission = initial_launch::Admission {
                generation: attempt_generation,
                acceptance,
            };
            let prompt = crate::session::PendingInitialTurn::for_test("Retained initial turn");
            let queued = crate::daemon::QueuedPromptEntry {
                id: "queued".into(),
                seq: 1,
                text: "Retained follow-up".into(),
                attachments: Vec::new(),
                created_at: crate::time::Timestamp::now().to_rfc3339(),
                origin_device: None,
                origin_plugin: None,
                origin_session: None,
                origin: Default::default(),
            };
            if dead {
                let set = crate::tmux::tmux_command()
                    .args(["set-option", "-w", "-t", &pane_id, "remain-on-exit", "on"])
                    .output()?;
                assert!(
                    set.status.success(),
                    "{}",
                    String::from_utf8_lossy(&set.stderr)
                );
                std::fs::write(&exit_terminal, b"exit")?;
                let pane = persisted.tmux_session()?;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !pane.is_pane_dead() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                assert_eq!(
                    Instance::ensure_terminal_handoff_pane_matches(
                        &pane_name,
                        handoff_key(&persisted)?,
                        intent.launch.as_ref().unwrap(),
                    )?,
                    crate::tmux::utils::PaneProbe::Dead
                );
                storage.update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == source.id).unwrap();
                    row.pending_initial_turn = Some(prompt.clone());
                    row.queued_prompts = vec![queued.clone()];
                    Ok(())
                })?;
            } else {
                db.execute_batch(&format!("CREATE TRIGGER refuse_handoff_delete BEFORE DELETE ON acp_rate_limit_budgets WHEN OLD.session_id = '{}' BEGIN SELECT RAISE(ABORT, 'durable handoff cleanup blocked'); END;", source.id))?;
            }
            drop(launched);
            drop(events);
            drop(state);
            let mut rows = storage.load()?;
            for row in &mut rows {
                row.source_profile = "default".into();
            }
            let new_events = Arc::new(crate::acp::event_store::EventStore::open(
                &db_path,
                100,
                Default::default(),
            )?);
            let structured_launches = Arc::new(AtomicUsize::new(0));
            let launches = structured_launches.clone();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_, _| {
                launches.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Err(crate::acp::acp_client::AcpError::Spawn(
                        "unexpected structured launch during terminal recovery".into(),
                    ))
                })
            });
            let recovered = crate::server::test_support::build_test_app_state_impl_with_event_store(
                rows,
                Vec::new(),
                Vec::new(),
                None,
                Some(new_events.clone()),
                |_| {},
                |supervisor| supervisor.with_launcher(launcher),
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&recovered).await;
            assert_ne!(recovered.runtime.epoch(), admission.acceptance.daemon_epoch);
            if dead {
                recovered.acp_supervisor.hydrate_seqs([(
                    source.id.clone(),
                    new_events.highest_seq_checked(&source.id)?,
                )]);
                tokio::time::timeout(
                    Duration::from_secs(10),
                    recover_pending_terminal_handoffs(&recovered, HandoffRecovery::Startup),
                )
                .await?;
                recovered.runtime.work.drain().await;
                let stopped = storage
                    .load()?
                    .into_iter()
                    .find(|row| row.id == source.id)
                    .unwrap();
                assert_eq!(stopped.status, Status::Stopped);
                assert!(stopped.terminal_handoff.is_none());
                assert!(stopped.lifecycle_reservation.is_none());
                assert_eq!(stopped.pending_initial_turn, Some(prompt));
                assert_eq!(stopped.queued_prompts, vec![queued]);
                assert_eq!(initial_launch::pending(&source.id)?, Some(admission));
                let history = new_events.replay_from(&source.id, 0)?;
                assert!(history.iter().any(|row| matches!(&*row.event,
                    crate::acp::Event::Stopped { reason, .. } if reason == "projection sentinel"
                )));
                assert!(history.iter().any(|row| matches!(&*row.event,
                    crate::acp::Event::AgentStartupError { message, .. }
                        if message == &initial_launch::Refused::ChangedSetup.to_string()
                )));
                assert_eq!(crate::tmux::test_helpers::only_pane_id(&pane_name), pane_id);
                assert!(stopped.tmux_session()?.is_pane_dead());
                assert_eq!(std::fs::read(&hooks)?, b"x");
                assert_eq!(std::fs::read(&births)?, b"x");
                assert_eq!(structured_launches.load(Ordering::SeqCst), 0);
                continue;
            }
            if owed == HandoffStage::TerminalLaunchOwed {
                let marker = crate::tmux::env::AOE_TERMINAL_HANDOFF_ID_KEY;
                let wrong_id = uuid::Uuid::new_v4().to_string();
                assert!(crate::tmux::tmux_command()
                    .args(["set-environment", "-t", &pane_name, marker, &wrong_id,])
                    .output()?
                    .status
                    .success());
                tokio::time::timeout(
                    Duration::from_secs(10),
                    recover_pending_terminal_handoffs(&recovered, HandoffRecovery::Startup),
                )
                .await?;
                let refused = storage
                    .load()?
                    .into_iter()
                    .find(|row| row.id == source.id)
                    .unwrap();
                assert_eq!(refused.terminal_handoff.as_ref().unwrap().id, key.id);
                assert_eq!(refused.terminal_handoff.as_ref().unwrap().stage, owed);
                assert_eq!(
                    initial_launch::pending(&source.id)?,
                    Some(admission.clone())
                );
                assert_eq!(projection_counts(&db, &source.id)?, counts);
                assert_eq!(crate::tmux::test_helpers::only_pane_id(&pane_name), pane_id);
                assert_eq!(
                    crate::process::process_birth_identity(terminal_pid)?,
                    Some(terminal_birth.clone())
                );
                assert_eq!(std::fs::read(&hooks)?, b"x");
                assert_eq!(std::fs::read(&births)?, b"x");
                assert!(crate::tmux::tmux_command()
                    .args([
                        "set-environment",
                        "-t",
                        &pane_name,
                        marker,
                        &key.id.to_string(),
                    ])
                    .output()?
                    .status
                    .success());
            }
            tokio::time::timeout(
                Duration::from_secs(10),
                recover_pending_terminal_handoffs(&recovered, HandoffRecovery::Startup),
            )
            .await?;
            let pending = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            let pending_intent = pending
                .terminal_handoff
                .as_ref()
                .expect("SQL failure keeps durable debt");
            assert_eq!(pending_intent.id, key.id);
            assert_eq!(pending_intent.stage, HandoffStage::ProjectionCleanupOwed);
            assert_eq!(
                pending_intent.launch.as_ref().unwrap().generation,
                attempt_generation
            );
            assert_eq!(pending_intent.target_generation, target_generation);
            assert_eq!(
                projection_counts(&db, &source.id)?,
                counts,
                "last-table SQL failure rolls back every earlier DELETE"
            );
            assert_eq!(crate::tmux::test_helpers::only_pane_id(&pane_name), pane_id);
            assert_eq!(
                crate::process::process_birth_identity(terminal_pid)?,
                Some(terminal_birth.clone())
            );
            assert_eq!(std::fs::read(&hooks)?, b"x");
            assert_eq!(std::fs::read(&births)?, b"x");
            let unavailable = acp_disable(
                State(recovered.clone()),
                Path(source.id.clone()),
                Default::default(),
            )
            .await
            .into_response();
            assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!unavailable
                .headers()
                .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
            assert_eq!(projection_counts(&db, &source.id)?, counts);
            db.execute_batch("DROP TRIGGER refuse_handoff_delete")?;
            let before_wait = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            let registry = crate::process::worker_registry::try_registry_lock(&source.id)?
                .expect("hold final handoff registry");
            let (waiting, observed) = tokio::sync::oneshot::channel();
            *HANDOFF_REGISTRY_WAIT_OBSERVED.lock().unwrap() = Some(waiting);
            let driver =
                Arc::new(crate::session::try_acquire_terminal_handoff_driver(&source.id)?.unwrap());
            let finishing = drive_terminal_handoff(
                recovered.clone(),
                HandoffTarget {
                    id: source.id.clone(),
                    profile: source.source_profile.clone(),
                    intent_id: key.id,
                },
                None,
                None,
                driver,
                false,
                ResumeAttemptPolicy::Automatic,
            );
            tokio::pin!(finishing);
            tokio::select! {
                result = &mut finishing => panic!("handoff did not await its registry: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(3), observed) => result??,
            }
            let awaiting = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert_eq!(handoff_key(&awaiting)?, handoff_key(&before_wait)?);
            let awaiting_intent = awaiting.terminal_handoff.as_ref().unwrap();
            assert_eq!(awaiting_intent.id, key.id);
            assert_eq!(awaiting_intent.stage, HandoffStage::ProjectionCleanupOwed);
            assert_eq!(awaiting_intent.target_generation, target_generation);
            assert_eq!(
                awaiting_intent.launch.as_ref().unwrap().generation,
                attempt_generation
            );
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if let Some(guard) = storage.try_acquire_instance_lifecycle_lock(&source.id)? {
                        drop(guard);
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("registry observation must leave the lifecycle lock acquirable")?;
            let title_id = source.id.clone();
            tokio::time::timeout(
                Duration::from_secs(1),
                tokio::task::spawn_blocking(move || {
                    crate::session::acquire_session_title_lock(&title_id).map(drop)
                }),
            )
            .await???;
            assert_eq!(crate::tmux::test_helpers::only_pane_id(&pane_name), pane_id);
            assert_eq!(
                crate::process::process_birth_identity(terminal_pid)?,
                Some(terminal_birth.clone())
            );
            assert_eq!(structured_launches.load(Ordering::SeqCst), 0);
            assert_eq!(projection_counts(&db, &source.id)?, counts);
            assert_eq!(std::fs::read(&births)?, b"x");
            drop(registry);
            tokio::time::timeout(Duration::from_secs(10), finishing).await??;
            let complete = storage
                .load()?
                .into_iter()
                .find(|row| row.id == source.id)
                .unwrap();
            assert!(complete.terminal_handoff.is_none());
            assert!(complete.lifecycle_reservation.is_none());
            assert_ne!(complete.status, Status::Stopped);
            assert_eq!(
                initial_launch::pending(&source.id)?,
                if owed == HandoffStage::TerminalLaunchOwed {
                    None
                } else {
                    Some(admission)
                }
            );
            assert_eq!(projection_counts(&db, &source.id)?, [0; 4]);
            assert_eq!(projection_counts(&db, &stopped.id)?, control_counts);
            assert_eq!(new_events.highest_seq(&source.id)?, 0);
            assert_eq!(structured_launches.load(Ordering::SeqCst), 0);
            assert_eq!(crate::tmux::test_helpers::only_pane_id(&pane_name), pane_id);
            assert_eq!(
                crate::process::process_birth_identity(terminal_pid)?,
                Some(terminal_birth)
            );
            assert_eq!(std::fs::read(&hooks)?, b"x");
            assert_eq!(std::fs::read(&births)?, b"x");
            let control = storage
                .load()?
                .into_iter()
                .find(|row| row.id == stopped.id)
                .unwrap();
            assert_eq!(control.runtime, stopped.runtime);
            assert_eq!(control.status, stopped.status);
            assert_eq!(control.lifecycle_generation, stopped.lifecycle_generation);
            assert!(control.terminal_handoff.is_none());
            assert!(!stopped.tmux_session()?.exists_live());
            let generation = complete.lifecycle_generation;
            let response = acp_disable(
                State(recovered.clone()),
                Path(source.id.clone()),
                Default::default(),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(response
                .headers()
                .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
            assert_eq!(
                storage
                    .load()?
                    .into_iter()
                    .find(|row| row.id == source.id)
                    .unwrap()
                    .lifecycle_generation,
                generation
            );
            assert_eq!(std::fs::read(&hooks)?, b"x");
            assert_eq!(std::fs::read(&births)?, b"x");
            recovered.runtime.work.drain().await;
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn disable_refuses_success_and_retains_unproven_retirement() -> anyhow::Result<()> {
        use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
        use crate::process::worker_registry;
        use std::time::Duration;
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        let project = tempfile::tempdir()?;
        let mut row = Instance::new(
            "unproven terminal handoff",
            project.path().to_str().unwrap(),
        );
        row.runtime = View::Structured;
        row.source_profile = "default".into();
        row.command = "sleep 60".into();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&row.id, &row.title),
        );
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().expect("owned original runner");
        let birth =
            crate::process::process_birth_identity(pid)?.expect("owned original runner birth");
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(pid);
        let fingerprint = crate::process::process_birth_fingerprint(&birth);
        let (state, gate, spawner, lease, _) =
            pending_handoff(&row, pid, control.clone(), Some(birth)).await;
        let original = lease
            .spawned_runner()
            .expect("the original producer recorded its proof");
        assert_eq!(original.pid, pid);
        assert_eq!(original.generation, lease.epoch());
        assert_eq!(original.birth_fingerprint, Some(fingerprint));
        assert_eq!(
            crate::acp::runner_lifecycle::RunnerIdentity::from_record(
                &worker_registry::load_strict(&row.id)?.unwrap(),
            ),
            original,
        );
        let disabling = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            Default::default(),
        );
        tokio::pin!(disabling);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    response = &mut disabling => panic!("disable answered before cancellation: {}", response.into_response().status()),
                    _ = tokio::task::yield_now() => {
                        if state.acp_supervisor.test_cancel_requested(&lease) { break; }
                    }
                }
            }
        }).await?;
        gate.open.notify_one();
        let response = tokio::time::timeout(Duration::from_secs(12), disabling)
            .await
            .unwrap_or_else(|_| panic!(
                "unproven original retirement exceeded its deadline; constructor_completed={}; spawned_runner={:?}",
                lease.original_constructor_completed(), lease.spawned_runner(),
            ))
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response
            .headers()
            .contains_key(crate::daemon::RUNTIME_REVISION_HEADER));
        assert!(state.acp_supervisor.is_owned(&row.id).await);
        assert!(matches!(
            state.acp_supervisor.forget_session(&row.id),
            Err(SupervisorError::TeardownPending(_))
        ));
        assert!(worker_registry::load(&row.id)?.is_some());
        assert!(control.signals().contains(&(pid, "KILL")));
        assert!(
            child.try_wait()?.is_none(),
            "the unretired original remains physically alive"
        );
        assert!(spawner.await?.is_err());
        assert!(state
            .instances
            .read()
            .await
            .iter()
            .find(|session| session.id == row.id)
            .unwrap()
            .is_structured());
        let storage = crate::session::Storage::open_unwatched("default")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let durable = storage
                .load()?
                .into_iter()
                .find(|session| session.id == row.id)
                .unwrap();
            assert!(
                durable.is_structured(),
                "unproven retirement cannot publish Terminal"
            );
            if durable.lifecycle_reservation.is_none() {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "owned handoff token was not released"
            );
            tokio::task::yield_now().await;
        }
        child.start_kill()?;
        child.wait().await?;
        control.exit(pid);
        state.acp_supervisor.retry_pending_teardowns().await;
        assert!(!state.acp_supervisor.is_owned(&row.id).await);
        assert!(worker_registry::load(&row.id)?.is_none());
        let response = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            Default::default(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let rows = state.instances.read().await;
        let terminal = rows.iter().find(|session| session.id == row.id).unwrap();
        assert!(!terminal.is_structured());
        assert!(terminal.lifecycle_reservation.is_none());
        assert_eq!(
            terminal.agent_pane.state,
            crate::session::PanePresence::Alive
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn enable_spends_only_the_observed_terminal_generation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        crate::tmux::test_helpers::require_tmux!();
        for case in [
            "retained",
            "blank",
            "superseded",
            "overflow",
            "recreated",
            "source_sid",
            "choice",
            "provenance",
            "route",
            "import",
            "fork",
            "provider",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let project = tempfile::tempdir().unwrap();
            let mut row = Instance::new(case, project.path().to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = View::Terminal;
            row.status = Status::Stopped;
            row.tool = "claude".into();
            row.agent_name = Some("claude".into());
            row.acp_session_id = Some("retained-terminal-enable".into());
            if case == "blank" {
                row.acp_session_id = None;
            }
            row.mark_idle_dormant();
            row.lifecycle_generation = if case == "overflow" { u64::MAX } else { 14 };
            if matches!(case, "choice" | "provenance" | "route") {
                row.resume_intent = ResumeIntent::Use("selected".into());
                row.resume_binding = Some(crate::session::ConversationBinding {
                    session_id: "selected".into(),
                    execution: Some(crate::session::ExecutionBinding {
                        agent: "claude".into(),
                        stores: vec![project.path().join("selected-store")],
                        configuration: Vec::new(),
                        cwd: project.path().to_owned(),
                        cwd_filesystem: "host".into(),
                        filesystem: "host".into(),
                        exported_default_store: Some(false),
                    }),
                    provenance: crate::session::ConversationProvenance::Asserted,
                    transcript_path: None,
                });
            }
            let terminal = row.tmux_session().unwrap();
            let _terminal_guard =
                crate::tmux::test_helpers::TmuxTestSession::from_name(terminal.name());
            terminal
                .create(&row.project_path, Some("exec sleep 60"), "default")
                .unwrap();
            let pane = crate::tmux::test_helpers::only_pane_id(terminal.name());
            crate::tmux::test_helpers::wait_for_pane_command(&pane, "sleep");
            assert_eq!(
                crate::tmux::test_helpers::pane_field(&pane, "#{pane_dead}"),
                "0"
            );
            let terminal_pid = crate::tmux::test_helpers::pane_field(&pane, "#{pane_pid}")
                .parse::<u32>()
                .unwrap();
            let terminal_birth = crate::process::process_birth_identity(terminal_pid)
                .unwrap()
                .expect("the managed terminal is physically alive before the transition");
            let mut persisted = row.clone();
            match case {
                "superseded" => persisted.lifecycle_generation += 1,
                "recreated" => persisted.created_at += crate::time::Duration::seconds(1),
                "source_sid" => persisted.acp_session_id = Some("replacement".into()),
                "choice" => {
                    persisted.resume_intent = ResumeIntent::Use("replacement".into());
                    persisted.resume_binding.as_mut().unwrap().session_id = "replacement".into();
                }
                "provenance" => {
                    persisted.resume_binding.as_mut().unwrap().provenance =
                        crate::session::ConversationProvenance::Observed
                }
                "route" => {
                    persisted
                        .resume_binding
                        .as_mut()
                        .unwrap()
                        .execution
                        .as_mut()
                        .unwrap()
                        .exported_default_store = Some(true);
                    assert_eq!(row.resume_binding, persisted.resume_binding);
                }
                "import" => persisted.import_pending = Some(true),
                "fork" => persisted.fork_pending = Some("replacement-parent".into()),
                "provider" => persisted.agent_provider = Some("vertex".into()),
                _ => {}
            }
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![persisted.clone()],
            );
            let births = Arc::new(AtomicUsize::new(0));
            let calls = births.clone();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                Arc::new(move |_, _| {
                    let calls = calls.clone();
                    Box::pin(async move {
                        assert!(tokio::process::Command::new("true")
                            .status()
                            .await
                            .unwrap()
                            .success());
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err(crate::acp::acp_client::AcpError::Spawn(
                            "controlled post-admission launch failure".into(),
                        ))
                    })
                }),
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let mut working = row.clone();
            let namespace = state.profile_namespace.clone().read_owned().await;
            let result =
                commit_structured_view(&state, &mut working, None, "claude", namespace).await;
            let storage = crate::session::Storage::open_unwatched("default").unwrap();
            if case != "retained" {
                assert!(result.is_err(), "{case}");
                if matches!(
                    case,
                    "superseded"
                        | "recreated"
                        | "source_sid"
                        | "choice"
                        | "provenance"
                        | "route"
                        | "import"
                        | "fork"
                        | "provider"
                ) {
                    assert_eq!(result.unwrap_err().status(), StatusCode::CONFLICT, "{case}");
                }
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(
                    serde_json::to_value(&stored).unwrap(),
                    serde_json::to_value(&persisted).unwrap(),
                    "a changed source choice must remain untouched: {case}",
                );
                assert_eq!(
                    crate::tmux::test_helpers::only_pane_id(terminal.name()),
                    pane
                );
                assert_eq!(
                    crate::tmux::test_helpers::pane_field(&pane, "#{pane_dead}"),
                    "0"
                );
                assert_eq!(
                    crate::process::process_birth_identity(terminal_pid).unwrap(),
                    Some(terminal_birth),
                    "refusal must not kill or replace the original terminal: {case}",
                );
                continue;
            }
            let (import_terminal, mut reservation) = result.unwrap();
            assert!(
                !terminal.exists_live(),
                "the accepted transition terminates its real pane"
            );
            assert_eq!(working.runtime, View::Structured);
            assert_eq!(working.status, Status::Idle);
            assert!(!working.is_idle_dormant());
            assert_eq!(working.lifecycle_generation, row.lifecycle_generation + 1);
            assert!(
                state
                    .acp_supervisor
                    .begin_resume(
                        &row.id,
                        crate::acp::supervisor::ResumeKind::Spawn,
                        crate::process::worker_registry::ResumeAuthority::Automatic,
                    )
                    .await
                    .unwrap()
                    .is_none(),
                "the published structured row cannot admit a competing reconciler launch"
            );
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &row.id, true)
                    .await
                    .unwrap();
            let request = deferred_enable_request(
                &state,
                &working,
                "claude".into(),
                None,
                import_terminal,
                exclusion,
                &mut reservation,
            )
            .await
            .expect("fresh enable target")
            .unwrap();
            assert!(state
                .acp_supervisor
                .spawn_inner(request, reservation)
                .await
                .is_err());
            assert_eq!(births.load(Ordering::SeqCst), 1);

            let response = crate::server::api::acp::shutdown_acp(
                State(state.clone()),
                Path(row.id.clone()),
                axum::extract::Query(Default::default()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let stopped = storage.load().unwrap().remove(0);
            assert!(stopped.lifecycle_generation > working.lifecycle_generation);
            let mut reservation = reserve_test_enable(&state, &row.id).await;
            let exclusion =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &row.id, true)
                    .await
                    .unwrap();
            assert!(deferred_enable_request(
                &state,
                &working,
                "claude".into(),
                None,
                false,
                exclusion,
                &mut reservation,
            )
            .await
            .is_none());
            let retained = storage.load().unwrap().remove(0);
            assert_eq!(
                (retained.lifecycle_generation, retained.status),
                (stopped.lifecycle_generation, Status::Stopped)
            );
            assert!(retained.is_idle_dormant());
            assert_eq!(births.load(Ordering::SeqCst), 1);
        }
    }

    /// An enable queued behind the transition lock must spawn on a provider
    /// switch that committed while it waited, not on the row it was queued with.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_queued_enable_spawns_on_the_live_provider() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("claude", "/tmp/aoe-queued-enable");
        inst.source_profile = "default".into();
        inst.runtime = View::Structured;
        inst.agent_name = Some("claude".to_string());
        inst.resume_intent = ResumeIntent::Use("retained-queued-enable".into());
        let id = inst.id.clone();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let (tx, mut routed) = tokio::sync::mpsc::unbounded_channel();
        let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, _id| {
            _ = tx.send(config.provider_routing);
            Box::pin(async {
                Err(crate::acp::acp_client::AcpError::Spawn(
                    "test launcher".into(),
                ))
            })
        });
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![inst.clone()],
            launcher,
        );

        let inst_lock = state.instance_lock(&id).await;
        let guard = inst_lock.lock().await;
        let reservation = reserve_test_enable(&state, &id).await;
        spawn_enabled_worker(
            state.clone(),
            inst.clone(),
            "claude".to_string(),
            None,
            false,
            reservation,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let (store, ()) = crate::server::session_store::NativeSessionStore::open_for_launch(
            state.clone(),
            &inst,
            (),
        )
        .await
        .unwrap();
        tokio::task::spawn_blocking(move || {
            use crate::session::SessionStore;
            store.commit(&mut |rows, _| {
                rows[0].agent_provider = Some("vertex".to_owned());
                Ok(())
            })
        })
        .await
        .unwrap()
        .unwrap();
        drop(guard);

        let routing = tokio::time::timeout(std::time::Duration::from_secs(10), routed.recv())
            .await
            .expect("the queued enable reached the launcher")
            .expect("launcher alive");
        assert!(
            routing.contains(&("CLAUDE_CODE_USE_VERTEX".to_string(), "1".to_string())),
            "{routing:?}"
        );
    }

    /// The policy changes after the first enable check, before the locked commit.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_switch_to_structured_rechecks_sandbox_required_before_stopping_the_terminal() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let home = crate::session::test_support::isolate_app_dir();
        let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let row = terminal_claude_conversation(home.path(), true);
        let pane = row.tmux_session().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(pane.name());
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", pane.name(), "sleep", "60"])
            .status()
            .unwrap()
            .success());
        let (state, launches) = state_recording_launches(row.clone()).await;
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        let mut working = row.clone();
        let namespace = state.profile_namespace.clone().read_owned().await;
        let refused = commit_structured_view(&state, &mut working, None, "claude", namespace)
            .await
            .expect_err("the policy turned on before the commit");
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        assert_eq!(
            refused.headers()[crate::daemon::ERROR_CODE_HEADER],
            "sandbox_required"
        );
        let stored = crate::session::Storage::open_unwatched("default")
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(stored.runtime, View::Terminal);
        assert_eq!(stored.lifecycle_generation, row.lifecycle_generation);
        assert!(launches.lock().unwrap().is_empty());
        assert!(pane.exists_live(), "the original terminal keeps running");
    }

    #[test]
    #[serial_test::serial]
    fn an_enable_imports_a_sandboxed_conversation_unless_its_transcript_is_missing() {
        use crate::session::config::container_config::sandbox_store_dir;
        for (case, readable, transcript, imported) in [
            ("missing", true, false, false),
            ("present", true, true, true),
            ("unreadable store", false, false, true),
        ] {
            let home = crate::session::test_support::isolate_app_dir();
            let mut row = terminal_claude_conversation(home.path(), false);
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            if readable {
                crate::session::test_support::admit_sandbox_store(&row);
            }
            if transcript {
                let store = sandbox_store_dir("claude", home.path(), None, &row.id);
                let workdir = row.container_workdir();
                let dir = store.unwrap().unwrap().join("projects").join(
                    crate::session::capture::encode_claude_project_path(&workdir),
                );
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(format!("{SWITCHED_SID}.jsonl")), b"{}\n").unwrap();
            }
            assert_eq!(
                structured_seed_for(&row, "claude", Some(SWITCHED_SID))
                    .0
                    .import_terminal,
                imported,
                "{case}",
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn switch_without_saved_conversation_commits_new_but_keeps_saved_load() {
        use crate::acp::establishment::{
            EstablishmentBlockReason, EstablishmentTarget, NativeEstablishmentOutcome,
            NativeEstablishmentReceipt, NativeReplayClosure,
        };

        let _app = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut fresh = Instance::new("first structured start", project.path().to_str().unwrap());
        fresh.source_profile = "default".into();
        fresh.runtime = View::Terminal;
        fresh.tool = "codex".into();
        fresh.terminal_scopes = Some(Vec::new());
        let terminal_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let terminal_binding = crate::session::ConversationBinding {
            session_id: terminal_id.into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "codex".into(),
                stores: vec![project.path().join("codex-home")],
                configuration: Vec::new(),
                cwd: project.path().to_path_buf(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        };
        fresh.agent_session_id = Some(terminal_id.into());
        fresh.agent_session_binding = Some(terminal_binding.clone());
        let mut retained = Instance::new("retained load", project.path().to_str().unwrap());
        retained.source_profile = fresh.source_profile.clone();
        retained.runtime = View::Terminal;
        retained.tool = fresh.tool.clone();
        retained.terminal_scopes = Some(Vec::new());
        retained.acp_session_id = Some("saved".into());
        let rows = vec![fresh.clone(), retained.clone()];
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_test_app_state(rows);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        for (mut row, saved) in [(retained, true), (fresh, false)] {
            let generation = row.lifecycle_generation;
            crate::acp::mcp_stamp::McpStamp::hold_for_test(&row.id).unwrap();
            let namespace = state.profile_namespace.clone().read_owned().await;
            let (_, reservation) =
                commit_structured_view(&state, &mut row, None, "codex", namespace)
                    .await
                    .expect("switch commits");
            assert!(!crate::acp::mcp_stamp::McpStamp::reload_held(&row.id));
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            let persisted = storage
                .load_instances_complete()
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.id == row.id)
                .unwrap();
            assert_eq!(persisted.runtime, View::Structured);
            assert_eq!(persisted.lifecycle_generation, generation + 1);
            if saved {
                assert_eq!(
                    persisted.selected_acp_target().unwrap(),
                    EstablishmentTarget::Load {
                        session_id: "saved".into(),
                        import: false,
                    },
                );
                assert!(reservation.establishment.is_none());
            } else {
                assert_eq!(persisted.agent_session_id.as_deref(), Some(terminal_id));
                assert_eq!(
                    persisted.agent_session_binding.as_ref(),
                    Some(&terminal_binding)
                );
                let attempt = reservation
                    .establishment
                    .as_ref()
                    .expect("new launch authority");
                assert_eq!(attempt.target, EstablishmentTarget::New);
                assert!(attempt.matches_pending(&persisted, &storage).unwrap());

                // The native receipt's postimage is the durable selection after session/new.
                let context = attempt.context;
                let receipt = NativeEstablishmentReceipt {
                    attempt: Arc::clone(attempt),
                    owner: crate::acp::runner_lifecycle::RunnerIdentity {
                        pid: std::process::id(),
                        generation: 1,
                        birth_fingerprint: None,
                    },
                    store: None,
                    transcript_shared_with_cli: Some(false),
                    outcome: NativeEstablishmentOutcome::Succeeded {
                        session_id: "structured-codex".into(),
                    },
                    replay: NativeReplayClosure {
                        notifications: 0,
                        closed: true,
                        lost: false,
                    },
                };
                let choice = receipt.postimage(context).unwrap().choice;
                assert_eq!(choice.acp_session_id.as_deref(), Some("structured-codex"));
                assert_eq!(choice.choice.session_id.as_deref(), Some(terminal_id));
                assert_eq!(choice.choice.binding.as_ref(), Some(&terminal_binding));
                assert_eq!(choice.choice.intent, ResumeIntent::Default);

                // Also switch back after a failed Structured start, with no receipt
                // to restore the earlier Terminal choice. Archive so no pane is owed.
                let mut failed = persisted;
                failed
                    .block_acp_establishment(&storage, attempt, EstablishmentBlockReason::Rejected)
                    .unwrap();
                failed.status = Status::Error;
                failed.archived_at = Some(crate::time::Timestamp::now());
                drop(reservation);
                crate::server::test_support::seed_instances_on_disk_for_test(
                    "default",
                    vec![failed.clone()],
                );
                let state =
                    crate::server::test_support::build_native_test_app_state(vec![failed]).await;
                let response = acp_disable(
                    State(state),
                    Path(row.id.clone()),
                    axum::body::Bytes::from_static(br#"{"conversation":"continue"}"#),
                )
                .await
                .into_response();
                let (status, body) = response_json(response).await.unwrap();
                assert_eq!(status, StatusCode::OK, "{body}");
                let restored = storage.load_instances_complete().unwrap().remove(0);
                assert_eq!(restored.runtime, View::Terminal);
                assert_eq!(
                    restored.conversation_target(),
                    Some((terminal_id, Some(&terminal_binding), false))
                );
            }
        }
    }

    #[test]
    fn persisted_disable_adoption_keeps_nondefault_launch_profile() {
        let mut cached = Instance::new("t", "/tmp");
        cached.source_profile = "work".to_string();
        let mut persisted = cached.clone();
        persisted.source_profile.clear();
        persisted.runtime = View::Structured;

        let adopted = adopt_persisted_structured_instance(cached, persisted, "work");
        assert_eq!(adopted.effective_profile(), "work");
    }

    fn asserted_claude_binding(sid: &str, cwd: &str) -> crate::session::ConversationBinding {
        crate::session::ConversationBinding {
            session_id: sid.into(),
            execution: Some(crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: vec!["/tmp/claude-store".into()],
                configuration: Vec::new(),
                cwd: cwd.into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: crate::session::ConversationProvenance::Asserted,
            transcript_path: None,
        }
    }

    fn structured_claude_row(title: &str, project: &str, sid: Option<&str>) -> Instance {
        let mut row = Instance::new(title, project);
        row.tool = "claude".into();
        row.agent_name = Some("claude".into());
        row.runtime = View::Structured;
        row.source_profile = "default".into();
        row.acp_session_id = sid.map(Into::into);
        row
    }

    /// The fake agent's argv record once it reads `expected`, or as it stands at the deadline: the
    /// file exists before its line is written.
    async fn argv_record(path: &std::path::Path, expected: &str) -> String {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let record = std::fs::read_to_string(path).unwrap_or_default();
            if record == expected || std::time::Instant::now() >= deadline {
                return record;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// A success body as JSON, or a refusal as `{error: <code header>, message: <text body>}`.
    /// Refusals must stay plain text: the current web client shows the body as it is.
    async fn response_json(response: Response) -> anyhow::Result<(StatusCode, serde_json::Value)> {
        use anyhow::Context as _;
        let status = response.status();
        let code = response
            .headers()
            .get(crate::daemon::ERROR_CODE_HEADER)
            .map(|value| value.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let Some(code) = code else {
            let json = serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "HTTP {status}: expected JSON response; body:\n{}",
                    String::from_utf8_lossy(&bytes)
                )
            })?;
            return Ok((status, json));
        };
        let message = String::from_utf8(bytes.to_vec())?;
        assert!(
            serde_json::from_str::<serde_json::Value>(&message).is_err(),
            "a refusal body is plain text: {message}"
        );
        Ok((
            status,
            serde_json::json!({ "error": code, "message": message }),
        ))
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_sandbox_that_cannot_start_refuses_the_switch_and_keeps_structured_view(
    ) -> anyhow::Result<()> {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::tempdir()?;
        let mut row = structured_claude_row("sandboxed", project.path().to_str().unwrap(), None);
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        row.resume_intent = ResumeIntent::Use("sid-earlier".into());
        row.resume_binding = Some(asserted_claude_binding(
            "sid-earlier",
            project.path().to_str().unwrap(),
        ));
        crate::session::test_support::write_fake_shared_credential(
            &home.path().join(".claude/sandbox-v2/.credentials.json"),
        );
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state =
            crate::server::test_support::build_native_test_app_state(vec![row.clone()]).await;

        let response = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            axum::body::Bytes::new(),
        )
        .await
        .into_response();
        let (status, body) = response_json(response).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "sandbox_start_failed", "{body}");
        assert!(
            !std::fs::read_to_string(&calls)?.is_empty(),
            "the runtime was asked to start the container"
        );
        let stored = crate::session::Storage::open_unwatched("default")?
            .load()?
            .into_iter()
            .find(|r| r.id == row.id)
            .unwrap();
        assert_eq!(stored.runtime, View::Structured);
        assert!(stored.terminal_handoff.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_host_credential_only_the_structured_launch_forwards_does_not_admit_the_switch(
    ) -> anyhow::Result<()> {
        let home = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::set(&[("ANTHROPIC_API_KEY", "sk-host")]);
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::tempdir()?;
        let mut row = structured_claude_row("sandboxed", project.path().to_str().unwrap(), None);
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        row.resume_intent = ResumeIntent::Use("sid-earlier".into());
        row.resume_binding = Some(asserted_claude_binding(
            "sid-earlier",
            project.path().to_str().unwrap(),
        ));
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state =
            crate::server::test_support::build_native_test_app_state(vec![row.clone()]).await;

        let response = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            axum::body::Bytes::new(),
        )
        .await
        .into_response();
        let (status, body) = response_json(response).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "sandbox_login_required", "{body}");
        let stored = crate::session::Storage::open_unwatched("default")?
            .load()?
            .into_iter()
            .find(|r| r.id == row.id)
            .unwrap();
        assert_eq!(stored.runtime, View::Structured);
        assert!(stored.terminal_handoff.is_none());
        Ok(())
    }

    /// Without `fresh`, the switch refuses a stored conversation the launch cannot attest;
    /// with it, the Terminal launch starts a new one.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stored_conversation_the_launch_cannot_attest_switches_only_to_a_fresh_one(
    ) -> anyhow::Result<()> {
        // The launch retries a stored ID after a failed probe, so the check does too.
        for probe_failed in [false, true] {
            unattested_conversation_switches_only_to_a_fresh_one(probe_failed).await?;
        }
        Ok(())
    }

    async fn unattested_conversation_switches_only_to_a_fresh_one(
        probe_failed: bool,
    ) -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_command_override
                .insert("codex".into(), "sleep".into());
            config
                .session
                .agent_extra_args
                .insert("codex".into(), "60".into());
        })?;
        let project = tempfile::tempdir()?;
        let mut row = structured_claude_row("unverifiable", project.path().to_str().unwrap(), None);
        row.tool = "codex".into();
        row.agent_name = Some("codex".into());
        row.agent_session_id = Some("codex-thread".into());
        if probe_failed {
            row.resume_probe_failed_sid = row.agent_session_id.clone();
        }
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&row.id, &row.title),
        );
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state =
            crate::server::test_support::build_native_test_app_state(vec![row.clone()]).await;
        let switch = |body: &'static [u8]| {
            let state = state.clone();
            let id = row.id.clone();
            async move {
                let response =
                    acp_disable(State(state), Path(id), axum::body::Bytes::from_static(body))
                        .await
                        .into_response();
                response_json(response).await
            }
        };
        let stored = || -> anyhow::Result<Instance> {
            Ok(crate::session::Storage::open_unwatched("default")?
                .load()?
                .into_iter()
                .find(|r| r.id == row.id)
                .unwrap())
        };

        for body in [&b""[..], br#"{"conversation":"continue"}"#] {
            let (status, json) = switch(body).await?;
            assert_eq!(status, StatusCode::CONFLICT, "{json}");
            assert_eq!(json["error"], "resume_unverifiable", "{json}");
            let stored = stored()?;
            assert_eq!(stored.runtime, View::Structured);
            assert!(stored.terminal_handoff.is_none());
        }

        let (status, json) = switch(br#"{"conversation":"fresh"}"#).await?;
        assert_eq!(status, StatusCode::OK, "{json}");
        let stored = stored()?;
        assert_eq!(stored.runtime, View::Terminal);
        assert_ne!(stored.agent_session_id.as_deref(), Some("codex-thread"));
        Ok(())
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[cfg(unix)]
    #[cfg(unix)]
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn the_pre_flight_removes_the_source_container_only_when_stopped() -> anyhow::Result<()> {
        for running in [true, false] {
            let home = crate::session::test_support::isolate_app_dir();
            let (_runtime, calls) = crate::session::test_support::existing_container_runtime(
                home.path(),
                "claude",
                running,
            );
            let project = tempfile::tempdir()?;
            let mut row = structured_claude_row("rebound", project.path().to_str().unwrap(), None);
            crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
            row.agent_name = Some("codex".into());
            row.terminal_rebind_pending = true;
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let state =
                crate::server::test_support::build_native_test_app_state(vec![row.clone()]).await;

            let mut launching = row.clone();
            launching.rebind_for_terminal_launch()?;
            launching.terminal_destination_preflight = true;
            let launch =
                crate::server::acp_sandbox::LaunchExclusion::acquire(state.clone(), &row.id, true)
                    .await?;
            let (store, launch) = launch_store_for(&state, &launching, launch)
                .await
                .map_err(|_| anyhow::anyhow!("launch store"))?;
            let Err(error) =
                crate::server::acp_sandbox::ensure_container_for_session(store, launching, launch)
                    .await
            else {
                panic!("running {running}: the fake runtime creates nothing");
            };
            assert_eq!(
                error.is::<crate::session::DestinationContainerDeferred>(),
                running,
                "running {running}: {error:#}"
            );
            let calls = std::fs::read_to_string(&calls).unwrap_or_default();
            assert_eq!(
                calls.lines().any(|call| call.starts_with("rm -f ")),
                !running,
                "running {running}: {calls}"
            );
        }
        Ok(())
    }

    /// A conversation that becomes preservable after the check must not be discarded by a
    /// `fresh` choice made against the old plan.
    #[tokio::test]
    #[serial_test::serial]
    async fn switch_refuses_a_plan_that_changed_after_the_check() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir()?;
        let path = project.path().to_str().unwrap();
        let row = structured_claude_row("raced plan", path, None);
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let checked = acp_terminal_check(State(state.clone()), Path(row.id.clone())).await;
        let checked = response_json(checked).await?.1;
        assert_eq!(checked["context"], "starts_fresh");
        assert_eq!(checked["reason"], "no_conversation_yet");

        let mut bound = row.clone();
        bound.acp_session_id = Some("sid-late".into());
        bound.resume_intent = ResumeIntent::Use("sid-late".into());
        bound.resume_binding = Some(asserted_claude_binding("sid-late", path));
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![bound]);
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;

        let stale = br#"{"conversation":"fresh","expected":{"context":"starts_fresh","reason":"no_conversation_yet"}}"#;
        let response = acp_disable(
            State(state.clone()),
            Path(row.id.clone()),
            axum::body::Bytes::from_static(stale),
        )
        .await
        .into_response();
        assert_eq!(
            response.headers().get(crate::daemon::ERROR_CODE_HEADER),
            Some(&axum::http::HeaderValue::from_static("plan_changed"))
        );
        let (status, json) = response_json(response).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "plan_changed");
        let stored = crate::session::Storage::open_unwatched("default")?.load()?;
        let stored = stored.iter().find(|r| r.id == row.id).unwrap();
        assert_eq!(stored.runtime, View::Structured);
        assert!(stored.terminal_handoff.is_none());
        assert_eq!(stored.acp_session_id.as_deref(), Some("sid-late"));
        assert_eq!(stored.resume_intent, ResumeIntent::Use("sid-late".into()));
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_storage_error_is_reported_as_a_switch_only_when_one_is_in_flight(
    ) -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir()?;
        let path = project.path().to_str().unwrap();
        let bound = |title: &str, sid: &str| {
            let mut row = structured_claude_row(title, path, Some(sid));
            row.resume_intent = ResumeIntent::Use(sid.into());
            row.resume_binding = Some(asserted_claude_binding(sid, path));
            row
        };
        let row = bound("store down", "sid-down");
        let unreserved = bound("reservation refused", "sid-refused");
        let mut pending = bound("pending", "sid-pending");
        pending.terminal_handoff = Some(Box::new(
            crate::session::test_support::launch_owed_handoff(&pending),
        ));
        let rows = vec![row.clone(), unreserved.clone(), pending.clone()];
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_test_app_state(rows);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let checked = acp_terminal_check(State(state.clone()), Path(row.id.clone())).await;
        assert_eq!(response_json(checked).await?.0, StatusCode::OK);
        let switch = |row: &Instance| {
            acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                axum::body::Bytes::new(),
            )
        };

        state.acp_event_store.test_set_unavailable(true);
        let checked = acp_terminal_check(State(state.clone()), Path(row.id.clone())).await;
        let switched = switch(&row).await.into_response();
        let retried = switch(&pending).await.into_response();
        state.acp_event_store.test_set_unavailable(false);
        // A directory where the title lock goes fails the reservation before it writes anything.
        let title_lock =
            crate::session::get_app_dir()?.join(format!(".session-title-{}.lock", unreserved.id));
        std::fs::create_dir_all(&title_lock)?;
        let refused = switch(&unreserved).await.into_response();
        std::fs::remove_dir(&title_lock)?;
        for (response, message) in [
            (checked, CHECK_UNAVAILABLE),
            (switched, SWITCH_UNAVAILABLE),
            (refused, SWITCH_UNAVAILABLE),
        ] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(response
                .headers()
                .get(crate::daemon::ERROR_CODE_HEADER)
                .is_none());
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            assert_eq!(&body[..], message.as_bytes());
        }
        let (status, json) = response_json(retried).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["error"], "handoff_pending");
        let stored = crate::session::Storage::open_unwatched("default")?.load()?;
        for row in [&row, &unreserved] {
            let stored = stored.iter().find(|r| r.id == row.id).unwrap();
            assert_eq!(stored.runtime, View::Structured, "{}", row.title);
            assert!(stored.terminal_handoff.is_none(), "{}", row.title);
        }
        assert!(stored
            .iter()
            .find(|r| r.id == pending.id)
            .unwrap()
            .terminal_handoff
            .is_some());
        Ok(())
    }

    async fn drive_claimed_switch(state: &Arc<AppState>, id: &str) -> anyhow::Result<()> {
        let (native, row) = load_handoff_row(state, "default", id).await?;
        let key = handoff_key(&row)?;
        let intent_id = key.id;
        let driver = Arc::new(crate::session::try_acquire_terminal_handoff_driver(id)?.unwrap());
        let mut owner = TerminalHandoff::new(native, id.to_owned(), driver.clone());
        anyhow::ensure!(
            owner.owns_on_disk(key),
            "fixture lacks the claimed reservation"
        );
        owner.key = Some(key);
        let profile = "default".to_owned();
        let target = HandoffTarget {
            id: id.to_owned(),
            profile,
            intent_id,
        };
        drive_terminal_handoff(
            state.clone(),
            target,
            None,
            Some(owner),
            driver,
            true,
            ResumeAttemptPolicy::ExplicitTerminalHandoff,
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn policy_refused_handoff_keeps_the_exact_original_native_input() {
        use crate::server::managed::with_managed;
        use crate::server::test_support::managed_control_session;

        with_managed(|scope| {
            Box::pin(async move {
                let mut session =
                    managed_control_session(scope, "policy-keeps-native-input", "claude", None)
                        .await;
                let state = session.state.clone();
                let id = session.id().to_owned();
                let original = session.client.lease.spawned_runner().unwrap();
                let exclusion = HandoffExclusion::acquire(&state, &id).await.unwrap();
                let driver = Arc::new(
                    crate::session::try_acquire_terminal_handoff_driver(&id)
                        .unwrap()
                        .unwrap(),
                );
                let (native, before) = load_handoff_row(&state, "test", &id).await.unwrap();
                let capture = capture_handoff_reservation(&state, &native, &before)
                    .await
                    .unwrap();
                let seq = state.acp_event_store.highest_seq(&id).unwrap();
                let save_driver = driver.clone();
                let source = before.clone();
                let owner = tokio::task::spawn_blocking(move || {
                    reserve_handoff_in(
                        native,
                        &source,
                        HandoffContext::Discard,
                        (Some(TerminalConversation::Fresh), false),
                        seq,
                        capture,
                        save_driver,
                    )
                })
                .await
                .unwrap()
                .unwrap();
                let key = owner.key.unwrap();
                crate::session::update_config(|config| config.sandbox.required = true).unwrap();
                let refused = drive_terminal_handoff(
                    state.clone(),
                    HandoffTarget {
                        id: id.clone(),
                        profile: "test".into(),
                        intent_id: key.id,
                    },
                    Some(exclusion),
                    Some(owner),
                    driver,
                    true,
                    ResumeAttemptPolicy::ExplicitTerminalHandoff,
                )
                .await
                .unwrap_err();
                assert!(
                    refused.is::<crate::session::config::SandboxRequired>(),
                    "{refused:#}"
                );
                recover_pending_terminal_handoffs(&state, HandoffRecovery::Maintenance).await;

                let (_, after) = load_handoff_row(&state, "test", &id).await.unwrap();
                assert_eq!(after.runtime, View::Structured);
                assert!(after.terminal_handoff.is_none());
                assert!(after.lifecycle_reservation.is_none());
                assert!(after.lifecycle_generation > before.lifecycle_generation);
                assert_eq!(after.acp_establishment, before.acp_establishment);
                assert_eq!(after.agent_session_binding, before.agent_session_binding);
                let prompt = session
                    .start_prompt("same Native session after policy refusal")
                    .await;
                assert_eq!(prompt["params"]["sessionId"], session.sid);
                session.finish_prompt(&prompt, None).await;
                let retained = state.acp_supervisor.running_lease(&id).unwrap();
                assert_eq!(retained, session.client.lease);
                assert_eq!(retained.spawned_runner(), Some(original));
            })
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn refused_owed_handoff_leaves_terminal_available_for_explicit_recovery(
    ) -> anyhow::Result<()> {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return Ok(());
        }
        for mode in [HandoffRecovery::Startup, HandoffRecovery::Maintenance] {
            let home = crate::session::test_support::isolate_app_dir();
            crate::session::update_config(|config| config.session.auto_resume_on_restart = false)?;
            crate::server::test_support::seed_instances_on_disk_for_test("default", Vec::new());
            let storage = crate::session::Storage::open_unwatched("default")?;
            let identity = storage.bound_profile_identity()?;
            let mut rows = Vec::new();
            for marked in [false, true] {
                let cwd = home.path().to_str().unwrap();
                let mut row = structured_claude_row("earlier Terminal conversation", cwd, None);
                let sid = uuid::Uuid::new_v4().to_string();
                row.agent_session_binding = Some(asserted_claude_binding(&sid, cwd));
                row.agent_session_id = Some(sid.clone());
                row.runtime = View::Terminal;
                row.status = Status::Stopped;
                row.resume_probe_failed_sid = marked.then_some(sid);
                let mut intent = crate::session::test_support::launch_owed_handoff(&row);
                intent.profile_identity = identity;
                intent.final_event_seq = Some(0);
                intent.outcome = crate::session::TerminalHandoffOutcome::Continue;
                intent.terminal = Some(row.conversation_state());
                intent.runner = crate::session::purge_owners::RunnerCapture::CancelledBeforeBirth {
                    producer_epoch: 1,
                    producer_id: uuid::Uuid::new_v4(),
                    scopes: Vec::new(),
                };
                row.terminal_handoff = Some(Box::new(intent));
                rows.push(row);
            }
            let state = handoff_test_app_state(rows.clone());
            crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

            recover_pending_terminal_handoffs(&state, mode).await;

            let persisted = storage.load()?;
            for before in rows {
                let after = persisted.iter().find(|row| row.id == before.id).unwrap();
                assert_eq!(after.runtime, View::Terminal);
                assert!(after.terminal_handoff.is_none());
                assert!(after.lifecycle_reservation.is_none());
                assert_eq!(after.conversation_state(), before.conversation_state());
                assert_eq!(
                    after.resume_probe_failed_sid,
                    before.resume_probe_failed_sid
                );
                assert!(!after.tmux_session()?.exists_live());
                after.ensure_startable()?;
            }
        }
        Ok(())
    }

    /// `sandbox.required` turned on under a reserved switch, new or retried: a running or starting
    /// worker is kept with its topic and the switch dropped, even with its socket gone, while one
    /// already stopped is retired and its topic removed before the refused launch ends it.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_required_ends_a_switch_without_stopping_its_worker() -> anyhow::Result<()> {
        use crate::acp::supervisor::test_support::save_child_record;
        use crate::server::test_support::seed_instances_on_disk_for_test;
        for (runs, claimed, starting, committed) in [
            (true, false, false, false),
            (true, false, true, false),
            (true, true, false, false),
            (false, false, false, false),
            (false, false, false, true),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut row = structured_claude_row("reserved", "/tmp", None);
            row.status = Status::Running;
            if claimed {
                row.try_acquire_lifecycle_reservation(
                    crate::session::LifecycleOperation::Launch,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    crate::time::Timestamp::now(),
                )?;
            }
            let mut intent = crate::session::test_support::launch_owed_handoff(&row);
            if committed {
                row.runtime = View::Terminal;
                intent.final_event_seq = Some(1);
            } else {
                intent.stage = HandoffStage::RetirementPending;
            }
            seed_instances_on_disk_for_test("default", Vec::new());
            let storage = crate::session::Storage::open_unwatched("default")?;
            intent.profile_identity = storage.bound_profile_identity()?;
            intent.runner = crate::session::purge_owners::RunnerCapture::CancelledBeforeBirth {
                producer_epoch: 1,
                producer_id: uuid::Uuid::new_v4(),
                scopes: Vec::new(),
            };
            row.terminal_handoff = Some(Box::new(intent));
            let state = handoff_test_app_state(vec![row.clone()]);
            seed_instances_on_disk_for_test("default", vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let worker = runs.then(|| save_child_record(&row.id));
            let _start = starting.then(|| state.acp_supervisor.test_hold_starting(&row.id));
            let stopped = crate::acp::Event::Stopped {
                reason: "topic".into(),
                initiator: None,
            };
            state.acp_event_store.record(
                &row.id,
                1,
                &stopped,
                &crate::acp::event_sender::EventMetadata::history(),
            )?;
            state.acp_supervisor.observe_stored_seq(&row.id, 1);
            crate::session::update_config(|config| config.sandbox.required = true)?;

            if claimed {
                let refused = drive_claimed_switch(&state, &row.id).await.unwrap_err();
                assert!(
                    refused.is::<crate::session::config::SandboxRequired>(),
                    "{refused:#}"
                );
            } else {
                let id = Path(row.id.clone());
                let retry = acp_disable(State(state.clone()), id, Default::default()).await;
                let retry = retry.into_response();
                let code = &retry.headers()[crate::daemon::ERROR_CODE_HEADER];
                assert_eq!(code, "sandbox_required", "runs={runs}");
            }
            recover_pending_terminal_handoffs(&state, HandoffRecovery::Maintenance).await;
            let after = find_instance(&state, &row.id).await.unwrap();
            assert!(
                after.terminal_handoff.is_none(),
                "runs={runs}, committed={committed}"
            );
            assert!(after.lifecycle_reservation.is_none());
            let expected = if runs {
                (View::Structured, Status::Running)
            } else {
                (View::Terminal, Status::Error)
            };
            assert_eq!((after.runtime, after.status), expected, "runs={runs}");
            let named = after
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("sandbox.required"));
            assert_eq!(named, !runs, "{:?}", after.last_error);
            let topic = state.acp_event_store.highest_seq_checked(&row.id)?;
            assert_eq!(topic > 0, runs, "starting={starting}");
            if let Some(mut worker) = worker {
                assert!(worker.0.try_wait()?.is_none(), "claimed={claimed}");
            }
        }
        Ok(())
    }

    /// A switch whose Terminal pane is already live adopts it without a launch, so its cleanup
    /// completes rather than reporting the command-selector ending.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_switch_does_not_adopt_a_live_pane_without_a_receipt() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let _store = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            home.join(".claude"),
        )]);
        let argv = home.join("claude-argv");
        let _claude = crate::session::test_support::install_login_shell_path_command(
            &home,
            "claude",
            &format!(
                "#!/bin/sh\necho \"$@\" >> {}\nexec sleep 60\n",
                argv.display()
            ),
        );
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        let project = tempfile::tempdir()?;
        let mut row = structured_claude_row(
            "live pane, no receipt",
            project.path().to_str().unwrap(),
            None,
        );
        row.command = "claude".into();
        row.agent_session_id = Some("sid-held".into());
        let name = crate::tmux::Session::generate_name(&row.id, &row.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
        let mut args: Vec<String> = ["new-session", "-d", "-s", &name, "sleep 600"]
            .map(String::from)
            .into();
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        assert!(crate::tmux::tmux_command().args(&args).status()?.success());
        let live = crate::tmux::first_pane_id(&name);
        assert!(live.is_some());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            vec![row.clone()],
            Vec::new(),
            Vec::new(),
            None,
            Some(Arc::new(crate::acp::event_store::EventStore::open(
                &project.path().join("events.db"),
                100,
                Default::default(),
            )?)),
            |_| {},
            |supervisor| supervisor,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        for _ in 0..2 {
            let response = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                axum::body::Bytes::from_static(b""),
            )
            .await
            .into_response();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 8192).await?;
            assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
            assert!(std::str::from_utf8(&body)?.contains("close it when safe"));
            let stored = crate::session::Storage::open_unwatched("default")?
                .load()?
                .into_iter()
                .find(|r| r.id == row.id)
                .unwrap();
            assert_eq!(stored.runtime, View::Structured);
            assert_eq!(stored.lifecycle_generation, row.lifecycle_generation);
            assert!(stored.terminal_handoff.is_none());
            assert_eq!(crate::tmux::first_pane_id(&name), live);
        }
        let cached = find_instance(&state, &row.id).await.unwrap();
        assert_ne!(cached.status, Status::Error);
        assert!(cached.last_error.is_none());
        assert!(!argv.exists(), "nothing was launched");
        Ok(())
    }

    /// A switch owed with the command's own selector beside AoE's id ends, whether or not a launch
    /// was already refused, and a restart without the selector launches. A pane an earlier attempt
    /// kept is adopted instead.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn terminal_handoff_recovers_only_owned_panes_and_restarts_from_the_repaired_command(
    ) -> anyhow::Result<()> {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            return crate::process::exec_frozen_environment();
        }
        crate::server::test_support::run_with_large_stack(check_terminal_handoff_recovery)
    }

    #[cfg(unix)]
    async fn check_terminal_handoff_recovery() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let _native_helper = crate::session::frozen_test_helper(
            &home,
            concat!(
                module_path!(),
                "::terminal_handoff_recovers_only_owned_panes_and_restarts_from_the_repaired_command"
            ),
        );
        let _store = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            home.join(".claude"),
        )]);
        let argv = home.join("claude-argv");
        let _claude = crate::session::test_support::install_login_shell_path_command(
            &home,
            "claude",
            &format!(
                "#!/bin/sh\necho \"$@\" >> {}\nexec sleep 60\n",
                argv.display()
            ),
        );
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        let project = tempfile::tempdir()?;
        let path = project.path().to_str().unwrap();
        // Each way out the ended text names: remove the flag, or clear AoE's id.
        let owed = |title: &str| {
            let mut row = structured_claude_row(title, path, None);
            row.command = "claude --resume old-id".into();
            row.agent_session_id = Some(uuid::Uuid::new_v4().to_string());
            row
        };
        let flag_removed = owed("owed own selector, flag removed");
        let id_cleared = owed("owed own selector, id cleared");
        // An earlier attempt leaves `launch_started` set: refused before a pane, or with its pane
        // kept when the daemon stopped before moving the stage on.
        #[derive(PartialEq)]
        enum Tried {
            Never,
            Refused,
            KeptPane,
        }
        let attempted = |title: &str| {
            let mut row = owed(title);
            row.command = "claude".into();
            row
        };
        #[derive(PartialEq)]
        enum Resume {
            Switch,
            Recovery,
            // A retried switch whose handoff removal commits but fails canonical adoption.
            SwitchAdoptionFails,
        }
        // (row, earlier attempt, what resumes the cleanup)
        let cases = [
            (flag_removed.clone(), Tried::Never, Resume::Switch),
            (id_cleared.clone(), Tried::Never, Resume::Recovery),
            (
                attempted("owed own selector, refused, by switch"),
                Tried::Refused,
                Resume::Switch,
            ),
            (
                attempted("owed own selector, refused, by recovery"),
                Tried::Refused,
                Resume::Recovery,
            ),
            (
                attempted("owed own selector, pane kept"),
                Tried::KeptPane,
                Resume::Switch,
            ),
            (
                owed("owed own selector, adoption fails"),
                Tried::Never,
                Resume::SwitchAdoptionFails,
            ),
        ];
        let rows: Vec<_> = cases.iter().map(|case| case.0.clone()).collect();
        let _panes: Vec<_> = rows
            .iter()
            .map(|row| {
                crate::tmux::test_helpers::TmuxTestSession::from_name(
                    crate::tmux::Session::generate_name(&row.id, &row.title),
                )
            })
            .collect();
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let db_path = project.path().join("events.db");
        let state = crate::server::test_support::build_test_app_state_impl_with_event_store(
            rows.clone(),
            Vec::new(),
            Vec::new(),
            None,
            Some(Arc::new(crate::acp::event_store::EventStore::open(
                &db_path,
                100,
                Default::default(),
            )?)),
            |_| {},
            |supervisor| supervisor,
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let db = rusqlite::Connection::open(&db_path)?;
        let stored = |id: &str| -> anyhow::Result<Instance> {
            let rows = crate::session::Storage::open_unwatched("default")?.load()?;
            Ok(rows.into_iter().find(|r| r.id == id).unwrap())
        };

        // A poll of an ended row without its remedy, past the wait for a missing tmux server
        // (none is left once the last pane ends), gives the remedy back after the pane's fate
        // (#5829).
        let poll = |row: &mut Instance| {
            let handoff_refusal = Instance::handoff_refused(&row.id);
            let already_named = row.last_error.as_deref() == Some(handoff_refusal.as_str());
            crate::tmux::refresh_session_cache();
            row.unknown_since =
                Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
            row.update_status_with_metadata(None, None);
            let remedy = format!(
                " Terminal view can't start this Session again: {}",
                Instance::command_selector_remedy(&row.id)
            );
            assert_eq!(row.status, Status::Error, "{}", row.title);
            assert!(
                row.last_error.as_deref().is_some_and(|error| {
                    if already_named {
                        error == handoff_refusal
                    } else {
                        error.ends_with(&remedy)
                    }
                }),
                "{}: {:?}",
                row.title,
                row.last_error
            );
        };

        let mut kept_pane = None;
        for (held, tried, resume) in &cases {
            // Reserve as a daemon without the refusal did; the switch then drives it.
            {
                let (native, durable) = load_handoff_row(&state, "default", &held.id).await?;
                let cached = find_instance(&state, &held.id).await.unwrap();
                let instance = adopt_persisted_structured_instance(cached, durable, "default");
                let driver = Arc::new(
                    crate::session::try_acquire_terminal_handoff_driver(&held.id)?.unwrap(),
                );
                let seq = state.acp_event_store.highest_seq(&held.id)?;
                let capture = capture_handoff_reservation(&state, &native, &instance).await?;
                tokio::task::spawn_blocking(move || {
                    reserve_handoff_in(
                        native,
                        &instance,
                        HandoffContext::Discard,
                        (None, false),
                        seq,
                        capture,
                        driver,
                    )
                    .map(|_| ())
                })
                .await??;
            }
            assert!(stored(&held.id)?.terminal_handoff.is_some());
            let switch = || {
                Box::pin(acp_disable(
                    State(state.clone()),
                    Path(held.id.clone()),
                    axum::body::Bytes::from_static(b""),
                ))
            };
            if *tried != Tried::Never {
                let set_command = |command: &'static str| -> anyhow::Result<()> {
                    crate::session::Storage::open_unwatched("default")?.update(|rows, _| {
                        rows.iter_mut().find(|r| r.id == held.id).unwrap().command = command.into();
                        Ok(())
                    })
                };
                // The launch rereads its row after the hooks, so a selector added while they run
                // reaches preflight past the switch's own check: refused after the reservation
                // set `launch_started`, before any receipt or pane.
                let entered = project.path().join("hook-entered");
                let release = project.path().join("hook-release");
                crate::session::config::update_config(|config| {
                    config.hooks.on_launch = vec![format!(
                        ": > '{}'; while [ ! -e '{}' ]; do sleep 0.01; done",
                        entered.display(),
                        release.display()
                    )]
                })?;
                let launching = tokio::spawn(acp_disable(
                    State(state.clone()),
                    Path(held.id.clone()),
                    axum::body::Bytes::from_static(b""),
                ));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !entered.exists() {
                    assert!(std::time::Instant::now() < deadline, "the launch hook ran");
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                set_command("claude --resume old-id")?;
                std::fs::write(&release, "")?;
                let refused = launching.await?.into_response();
                assert!(!refused.status().is_success(), "the launch refused it");
                crate::session::config::update_config(|config| config.hooks.on_launch.clear())?;
                std::fs::remove_file(&entered)?;
                std::fs::remove_file(&release)?;
                let tried_row = stored(&held.id)?;
                let intent = tried_row
                    .terminal_handoff
                    .as_ref()
                    .expect("launch still owed");
                assert_eq!(intent.stage, HandoffStage::TerminalLaunchOwed);
                assert!(intent.launch_started, "{}", held.title);
                assert!(intent.launch.is_none(), "refused before the receipt");
                if *tried == Tried::KeptPane {
                    // A retry without the selector launches its pane, and the daemon stops before
                    // the switch moves the stage on; the selector then comes back.
                    set_command("claude")?;
                    crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                    let (native, mut launch) =
                        load_handoff_row(&state, "default", &held.id).await?;
                    let key = handoff_key(&launch)?;
                    let driver = Arc::new(
                        crate::session::try_acquire_terminal_handoff_driver(&held.id)?.unwrap(),
                    );
                    let epoch = state.runtime.epoch().to_owned();
                    tokio::task::spawn_blocking(move || {
                        launch.start_terminal_handoff_in(
                            &native,
                            key,
                            &driver,
                            true,
                            ResumeAttemptPolicy::ExplicitTerminalHandoff,
                            &epoch,
                        )
                    })
                    .await??;
                    set_command("claude --resume old-id")?;
                    let expected = format!(
                        "--session-id {}\n",
                        held.agent_session_id.as_deref().unwrap()
                    );
                    assert_eq!(
                        argv_record(&argv, &expected).await,
                        expected,
                        "the kept pane ran"
                    );
                    // Pane ids are never reused within a tmux server; the PID lookup is not
                    // available in every environment.
                    kept_pane =
                        crate::tmux::first_pane_id(stored(&held.id)?.tmux_session()?.name());
                    assert!(kept_pane.is_some());
                    std::fs::remove_file(&argv)?;
                }
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
            }
            // The first cleanup fails after the skipped launch is saved, so the outcome must
            // survive into a resumed cleanup.
            db.execute(
                "INSERT OR REPLACE INTO acp_rate_limit_budgets (session_id, spent, armed) VALUES (?1,2,1)",
                [&held.id],
            )?;
            db.execute_batch(&format!("CREATE TRIGGER refuse_handoff_delete BEFORE DELETE ON acp_rate_limit_budgets WHEN OLD.session_id = '{}' BEGIN SELECT RAISE(ABORT, 'durable handoff cleanup blocked'); END;", held.id))?;
            // Each fixture has the shape its row claims right before the switch under test.
            let before = stored(&held.id)?;
            let intent = before.terminal_handoff.as_ref().unwrap();
            let shape = (intent.stage, intent.launch_started, intent.launch.is_some());
            match tried {
                Tried::Never => assert_eq!(
                    shape,
                    (HandoffStage::RetirementPending, false, false),
                    "{}",
                    held.title
                ),
                Tried::Refused => assert_eq!(
                    shape,
                    (HandoffStage::TerminalLaunchOwed, true, false),
                    "{}",
                    held.title
                ),
                Tried::KeptPane => {
                    assert_eq!(shape, (HandoffStage::TerminalLaunchOwed, true, true));
                    let pane = before.tmux_session()?;
                    assert!(pane.exists_live() && !pane.is_pane_dead());
                    assert_eq!(crate::tmux::first_pane_id(pane.name()), kept_pane);
                }
            }
            assert_eq!(before.command, "claude --resume old-id", "{}", held.title);
            if *tried == Tried::KeptPane {
                // A tmux too slow to answer can't say whether the kept pane lives: the switch
                // stays owed rather than ending on the selector.
                let timeout = crate::tmux::TmuxTimeoutGuard::arm(before.tmux_session()?.name());
                let unknown = switch().await.into_response();
                drop(timeout);
                assert_eq!(unknown.status(), StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(
                    unknown
                        .headers()
                        .get(crate::daemon::ERROR_CODE_HEADER)
                        .and_then(|v| v.to_str().ok()),
                    Some("handoff_pending")
                );
                let still = stored(&held.id)?;
                let intent = still.terminal_handoff.as_ref().expect("the switch is owed");
                assert_eq!(
                    (intent.stage, intent.launch_started, intent.launch.is_some()),
                    (HandoffStage::TerminalLaunchOwed, true, true)
                );
                assert_eq!(
                    crate::tmux::first_pane_id(still.tmux_session()?.name()),
                    kept_pane
                );
            }
            let interrupted = switch().await.into_response();
            assert_eq!(interrupted.status(), StatusCode::SERVICE_UNAVAILABLE);
            let pending = stored(&held.id)?;
            let intent = pending
                .terminal_handoff
                .as_ref()
                .expect("cleanup still owed");
            assert_eq!(intent.stage, HandoffStage::ProjectionCleanupOwed);
            assert_eq!(
                intent.selector_ended,
                *tried != Tried::KeptPane,
                "{}",
                held.title
            );
            assert_eq!(pending.runtime, View::Terminal);
            db.execute_batch("DROP TRIGGER refuse_handoff_delete")?;
            if *resume == Resume::SwitchAdoptionFails {
                let failing = state.clone();
                *BEFORE_REMOVAL_ADOPTION.lock().unwrap() = Some((
                    held.id.clone(),
                    Box::new(move || {
                        failing
                            .canonical_metadata
                            .blocking_write()
                            .profiles
                            .retain(|profile| profile.name != "default");
                    }),
                ));
            }
            if *tried == Tried::KeptPane {
                // The kept pane was adopted, so the retried cleanup completes the switch.
                assert_eq!(switch().await.into_response().status(), StatusCode::OK);
                let adopted = stored(&held.id)?;
                assert!(adopted.terminal_handoff.is_none());
                assert_eq!(adopted.runtime, View::Terminal);
                let pane = adopted.tmux_session()?;
                assert!(pane.exists_live() && !pane.is_pane_dead());
                assert_eq!(crate::tmux::first_pane_id(pane.name()), kept_pane);
                let cached = find_instance(&state, &held.id).await.unwrap();
                assert_ne!(cached.status, Status::Error);
                assert!(cached.last_error.is_none());
                assert!(!argv.exists(), "the adopted pane was not replaced");
                continue;
            }
            if *resume != Resume::Recovery {
                // A retried switch drives the cleanup and still answers with the coded refusal.
                let response = switch().await.into_response();
                let status = response.status();
                let code = response
                    .headers()
                    .get(crate::daemon::ERROR_CODE_HEADER)
                    .cloned();
                let body = axum::body::to_bytes(response.into_body(), 8192).await?;
                assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
                assert_eq!(
                    code.as_ref().and_then(|v| v.to_str().ok()),
                    Some("command_selector_conflict")
                );
                assert!(std::str::from_utf8(&body)?
                    .contains(Instance::command_selector_remedy(&held.id).as_str()));
            } else {
                // So does the daemon's own recovery, which has no request to answer.
                Box::pin(recover_pending_terminal_handoffs(
                    &state,
                    HandoffRecovery::Maintenance,
                ))
                .await;
            }
            let ended = stored(&held.id)?;
            assert!(ended.terminal_handoff.is_none(), "the handoff ended");
            assert!(ended.lifecycle_reservation.is_none());
            assert_eq!(ended.runtime, View::Terminal);
            let cached = find_instance(&state, &held.id).await.unwrap();
            assert_eq!(cached.status, Status::Error);
            if *resume == Resume::SwitchAdoptionFails {
                // The degraded store keeps the stale published row, so only the 409 above carried
                // the remedy, and reconciliation rebuilds the row from disk, where it isn't kept.
                assert!(cached.last_error.is_none());
                assert_ne!(
                    *state.canonical_health.read().await,
                    crate::daemon::RuntimeHealth::Healthy
                );
                crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
                crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
                assert_eq!(
                    *state.canonical_health.read().await,
                    crate::daemon::RuntimeHealth::Healthy
                );
                let reconciled = find_instance(&state, &held.id).await.unwrap();
                assert!(reconciled.terminal_handoff.is_none());
                assert_eq!(reconciled.runtime, View::Terminal);
                assert_eq!(reconciled.status, Status::Error);
                assert!(reconciled.last_error.is_none());
                // The next poll explains the Error with the remedy again.
                poll(&mut reconciled.clone());
                // The ended switch is in Terminal view, so a retry just reports that.
                assert_eq!(switch().await.into_response().status(), StatusCode::OK);
            } else {
                let ended = Instance::handoff_refused(&held.id);
                assert_eq!(cached.last_error.as_deref(), Some(ended.as_str()));
                poll(&mut cached.clone());
            }
            // A daemon restart loads the row without the remedy too, and its first poll puts it
            // back.
            let mut restarted = stored(&held.id)?;
            assert_eq!(
                (restarted.status, restarted.last_error.as_deref()),
                (Status::Error, None)
            );
            poll(&mut restarted);
            assert!(!argv.exists(), "the refused launch ran nothing");
        }

        // Restart with the session flag removed (AoE's own id, which has no transcript here yet,
        // replaces it), or clear AoE's id and run the command as written. Call the handler behind
        // `set-session-id` on this fixture's daemon state, not the CLI's autostart path.
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
        let target = stored(&id_cleared.id)?;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            crate::daemon::RUNTIME_EPOCH_HEADER,
            axum::http::HeaderValue::from_static("test"),
        );
        let cleared = Box::pin(crate::server::api::set_resume_target(
            State(state.clone()),
            Path(target.id),
            headers,
            Some(axum::Extension(
                crate::server::principal::Principal::LocalPeer { uid: 0 },
            )),
            None,
            None,
            Json(crate::daemon::SetSessionIdBody {
                expected_profile: "default".into(),
                expected_title: target.title,
                expected_created_at: target.created_at.to_rfc3339(),
                expected_generation: target.lifecycle_generation,
                expected_view: target.runtime,
                session_id: String::new(),
                store: None,
            }),
        ))
        .await;
        assert!(cleared.status().is_success(), "{cleared:?}");
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
        for (row, command_override, command, launched) in [
            (
                &flag_removed,
                Some("claude".to_string()),
                "claude",
                format!(
                    "--session-id {}\n",
                    flag_removed.agent_session_id.as_deref().unwrap()
                ),
            ),
            (
                &id_cleared,
                None,
                "claude --resume old-id",
                "--resume old-id\n".to_owned(),
            ),
        ] {
            _ = std::fs::remove_file(&argv);
            let response = Box::pin(crate::server::api::restart_session(
                State(state.clone()),
                Path(row.id.clone()),
                axum::http::HeaderMap::new(),
                Ok(Some(axum::Json(crate::daemon::RestartSessionBody {
                    command_override,
                    ..Default::default()
                }))),
            ))
            .await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 8192).await?;
            assert!(
                status.is_success(),
                "{}: {status}: {body:?}; argv: {:?}; pane: {:?}",
                row.title,
                std::fs::read_to_string(&argv),
                crate::tmux::first_pane_id(stored(&row.id)?.tmux_session()?.name())
            );
            assert_eq!(
                argv_record(&argv, &launched).await,
                launched,
                "{}",
                row.title
            );
            let restarted = stored(&row.id)?;
            assert_eq!(restarted.command, command, "{}", row.title);
            assert!(restarted.terminal_handoff.is_none());
            // Either remedy leaves nothing for a later poll to explain with it.
            assert!(
                !restarted.command_selector_refuses_launch(),
                "{}",
                row.title
            );
        }
        let cleared = stored(&id_cleared.id)?;
        assert_eq!(cleared.agent_session_id, None, "the clear dropped AoE's id");
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_check_matches_the_switch_and_fresh_never_resumes() -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        // A resume resolves the row's own `claude` on PATH and its store under HOME, so neither
        // may come from the host.
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let _store = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            home.join(".claude"),
        )]);
        let _claude = crate::session::test_support::install_login_shell_path_command(
            &home,
            "claude",
            "#!/bin/sh\nexec sleep 60\n",
        );
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        crate::session::config::update_config(|config| {
            config
                .session
                .agent_command_override
                .insert("claude".into(), "sleep".into());
            config
                .session
                .agent_extra_args
                .insert("claude".into(), "60".into());
        })?;
        let project = tempfile::tempdir()?;
        let path = project.path().to_str().unwrap();
        let realistic = |title: &str, sid: &str| {
            let mut row = structured_claude_row(title, path, Some(sid));
            row.agent_session_id = Some(sid.into());
            row
        };
        let unbound = realistic("fresh unbound", "sid-unbound");
        let bind = |mut row: Instance, sid: &str| {
            row.resume_intent = ResumeIntent::Use(sid.into());
            row.resume_binding = Some(asserted_claude_binding(sid, path));
            row
        };
        let bound = bind(realistic("fresh bound", "sid-bound"), "sid-bound");
        let recovered = bind(
            realistic("fresh recovered", "sid-recovered"),
            "sid-recovered",
        );
        // No ACP conversation yet, but a stored target from before Structured view.
        let earlier = |title: &str, sid: &str| {
            let mut row = bind(structured_claude_row(title, path, None), sid);
            row.agent_session_id = Some(sid.into());
            row
        };
        let leftover = earlier("leftover intent", "sid-leftover");
        let leftover_fresh = earlier("leftover fresh", "sid-leftover-fresh");
        let pending_earlier = earlier("pending earlier", "sid-pending-earlier");
        let pending_fresh = earlier("pending fresh", "sid-pending-fresh");
        let rows = vec![
            unbound,
            bound,
            leftover,
            leftover_fresh,
            recovered.clone(),
            pending_earlier.clone(),
            pending_fresh.clone(),
        ];
        let _panes: Vec<_> = rows
            .iter()
            .map(|row| {
                crate::tmux::test_helpers::TmuxTestSession::from_name(
                    crate::tmux::Session::generate_name(&row.id, &row.title),
                )
            })
            .collect();
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_test_app_state(rows.clone());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let stored = |row: &Instance| -> anyhow::Result<Instance> {
            let rows = crate::session::Storage::open_unwatched("default")?.load()?;
            Ok(rows.into_iter().find(|r| r.id == row.id).unwrap())
        };
        // A fresh launch mints its own id; keeping the old one means it resumed.
        let assert_launched =
            |row: &Instance, old_sid: &str, resumed: bool| -> anyhow::Result<()> {
                let stored = stored(row)?;
                assert_eq!(stored.runtime, View::Terminal, "{}", row.title);
                assert!(stored.terminal_handoff.is_none(), "{}", row.title);
                assert_eq!(
                    stored.agent_session_id.as_deref() == Some(old_sid),
                    resumed,
                    "{}: {:?}",
                    row.title,
                    stored.agent_session_id
                );
                assert!(stored.agent_session_id.is_some(), "{}", row.title);
                assert_eq!(stored.resume_intent, ResumeIntent::Default, "{}", row.title);
                assert!(stored.resume_binding.is_none(), "{}", row.title);
                Ok(())
            };

        let fresh_body = &br#"{"conversation":"fresh"}"#[..];
        let earlier = Some("earlier_conversation");
        for (row, (old_sid, before, reason, body, resumed)) in rows.iter().zip([
            (
                "sid-unbound",
                "starts_fresh",
                Some("conversation_not_bound"),
                fresh_body,
                false,
            ),
            ("sid-bound", "continues", None, fresh_body, false),
            ("sid-leftover", "continues", earlier, &b""[..], true),
            (
                "sid-leftover-fresh",
                "continues",
                earlier,
                fresh_body,
                false,
            ),
        ]) {
            let checked = acp_terminal_check(State(state.clone()), Path(row.id.clone())).await;
            let checked = response_json(checked).await?.1;
            assert_eq!(checked["context"], before, "{}", row.title);
            assert_eq!(checked["reason"].as_str(), reason, "{}", row.title);
            // With no choice, the check says what the switch does.
            if body.is_empty() {
                assert_eq!(resumed, before == "continues", "{}", row.title);
            }
            // A choice carries the plan the check reported, which the switch then still matches.
            let body = if body.is_empty() {
                Vec::new()
            } else {
                let mut request: serde_json::Value = serde_json::from_slice(body)?;
                request["expected"] =
                    serde_json::json!({"context": checked["context"], "reason": checked["reason"]});
                serde_json::to_vec(&request)?
            };
            let response = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                axum::body::Bytes::from(body),
            )
            .await
            .into_response();
            let (status, json) = response_json(response).await?;
            assert_eq!(status, StatusCode::OK, "{}: {json}", row.title);
            assert_launched(row, old_sid, resumed)?;
        }

        // A durable fresh choice survives a reservation that no request drives.
        let (native, expected) = load_handoff_row(&state, "default", &recovered.id).await?;
        let driver =
            Arc::new(crate::session::try_acquire_terminal_handoff_driver(&recovered.id)?.unwrap());
        let floor = state.acp_event_store.highest_seq(&recovered.id)?;
        let capture = capture_handoff_reservation(&state, &native, &expected).await?;
        drop(
            tokio::task::spawn_blocking(move || {
                reserve_handoff_in(
                    native,
                    &expected,
                    HandoffContext::Discard,
                    (Some(TerminalConversation::Fresh), false),
                    floor,
                    capture,
                    driver,
                )
            })
            .await??,
        );
        assert!(stored(&recovered)?.terminal_handoff.is_some());
        recover_pending_terminal_handoffs(&state, HandoffRecovery::Maintenance).await;
        assert_launched(&recovered, "sid-recovered", false)?;

        // A pending switch keeps its outcome: a retry that contradicts it is refused, a matching one drives it.
        let continue_body = &br#"{"conversation":"continue"}"#[..];
        for (row, sid, recorded, refused, in_flight, driven, resumed) in [
            (
                &pending_earlier,
                "sid-pending-earlier",
                TerminalConversation::Continue,
                fresh_body,
                "keeps the conversation",
                continue_body,
                true,
            ),
            (
                &pending_fresh,
                "sid-pending-fresh",
                TerminalConversation::Fresh,
                continue_body,
                "starts a new conversation",
                &b""[..],
                false,
            ),
        ] {
            let (native, expected) = load_handoff_row(&state, "default", &row.id).await?;
            let driver =
                Arc::new(crate::session::try_acquire_terminal_handoff_driver(&row.id)?.unwrap());
            let floor = state.acp_event_store.highest_seq(&row.id)?;
            let capture = capture_handoff_reservation(&state, &native, &expected).await?;
            drop(
                tokio::task::spawn_blocking(move || {
                    reserve_handoff_in(
                        native,
                        &expected,
                        HandoffContext::Discard,
                        (Some(recorded), false),
                        floor,
                        capture,
                        driver,
                    )
                })
                .await??,
            );
            let pending = stored(row)?.terminal_handoff.map(|h| h.id);
            assert!(pending.is_some(), "{}", row.title);
            let response = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                axum::body::Bytes::from_static(refused),
            )
            .await
            .into_response();
            let (status, json) = response_json(response).await?;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{}: {json}",
                row.title
            );
            assert_eq!(json["error"], "handoff_pending", "{}", row.title);
            assert!(
                json["message"]
                    .as_str()
                    .is_some_and(|m| m.contains(in_flight)),
                "{}: {json}",
                row.title
            );
            assert_eq!(
                stored(row)?.terminal_handoff.map(|h| h.id),
                pending,
                "{}",
                row.title
            );
            let response = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                axum::body::Bytes::from_static(driven),
            )
            .await
            .into_response();
            let (status, json) = response_json(response).await?;
            assert_eq!(status, StatusCode::OK, "{}: {json}", row.title);
            assert_launched(row, sid, resumed)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    const EARLIER_SID: &str = "11111111-2222-4333-8444-555555555555";

    /// Switches a worker seeded from the earlier Terminal conversation. Returns whether the
    /// adapter got `session/delete` and the stored row.
    #[cfg(unix)]
    async fn switch_with_a_captured_earlier_worker(
        body: &'static [u8],
        failed_kept_target: bool,
        recover_persisted: bool,
    ) -> anyhow::Result<(bool, Instance)> {
        use crate::acp::runner_lifecycle::test_support::FakeProcessControl;
        use crate::acp::supervisor::test_support::{recording_gated_launcher, Gate};
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let _home = crate::session::test_support::isolate_app_dir();
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        let _store = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            home.join(".claude"),
        )]);
        let _claude = crate::session::test_support::install_login_shell_path_command(
            &home,
            "claude",
            "#!/bin/sh\ncase \"${1-}\" in --help) printf '  -r, --resume <id>\\n'; exit 0;; esac\nexec sleep 60\n",
        );
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true
        })?;
        let mut child = tokio::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().expect("owned original runner");
        let birth =
            crate::process::process_birth_identity(pid)?.expect("owned original runner birth");
        let control = Arc::new(FakeProcessControl::default());
        control.immortal(pid);
        let project = tempfile::tempdir()?;
        let mut row = structured_claude_row(
            "earlier captured",
            project.path().to_str().unwrap(),
            failed_kept_target.then_some(EARLIER_SID),
        );
        crate::session::seed_claude_transcript(&mut row, EARLIER_SID);
        if failed_kept_target {
            row.agent_session_binding.as_mut().unwrap().provenance =
                crate::session::ConversationProvenance::Observed;
            row.resume_probe_failed_sid = Some(EARLIER_SID.into());
        } else {
            row.resume_intent = ResumeIntent::Use(EARLIER_SID.into());
            row.resume_binding = row.agent_session_binding.clone();
        }
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            crate::tmux::Session::generate_name(&row.id, &row.title),
        );
        let gate = Gate::default();
        let (launcher, deleted) =
            recording_gated_launcher(&gate, pid, &row.id, EARLIER_SID, Some(birth));
        let (state, spawner, lease) =
            handoff_producer_with_launcher(&row, control.clone(), None, launcher).await;
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified()).await?;
        let record = crate::process::worker_registry::load_strict(&row.id)?.unwrap();
        assert_eq!(record.stored_acp_session_id.as_deref(), Some(EARLIER_SID));

        let body = if failed_kept_target {
            let (status, check) =
                response_json(acp_terminal_check(State(state.clone()), Path(row.id.clone())).await)
                    .await?;
            assert_eq!(status, StatusCode::OK, "{check}");
            let expected = serde_json::json!({
                "context": check["context"],
                "reason": check["reason"],
            });
            let refusal = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                serde_json::to_vec(&serde_json::json!({
                    "conversation": "continue",
                    "expected": expected,
                }))?
                .into(),
            )
            .await
            .into_response();
            assert_eq!(refusal.status(), StatusCode::CONFLICT);
            assert_eq!(
                refusal.headers()[crate::daemon::MANAGED_RESUME_CAUSE_HEADER],
                "previous_probe_failed"
            );
            assert!(!state.acp_supervisor.test_cancel_requested(&lease));

            // A local resume-target reassertion can clear this marker after the user sees
            // the refusal. The Fresh choice must still preserve the source history.
            crate::session::Storage::open_unwatched("default")?.update(|rows, _| {
                let current = rows.iter_mut().find(|r| r.id == row.id).unwrap();
                assert_eq!(
                    current.resume_probe_failed_sid.as_deref(),
                    Some(EARLIER_SID)
                );
                current.resume_probe_failed_sid = None;
                Ok(())
            })?;
            serde_json::to_vec(&serde_json::json!({
                "conversation": "fresh",
                "expected": expected,
                "preserve_native_history": true,
            }))?
            .into()
        } else {
            axum::body::Bytes::from_static(body)
        };

        if recover_persisted {
            let (native, expected) = load_handoff_row(&state, "default", &row.id).await?;
            let driver =
                Arc::new(crate::session::try_acquire_terminal_handoff_driver(&row.id)?.unwrap());
            let capture = capture_handoff_reservation(&state, &native, &expected).await?;
            let floor = state.acp_event_store.highest_seq(&row.id)?;
            drop(
                tokio::task::spawn_blocking(move || {
                    reserve_handoff_in(
                        native,
                        &expected,
                        HandoffContext::Discard,
                        (Some(TerminalConversation::Fresh), true),
                        floor,
                        capture,
                        driver,
                    )
                })
                .await??,
            );
            let (_, pending) = load_handoff_row(&state, "default", &row.id).await?;
            assert!(pending.terminal_handoff.unwrap().preserve_native_history);
        }

        let disabling = async {
            if recover_persisted {
                recover_pending_terminal_handoffs(&state, HandoffRecovery::Maintenance).await;
                None
            } else {
                Some(
                    acp_disable(State(state.clone()), Path(row.id.clone()), body)
                        .await
                        .into_response(),
                )
            }
        };
        tokio::pin!(disabling);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    response = &mut disabling => panic!("handoff ended before retirement: {:?}", response.map(|r| r.status())),
                    _ = tokio::task::yield_now() => {
                        if state.acp_supervisor.test_cancel_requested(&lease) { break; }
                    }
                }
            }
        })
        .await?;
        gate.open.notify_one();
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                response = &mut disabling => panic!(
                    "handoff ended before physical retirement: {:?}",
                    response.map(|r| r.status()),
                ),
                _ = control.terminated() => {}
            }
        })
        .await?;
        child.start_kill()?;
        child.wait().await?;
        control.exit(pid);
        if let Some(response) = tokio::time::timeout(Duration::from_secs(10), disabling).await? {
            let (status, json) = response_json(response).await?;
            assert_eq!(status, StatusCode::OK, "{json}");
        }
        _ = spawner.await?;
        tokio::time::timeout(Duration::from_secs(10), state.runtime.work.drain()).await?;
        let stored = crate::session::Storage::open_unwatched("default")?
            .load()?
            .into_iter()
            .find(|r| r.id == row.id)
            .unwrap();
        Ok((deleted.load(Ordering::SeqCst), stored))
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(unix)]
    async fn only_a_fresh_switch_deletes_a_captured_earlier_conversation() -> anyhow::Result<()> {
        // (body, the adapter got session/delete, Terminal view resumed the earlier conversation)
        for (body, deletes, resumed) in [
            (&b""[..], false, true),
            (br#"{"conversation":"continue"}"#, false, true),
            (br#"{"conversation":"fresh"}"#, true, false),
        ] {
            let name = String::from_utf8_lossy(body);
            let (deleted, stored) =
                switch_with_a_captured_earlier_worker(body, false, false).await?;
            assert_eq!(deleted, deletes, "{name}");
            assert_eq!(stored.runtime, View::Terminal, "{name}");
            assert_eq!(
                stored.agent_session_id.as_deref() == Some(EARLIER_SID),
                resumed,
                "{name}: {:?}",
                stored.agent_session_id
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn fresh_after_failed_kept_terminal_target_preserves_native_history() -> anyhow::Result<()>
    {
        for recover_persisted in [false, true] {
            let (deleted, stored) = switch_with_a_captured_earlier_worker(
                br#"{"conversation":"fresh"}"#,
                true,
                recover_persisted,
            )
            .await?;
            assert!(!deleted, "Fresh must not delete the failed native target");
            assert_eq!(stored.runtime, View::Terminal);
            assert!(stored.terminal_handoff.is_none());
            assert!(stored.lifecycle_reservation.is_none());
            assert_ne!(stored.agent_session_id.as_deref(), Some(EARLIER_SID));
        }
        Ok(())
    }

    const SWITCHED_SID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    type Launches = Arc<std::sync::Mutex<Vec<(Option<String>, bool)>>>;
    /// A Claude Session in Terminal view holding `SWITCHED_SID`, its transcript on disk when
    /// `transcript`.
    fn terminal_claude_conversation(home: &std::path::Path, transcript: bool) -> Instance {
        let project = home.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let project = project.to_str().unwrap();
        if transcript {
            let dir = home
                .join(".claude/projects")
                .join(crate::session::capture::encode_claude_project_path(project));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{SWITCHED_SID}.jsonl")), b"{}\n").unwrap();
        }
        let mut row = structured_claude_row("switch", project, None);
        row.runtime = View::Terminal;
        row.agent_session_id = Some(SWITCHED_SID.into());
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        row
    }

    /// Claude's `projects` becomes a file, so a lookup fails without saying "missing". Unlike a
    /// permission, this also stops root.
    fn make_transcripts_unreadable(home: &std::path::Path) {
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude/projects"), b"").unwrap();
    }

    async fn state_recording_launches(row: Instance) -> (Arc<AppState>, Launches) {
        let launches = Launches::default();
        let seen = launches.clone();
        let succeed = crate::server::test_support::succeeding_launcher();
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            vec![row],
            Arc::new(move |config, id| {
                seen.lock().unwrap().push((
                    config.stored_acp_session_id.clone(),
                    config.seed_history_replay,
                ));
                succeed(config, id)
            }),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        (state, launches)
    }

    /// One reconciler tick, which returns once the launches it started have ended.
    async fn reconciler_tick(state: &Arc<AppState>) {
        let now = Some(std::time::Instant::now());
        crate::server::acp_reconciler::reconcile_acp_workers(
            state,
            &mut Default::default(),
            &mut crate::server::acp_reconciler::ReapCadence {
                idle: now,
                rate_limit: now,
                terminal_repair: now,
                ..Default::default()
            },
            &mut Default::default(),
            &mut Default::default(),
            &mut Default::default(),
            &mut Default::default(),
        )
        .await;
    }

    async fn commit_switch(
        state: &Arc<AppState>,
        row: &Instance,
    ) -> (Instance, bool, crate::acp::supervisor::ResumeReservation) {
        let mut working = row.clone();
        let namespace = state.profile_namespace.clone().read_owned().await;
        let (import_terminal, reservation) =
            commit_structured_view(state, &mut working, None, "claude", namespace)
                .await
                .unwrap();
        (working, import_terminal, reservation)
    }

    /// The reconciler can start a switched Session before its enable does, or after a Daemon
    /// restart that the enable did not survive.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_reconciler_start_after_a_switch_loads_the_terminal_conversation() {
        for (case, transcript, restarted, expected) in [
            ("before the enable", true, false, (Some(SWITCHED_SID), true)),
            ("daemon restart", true, true, (Some(SWITCHED_SID), true)),
            ("unreadable", false, false, (Some(SWITCHED_SID), true)),
        ] {
            let home = crate::session::test_support::isolate_app_dir();
            let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
            let row = terminal_claude_conversation(home.path(), transcript);
            if case == "unreadable" {
                make_transcripts_unreadable(home.path());
            }
            let (mut state, mut launches) = state_recording_launches(row.clone()).await;
            drop(commit_switch(&state, &row).await);
            if restarted {
                let mut stored = crate::session::Storage::open_unwatched("default")
                    .unwrap()
                    .load()
                    .unwrap()
                    .remove(0);
                stored.source_profile = "default".into();
                (state, launches) = state_recording_launches(stored).await;
            }

            reconciler_tick(&state).await;

            let launches = launches.lock().unwrap();
            let launches: Vec<_> = launches
                .iter()
                .map(|(sid, replay)| (sid.as_deref(), *replay))
                .collect();
            assert_eq!(launches, [expected], "{case}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_enable_starts_fresh_when_claude_was_never_prompted() {
        let home = crate::session::test_support::isolate_app_dir();
        let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let row = terminal_claude_conversation(home.path(), false);
        let id = row.id.clone();
        let (state, launches) = state_recording_launches(row).await;

        assert_eq!(
            acp_enable(State(state.clone()), Path(id))
                .await
                .into_response()
                .status(),
            StatusCode::OK,
        );
        state.runtime.work.drain().await;
        assert_eq!(*launches.lock().unwrap(), [(None, false)]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_enable_carries_only_unchanged_first_start_approval() -> anyhow::Result<()> {
        for case in ["same setup", "reloaded registry", "previous epoch"] {
            let home = crate::session::test_support::isolate_app_dir();
            let mut registry = crate::plugin::install_test_registry(Vec::new());
            // CLI Terminal creation leaves a stopped row without an issued worker or conversation.
            let mut row = structured_claude_row("first start", home.path().to_str().unwrap(), None);
            row.runtime = View::Terminal;
            row.status = Status::Stopped;
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row.clone()],
            );
            let (launcher, launches) = crate::server::test_support::counting_failing_launcher();
            let state = crate::server::test_support::build_test_app_state_with_launcher(
                vec![row.clone()],
                launcher,
            );
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let epoch = if case == "previous epoch" {
                "previous-daemon"
            } else {
                state.runtime.epoch()
            };
            let acceptance = initial_launch::Acceptance::capture(epoch);
            initial_launch::record(&row.id, row.lifecycle_generation, &acceptance)?;
            if case == "reloaded registry" {
                drop(registry);
                registry = crate::plugin::install_test_registry(Vec::new());
            }

            let response = Box::pin(acp_enable(State(state.clone()), Path(row.id.clone())))
                .await
                .into_response();
            state.runtime.work.drain().await;
            let stored = crate::session::Storage::open_unwatched("default")?
                .load()?
                .remove(0);
            let same_setup = case == "same setup";
            if same_setup {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(stored.runtime, View::Structured);
            } else {
                assert_eq!(response.status(), StatusCode::CONFLICT, "{case}");
                assert_eq!(
                    response.headers()[crate::daemon::ERROR_CODE_HEADER],
                    "plugins_changed"
                );
                assert_eq!(stored.runtime, View::Terminal);
                assert_eq!(stored.status, Status::Stopped);
            }
            assert_eq!(
                launches.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(same_setup),
                "only unchanged setup reaches the launcher: {case}"
            );
            let generation = row.lifecycle_generation + u64::from(same_setup);
            assert_eq!(stored.lifecycle_generation, generation);
            assert_eq!(
                initial_launch::pending(&row.id)?,
                Some(initial_launch::Admission {
                    generation,
                    acceptance,
                })
            );
            drop(registry);
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_enable_leaves_unresolved_establishment_evidence_in_terminal() {
        use crate::acp::establishment::{
            EstablishmentExpected, EstablishmentRecovery, EstablishmentRecoveryAction,
        };

        let home = crate::session::test_support::isolate_app_dir();
        let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let mut row = terminal_claude_conversation(home.path(), false);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let recovery = EstablishmentRecovery {
            expected: EstablishmentExpected::capture(&row, &storage).unwrap(),
            action: EstablishmentRecoveryAction::Fresh,
        };
        let attempt = row
            .arm_acp_establishment(&storage, Some(&recovery))
            .unwrap();
        row.block_acp_establishment(
            &storage,
            &attempt,
            crate::acp::establishment::EstablishmentBlockReason::OutcomeUnknown,
        )
        .unwrap();
        crate::server::test_support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
        let (state, launches) = state_recording_launches(row.clone()).await;
        let namespace = state.profile_namespace.clone().read_owned().await;
        let mut working = row.clone();
        let refusal = commit_structured_view(&state, &mut working, None, "claude", namespace)
            .await
            .expect_err("unresolved evidence still requires a conversation choice");
        assert_eq!(refusal.status(), StatusCode::CONFLICT);
        assert!(launches.lock().unwrap().is_empty());
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.runtime, View::Terminal);
        assert_eq!(stored.acp_establishment, row.acp_establishment);
        assert_eq!(stored.lifecycle_generation, row.lifecycle_generation);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_enable_imports_a_conversation_whose_transcript_it_cannot_read() {
        let home = crate::session::test_support::isolate_app_dir();
        let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let row = terminal_claude_conversation(home.path(), false);
        make_transcripts_unreadable(home.path());
        let (state, launches) = state_recording_launches(row.clone()).await;
        let (switched, import_terminal, reservation) = commit_switch(&state, &row).await;

        spawn_enabled_worker(
            state.clone(),
            switched,
            "claude".into(),
            None,
            import_terminal,
            reservation,
        );
        state.runtime.work.drain().await;

        assert_eq!(
            *launches.lock().unwrap(),
            [(Some(SWITCHED_SID.to_string()), true)]
        );
    }

    /// A sandbox whose store the host can't resolve yet says nothing about the transcript.
    #[test]
    #[serial_test::serial]
    fn a_sandboxed_conversation_the_host_cannot_look_up_is_carried_unseen() {
        let home = crate::session::test_support::isolate_app_dir();
        let mut row = terminal_claude_conversation(home.path(), false);
        crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
        row.sandbox_store_generation = 0;

        assert_eq!(
            structured_seed_for(&row, "claude", Some(SWITCHED_SID))
                .0
                .stored_acp_session_id
                .as_deref(),
            Some(SWITCHED_SID)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_second_click_on_the_switch_starts_nothing() {
        let home = crate::session::test_support::isolate_app_dir();
        let _ambient = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let row = terminal_claude_conversation(home.path(), true);
        let (state, launches) = state_recording_launches(row.clone()).await;
        let click = || acp_enable(State(state.clone()), Path(row.id.clone()));

        let (first, second) = tokio::join!(click(), click());
        assert_eq!(first.into_response().status(), StatusCode::OK);
        assert_eq!(second.into_response().status(), StatusCode::OK);
        state.runtime.work.drain().await;
        let one_start = [(Some(SWITCHED_SID.to_string()), true)];
        assert_eq!(*launches.lock().unwrap(), one_start, "two clicks");

        // The tick reaps a worker that has no registry record, and the fake launch writes none.
        let _runner =
            crate::acp::supervisor::test_support::save_agent_record(&row.id, "claude", true);
        reconciler_tick(&state).await;
        assert_eq!(*launches.lock().unwrap(), one_start, "next tick");
        assert_eq!(startup_errors(&state, &row.id), Vec::<String>::new());
    }

    fn startup_errors(state: &AppState, id: &str) -> Vec<String> {
        state.acp_supervisor.flush_events();
        state
            .acp_event_store
            .replay_from(id, 0)
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                crate::acp::Event::AgentStartupError { message, .. } => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    /// A switch that keeps its target commits AoE's conversation, so any selector conflicts. An
    /// owed switch asks without one: only a conversation AoE holds makes it end.
    #[test]
    #[serial_test::serial]
    fn the_command_selector_conflicts_only_beside_a_conversation_aoe_holds() {
        let _home = crate::session::test_support::isolate_app_dir();
        let selects = "claude --resume old-id";
        let held = || Some("sid-aoe".to_string());
        let pinned = ResumeIntent::Use("sid-aoe".into());
        // (command, AoE id, intent, conflicts when the switch keeps its target, when it doesn't)
        let cases = [
            (selects, None, ResumeIntent::Default, true, false),
            (selects, held(), ResumeIntent::Default, true, true),
            (selects, None, pinned, true, true),
            (selects, held(), ResumeIntent::Cleared, true, false),
            ("claude", held(), ResumeIntent::Default, false, false),
        ];
        let mut mismatches = Vec::new();
        for (command, sid, intent, keeping, owed) in cases {
            let mut row = structured_claude_row(command, "/tmp/selector", None);
            row.command = command.into();
            row.agent_session_id = sid.clone();
            row.resume_intent = intent.clone();
            let seen = [true, false].map(|keeps| command_selector_conflicts(&row, keeps));
            if seen != [keeping, owed] {
                mismatches.push(format!("{command}, {sid:?}, {intent:?}: {seen:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    }

    /// A view switch records the Terminal conversation before a worker loads it. If none does,
    /// the switch back must still find it, although the sandbox's store proves nothing here.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_sandboxed_conversation_no_worker_loaded_switches_back() -> anyhow::Result<()> {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(home.path());
        let project = tempfile::tempdir()?;
        // (case, import marker, last assigned id, switches back)
        let cases = [
            ("seen", Some(true), None, true),
            ("unseen", None, None, true),
            ("earlier visit", Some(true), Some(SWITCHED_SID), true),
            ("earlier conversation", Some(true), Some("sid-other"), true),
            ("loaded", None, Some(SWITCHED_SID), false),
        ];
        let rows: Vec<Instance> = cases
            .iter()
            .map(|(case, import, _, _)| {
                let mut row = structured_claude_row(
                    case,
                    project.path().to_str().unwrap(),
                    Some(SWITCHED_SID),
                );
                crate::session::test_support::sandbox_needing_login(home.path(), &mut row);
                row.agent_session_id = Some(SWITCHED_SID.into());
                row.import_pending = *import;
                // Owes no launch, so the switch needs no container.
                row.archived_at = Some(crate::time::Timestamp::now());
                row
            })
            .collect();
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_native_test_app_state(rows.clone()).await;

        for (row, (case, _, assigned, switches)) in rows.iter().zip(cases) {
            if let Some(sid) = assigned {
                state.acp_event_store.record(
                    &row.id,
                    1,
                    &crate::acp::Event::AcpSessionAssigned {
                        acp_session_id: sid.into(),
                        connection_ready: false,
                        native_subject: None,
                    },
                    &crate::acp::event_sender::EventMetadata::history(),
                )?;
            }
            let checked = acp_terminal_check(State(state.clone()), Path(row.id.clone())).await;
            let (_, checked) = response_json(checked).await?;
            let response = acp_disable(
                State(state.clone()),
                Path(row.id.clone()),
                axum::body::Bytes::new(),
            )
            .await
            .into_response();
            let (status, body) = response_json(response).await?;
            let stored = crate::session::Storage::open_unwatched("default")?
                .load()?
                .into_iter()
                .find(|r| r.id == row.id)
                .unwrap();
            assert_eq!(stored.agent_session_id.as_deref(), Some(SWITCHED_SID));
            if switches {
                assert_eq!(checked["reason"], "earlier_conversation", "{case}");
                assert_eq!(status, StatusCode::OK, "{case}: {body}");
                assert_eq!(stored.runtime, View::Terminal, "{case}");
                assert_eq!(stored.acp_session_id, None, "{case}");
            } else {
                assert_eq!(checked["reason"], "sandboxed", "{case}");
                assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
                assert_eq!(stored.runtime, View::Structured, "{case}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_superseded_handoff_ends_and_preserves_newer_lifecycle_ownership(
    ) -> anyhow::Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let project = tempfile::tempdir()?;
        let path = project.path().to_str().unwrap();
        let stale = |title| {
            let mut row = structured_claude_row(title, path, Some("sid-stale"));
            row.lifecycle_generation = 3;
            row.terminal_handoff = Some(Box::new(
                crate::session::test_support::launch_owed_handoff(&row),
            ));
            row.lifecycle_generation = 5;
            row.status = Status::Starting;
            row
        };
        let open = stale("open");
        let mut archived = stale("archived");
        archived.archive();
        let mut purging = stale("purging");
        purging.status = Status::Idle;
        let old_intent = purging.terminal_handoff.take();
        purging.try_acquire_lifecycle_reservation(
            crate::session::LifecycleOperation::Purge,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )?;
        purging.terminal_handoff = old_intent;
        let rows = vec![open, archived, purging];
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let mut cached = rows.clone();
        cached[2].status = Status::Deleting;
        let state = crate::server::test_support::build_test_app_state(cached);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        for mode in [HandoffRecovery::Maintenance, HandoffRecovery::Startup] {
            recover_pending_terminal_handoffs(&state, mode).await;
            let stored = crate::session::Storage::open_unwatched("default")?.load()?;
            for (before, disk_status, runtime_status) in [
                (&rows[0], Status::Error, Status::Error),
                (&rows[1], Status::Error, Status::Error),
                (&rows[2], Status::Idle, Status::Deleting),
            ] {
                let disk = stored.iter().find(|row| row.id == before.id).unwrap();
                let runtime = find_instance(&state, &before.id).await.unwrap();
                assert_eq!(disk.status, disk_status, "{}", before.title);
                assert_eq!(runtime.status, runtime_status, "{}", before.title);
                // Only a row the handoff owned the status of says why it ended.
                let reason =
                    Instance::handoff_dropped("a newer change to the Session replaced the switch");
                assert_eq!(
                    runtime.last_error.as_deref(),
                    (runtime_status == Status::Error).then_some(reason.as_str()),
                    "{}",
                    before.title
                );
                for after in [disk, &runtime] {
                    assert!(after.terminal_handoff.is_none(), "{}", before.title);
                    assert_eq!(after.runtime, View::Structured);
                    assert_eq!(after.archived_at, before.archived_at);
                    assert_eq!(after.lifecycle_generation, before.lifecycle_generation);
                    assert_eq!(after.lifecycle_reservation, before.lifecycle_reservation);
                }
            }
        }
        Ok(())
    }
}
