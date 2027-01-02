//! The ensure-* lifecycle endpoints and terminal attach/kill.

use super::*;

pub async fn stop_auxiliary(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<crate::daemon::StopAuxiliaryBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let Json(target) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    match crate::server::pane::stop_native_auxiliary(
        &state,
        &id,
        crate::server::pane::AuxiliaryStopRequest::Target(target),
    )
    .await
    {
        Ok(cursor) => crate::server::runtime::mutation_response(&cursor, StatusCode::NO_CONTENT),
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::tmux::LegacyToolUnavailable>() {
                return (StatusCode::CONFLICT,
                    Json(serde_json::json!({"error":"legacy_tool_ownership_unavailable", "message":error.to_string()})))
                    .into_response();
            }
            if error.is::<crate::server::pane::AuxiliaryTargetUnavailable>() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error":"auxiliary_target_unavailable"})),
                )
                    .into_response();
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "auxiliary stop failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

pub async fn ensure_tool(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<crate::daemon::EnsureToolBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    let Some(mut instance) = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
    else {
        return crate::server::api::session_not_found();
    };
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state.clone(),
            &instance.source_profile,
            None,
        )?;
        let legacy_scope = if body.adoption.is_some() {
            let loaded = crate::server::reload::load_all_profiles(&worker_state.file_watch)
                .map_err(|error| error.source.context(crate::session::NativeStoreUnavailable))?;
            Some(crate::server::pane::legacy_tool_scope(
                &loaded.instances,
                &loaded.metadata.raw_tool_names,
            ))
        } else {
            None
        };
        let (tool, created) = instance.start_tool_with_size_in(
            &body.tool_name,
            body.size.map(|size| (size.cols.get(), size.rows.get())),
            &native,
            body.adoption.as_ref(),
            legacy_scope.as_ref(),
            body.only_if_running,
        )?;
        let target = crate::session::AuxiliaryTarget::Tool {
            tool_name: body.tool_name,
        };
        let receipt = (!created).then(|| {
            let name = tool.session_name();
            let only = body.only_if_running;
            crate::server::pane::auxiliary_receipt(
                &native,
                &mut instance,
                target.clone(),
                name,
                only,
            )
        });
        Ok((tool, receipt, instance, target))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    drop(guard);
    drop(namespace);
    let result = match result {
        Ok((tool, None, instance, target)) => {
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                tool.wait_until_ready()?;
                Ok((tool, None, instance, target))
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
        }
        Ok(result) => Ok(result),
        Err(error) => Err(error),
    };
    let result = match result {
        Ok((tool, receipt, instance, target)) => {
            let identity = (
                instance.lifecycle_generation,
                instance.source_profile.clone(),
            );
            let created = receipt.is_none();
            match receipt {
                Some(receipt) => crate::server::pane::publish_receipt(&state, &id, receipt).await,
                None => {
                    let name = tool.session_name().to_owned();
                    crate::server::pane::publish_auxiliary_after_ensure(
                        &state, instance, target, name,
                    )
                    .await
                }
            }
            .map(|(cursor, receipt)| (tool, created, cursor, identity, receipt))
        }
        Err(error) => Err(error),
    };
    let (tool, created, cursor, (lifecycle_generation, profile), receipt) = match result {
        Ok(tool) => tool,
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if let Some(response) =
                super::lifecycle::sandbox_migration_response(&state, &id, &error).await
            {
                return response;
            }
            if error.is::<crate::tmux::LegacyToolUnavailable>() {
                return (StatusCode::CONFLICT,
                    Json(serde_json::json!({"error":"legacy_tool_ownership_unavailable", "message":error.to_string()})))
                    .into_response();
            }
            if error.is::<crate::session::ToolLaunchUnavailable>() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": "tool_unavailable"})),
                )
                    .into_response();
            }
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "tool ensure failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    crate::server::runtime::mutation_response(
        &cursor,
        Json(crate::daemon::TerminalTarget {
            tmux_session: tool.session_name().to_owned(),
            status: if created {
                crate::daemon::TerminalTargetStatus::Created
            } else {
                crate::daemon::TerminalTargetStatus::Exists
            },
            lifecycle_generation,
            profile,
            agent_process_confirmed: false,
            agent_pane_id: None,
            agent_pane_identity: None,
            input_pane: Some(receipt),
        }),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("AoE could not safely move the shell occupying the agent pane. Inspect it first. Use Restart only if you intend to replace it.")]
pub(super) struct RestoredShellCollision;

fn unique_shell_row_identity(state: &AppState, row: &Instance) -> anyhow::Result<bool> {
    let short = crate::util::truncate_id(&row.id, 8);
    let loaded = crate::server::reload::load_all_profiles(&state.file_watch)?;
    let mut matches = loaded
        .instances
        .iter()
        .filter(|peer| crate::util::truncate_id(&peer.id, 8) == short);
    Ok(matches
        .next()
        .is_some_and(|peer| peer.id == row.id && peer.source_profile == row.source_profile)
        && matches.next().is_none())
}

/// Called under the session title and lifecycle locks, before reserving a launch.
pub(super) fn move_restored_shell_aside(
    row: &Instance,
    state: &AppState,
    pane: &crate::daemon::LegacyToolObservation,
    resume_policy: crate::session::ResumeAttemptPolicy,
) -> anyhow::Result<bool> {
    if row.is_structured()
        || row.is_sandboxed()
        || row.terminal_handoff.is_some()
        || row.unproven_native_birth_generation.is_some()
        || !row.terminal_launch_resolves_command()
        || row.expects_shell()
        || !row.launches_agent_for_terminal_pane()
    {
        return Ok(false);
    }
    let name = crate::tmux::unique_agent_session_name(&row.id)?
        .ok_or(crate::session::LaunchIndeterminateCause::OwnershipUnproven)?;
    let Some(shell) =
        crate::tmux::utils::RestoredShell::observe(&name).map_err(|_| RestoredShellCollision)?
    else {
        return Ok(false);
    };
    anyhow::ensure!(
        shell.observation() == pane && unique_shell_row_identity(state, row)?,
        RestoredShellCollision
    );
    // Leave the shell in place if the launch this makes room for would be refused.
    crate::session::config::enforce_sandbox(row.is_sandboxed())?;
    row.check_resume_attempt(resume_policy)?;
    shell
        .move_aside(&name, &shell.destination())
        .map_err(|_| RestoredShellCollision)?;
    Ok(true)
}

pub async fn ensure_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<
        Option<Json<crate::daemon::StartSessionBody>>,
        axum::extract::rejection::JsonRejection,
    >,
) -> impl IntoResponse {
    super::lifecycle::prepare_agent_session(
        state,
        id,
        body,
        super::lifecycle::AgentPreparation::Ensure,
        None,
    )
    .await
}

/// Admit native input to a running agent without entering the launch path.
pub async fn terminal_attach_target(
    State(state): State<Arc<AppState>>,
    principal: Option<axum::Extension<crate::server::principal::Principal>>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<crate::daemon::TerminalAttachQuery>,
) -> axum::response::Response {
    use crate::daemon::{lookup_session, ApiErrorCode, SessionLookupError, RUNTIME_EPOCH_HEADER};
    use crate::server::api::api_error_with_code_header as refuse;
    use crate::server::principal::{authorize, Capability};

    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if !authorize(principal.as_deref(), Capability::NativeInteraction) {
        return refuse(
            ApiErrorCode::AccessPolicyDenied,
            "Attach requires the local Daemon.",
        );
    }
    let mut epochs = headers.get_all(RUNTIME_EPOCH_HEADER).iter();
    if epochs.next().map(|value| value.as_bytes()) != Some(state.runtime.epoch().as_bytes())
        || epochs.next().is_some()
    {
        return refuse(
            ApiErrorCode::RuntimeEpochMismatch,
            "Reconnect to the Daemon before attaching.",
        );
    }

    if query.identifier.is_empty() {
        return refuse(
            ApiErrorCode::SessionNotFound,
            "Specify a session ID or title.",
        );
    }

    let selection_busy = || attach_busy(ApiErrorCode::AttachSelectionBusy);
    let Ok(namespace) = state.profile_namespace.clone().try_read_owned() else {
        return selection_busy();
    };
    let selected = {
        let Ok(_publication) = state.publication.try_read() else {
            return selection_busy();
        };
        let Ok(health) = state.canonical_health.try_read() else {
            return selection_busy();
        };
        if *health != crate::daemon::RuntimeHealth::Healthy {
            return attach_target_unavailable();
        }
        let Ok(metadata) = state.canonical_metadata.try_read() else {
            return selection_busy();
        };
        let profile = if query.profile.is_empty() {
            &metadata.default_profile
        } else {
            &query.profile
        };
        if !metadata.profiles.iter().any(|entry| &entry.name == profile) {
            return refuse(
                ApiErrorCode::ProfileNotFound,
                "That profile does not exist on the Daemon.",
            );
        }
        let Ok(rows) = state.instances.try_read() else {
            return selection_busy();
        };
        let scoped = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| &row.source_profile == profile);
        match lookup_session(&query.identifier, scoped.clone()) {
            Ok((_, row))
                if !row.id.starts_with(&query.identifier)
                    && scoped
                        .filter(|(_, candidate)| {
                            if row.title == query.identifier {
                                candidate.title == query.identifier
                            } else {
                                candidate.project_path == query.identifier
                            }
                        })
                        .nth(1)
                        .is_some() =>
            {
                return ambiguous_attach_target();
            }
            Ok((_, row))
                if rows
                    .iter()
                    .filter(|other| other.id == row.id)
                    .nth(1)
                    .is_some() =>
            {
                return refuse(
                    ApiErrorCode::StaleTarget,
                    "The same session ID appears in more than one profile. The Daemon could not verify which pane belongs to this session.",
                );
            }
            Ok((_, row)) if row.is_structured() => {
                return refuse(
                    ApiErrorCode::SurfaceUnavailable,
                    format!(
                        "This is a Structured session. Use `aoe acp attach -- {}` instead.",
                        shell_words::quote(&row.id),
                    ),
                );
            }
            Ok((_, row)) => row.clone(),
            Err(SessionLookupError::Ambiguous { .. }) => return ambiguous_attach_target(),
            Err(_) => {
                return refuse(
                    ApiErrorCode::SessionNotFound,
                    "No session matches in that profile.",
                )
            }
        }
    };
    let namespace = Arc::new(namespace);
    let selected = Arc::new(selected);
    let deadline = tokio::time::Instant::now() + ATTACH_BUSY_LIMIT;
    // The CLI cannot retry this: selecting by title again could find another Session.
    let observed = loop {
        let observed = match state.instance_lock(&selected.id).await.try_lock_owned() {
            Ok(lock) => {
                let (state, selected) = (state.clone(), selected.clone());
                let guards = (namespace.clone(), lock);
                tokio::task::spawn_blocking(move || {
                    let _guards = guards;
                    observe_terminal_attach_target(&state, &selected)
                })
                .await
                .unwrap_or_else(|error| Err(error.into()))
            }
            Err(_) => Err(AttachTargetBusy.into()),
        };
        match observed {
            Err(error)
                if error.is::<AttachTargetBusy>() && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(ATTACH_BUSY_POLL).await;
            }
            observed => break observed,
        }
    };
    match observed {
        Ok(target) => (
            [
                (RUNTIME_EPOCH_HEADER, state.runtime.epoch()),
                ("cache-control", "no-store"),
            ],
            Json(target),
        )
            .into_response(),
        Err(error) => attach_target_rejection(&state, &selected, error),
    }
}

fn attach_target_rejection(
    state: &AppState,
    row: &Instance,
    error: anyhow::Error,
) -> axum::response::Response {
    use crate::daemon::ApiErrorCode;
    use crate::server::api::api_error_with_code_header as refuse;

    if error.is::<AttachTargetBusy>() {
        return attach_busy(ApiErrorCode::LifecycleLocked);
    }
    if error.is::<crate::tmux::InputTargetChanged>() {
        return refuse(
            ApiErrorCode::StaleTarget,
            "The selected pane changed. Attach again to select it anew.",
        );
    }
    if error.is::<crate::session::SessionGone>() {
        return refuse(
            ApiErrorCode::SessionNotFound,
            "The session no longer exists.",
        );
    }
    if error.is::<crate::session::PaneNotRunning>() {
        return refuse(
            ApiErrorCode::SessionNotRunning,
            format!(
                "The session is not running. Start it with `{}`. \
                 If its pane is still available, `{}` shows its last output.",
                attach_session_command(row, "start"),
                attach_session_command(row, "capture"),
            ),
        );
    }
    if error.is::<crate::session::LaunchIndeterminateCause>() {
        return refuse(
            ApiErrorCode::LaunchIndeterminate,
            format!(
                "AoE could not confirm that the pane belongs to the session. Nothing was attached. \
                 Inspect its output with `{}`.",
                attach_session_command(row, "capture"),
            ),
        );
    }
    lifecycle_rejection(state, &error).unwrap_or_else(|| {
        tracing::warn!(target: "http.api.sessions", %error, "native attach admission failed");
        attach_target_unavailable()
    })
}

fn attach_session_command(row: &Instance, verb: &str) -> String {
    format!(
        "aoe --profile={} session {verb} -- {}",
        shell_words::quote(&row.source_profile),
        shell_words::quote(&row.id),
    )
}

fn ambiguous_attach_target() -> axum::response::Response {
    crate::server::api::api_error_with_code_header(
        crate::daemon::ApiErrorCode::AmbiguousSession,
        "More than one session matches. Specify its full ID.",
    )
}

/// Outlasts the Daemon's own reloads and status writes, which hold the same locks.
const ATTACH_BUSY_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);
const ATTACH_BUSY_POLL: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Debug, thiserror::Error)]
#[error("Terminal attach admission is busy")]
struct AttachTargetBusy;

fn attach_busy(code: crate::daemon::ApiErrorCode) -> axum::response::Response {
    crate::server::api::api_error_with_code_header(
        code,
        "The session is busy. Nothing was attached. Try again when the other operation finishes.",
    )
}

fn attach_target_unavailable() -> axum::response::Response {
    crate::server::api::api_error_with_code_header(
        crate::daemon::ApiErrorCode::MaintenanceUnavailable,
        "The Daemon could not verify the pane. Check the session before attaching again.",
    )
}

fn observe_terminal_attach_target(
    state: &AppState,
    selected: &Instance,
) -> anyhow::Result<crate::daemon::TerminalAttachTarget> {
    let storage =
        crate::session::Storage::open(&selected.source_profile, state.file_watch.clone())?;
    let _title =
        crate::session::try_acquire_session_title_lock(&selected.id)?.ok_or(AttachTargetBusy)?;
    let _lifecycle = storage
        .try_acquire_instance_lifecycle_lock(&selected.id)?
        .ok_or(AttachTargetBusy)?;
    let (rows, _) = storage
        .try_load_complete_with_groups()?
        .ok_or(AttachTargetBusy)?;
    let mut matches = rows.into_iter().filter(|row| row.id == selected.id);
    let mut row = matches.next().ok_or(crate::session::SessionGone)?;
    anyhow::ensure!(
        matches.next().is_none()
            && row.created_at == selected.created_at
            && row.lifecycle_generation == selected.lifecycle_generation
            && row.title == selected.title
            && row.tool == selected.tool
            && row.active_execution == selected.active_execution
            && !row.is_structured(),
        crate::tmux::InputTargetChanged
    );
    row.source_profile.clone_from(&selected.source_profile);
    anyhow::ensure!(!row.is_trashed(), crate::session::StartBlocked::Trashed);
    row.check_auxiliary_lifecycle()?;
    anyhow::ensure!(
        row.status != Status::Stopped,
        crate::session::PaneNotRunning
    );

    {
        let _publication = state.publication.try_read().map_err(|_| AttachTargetBusy)?;
        let health = state
            .canonical_health
            .try_read()
            .map_err(|_| AttachTargetBusy)?;
        anyhow::ensure!(
            *health == crate::daemon::RuntimeHealth::Healthy,
            crate::session::NativeStoreUnavailable
        );
        let rows = state.instances.try_read().map_err(|_| AttachTargetBusy)?;
        anyhow::ensure!(
            rows.iter()
                .filter(|other| other.id == row.id)
                .nth(1)
                .is_none(),
            crate::tmux::InputTargetChanged
        );
    }

    let (name, observed) = observe_agent_pane(&row, None)?.ok_or(crate::session::PaneNotRunning)?;
    anyhow::ensure!(row.pane_is_live(&observed)?, crate::session::PaneNotRunning);
    let pane = crate::tmux::Session::from_name(&name).observe_input_pane(&observed.pane_id)?;
    anyhow::ensure!(
        pane.identity.session_id == observed.session_id
            && pane.identity.pane_pid == observed.pane_pid,
        crate::tmux::InputTargetChanged
    );
    anyhow::ensure!(
        state.runtime.tmux_socket() == Some(pane.server.socket.as_str()),
        crate::tmux::InputTargetChanged
    );
    let pid = pane
        .identity
        .pane_pid
        .ok_or(crate::tmux::InputTargetChanged)?;
    let pane_birth =
        crate::process::process_birth_identity(pid)?.ok_or(crate::tmux::InputTargetChanged)?;
    let target = crate::daemon::TerminalAttachTarget {
        id: row.id,
        profile: row.source_profile,
        lifecycle_generation: row.lifecycle_generation,
        pane,
        pane_birth,
    };
    crate::tmux::Session::verify_native_attach_target(&target)?;
    storage.verify_bound_profile()?;
    Ok(target)
}

pub(crate) fn ready_agent_session(instance: &mut Instance) -> anyhow::Result<Option<String>> {
    let Some((name, waiting)) =
        agent_pane_in(instance, None, true, true, |name, _, _| name.to_owned())?
    else {
        return Ok(None);
    };
    if !waiting {
        instance.sandbox_idle_required_generation = None;
    }
    Ok(Some(name))
}

/// Like [`ready_agent_session`] but never trusts a hook status file: an agent
/// that exited to a live shell leaves it behind, so automatic input must see
/// the pane itself running something other than a shell.
pub(crate) fn ready_agent_session_for_automatic_input(
    instance: &Instance,
) -> anyhow::Result<Option<String>> {
    Ok(
        agent_pane_in(instance, None, false, true, |name, _, _| name.to_owned())?
            .map(|(name, _)| name),
    )
}

/// [`ready_agent_session_for_automatic_input`], as the `#{pane_id}` the check
/// saw, so a later capture and send address that pane and no other.
pub(crate) fn ready_agent_pane_for_automatic_input(
    instance: &Instance,
) -> anyhow::Result<Option<String>> {
    Ok(agent_pane_in(instance, None, false, true, |_, pane, _| {
        pane.pane_id.clone()
    })?
    .map(|(pane, _)| pane))
}

/// The observed Agent pane, even while its launch still awaits first idle evidence.
pub(crate) fn observed_agent_pane_for_automatic_input(
    instance: &Instance,
) -> anyhow::Result<Option<String>> {
    Ok(observe_agent_pane(instance, None)?.map(|(_, pane)| pane.pane_id))
}

pub(super) fn captured_agent_ready(
    instance: &mut Instance,
    pane: &crate::daemon::LegacyToolObservation,
    trust_hook_status: bool,
    require_idle_evidence: bool,
) -> anyhow::Result<bool> {
    let Some((_, waiting)) = agent_pane_in(
        instance,
        Some(pane),
        trust_hook_status,
        require_idle_evidence,
        |_, _, _| (),
    )?
    else {
        return Ok(false);
    };
    if !waiting {
        instance.sandbox_idle_required_generation = None;
    }
    Ok(true)
}

fn agent_pane_in<T>(
    instance: &Instance,
    expected: Option<&crate::daemon::LegacyToolObservation>,
    trust_hook_status: bool,
    require_idle_evidence: bool,
    ready: impl FnOnce(&str, &crate::tmux::PaneMetadata, bool) -> T,
) -> anyhow::Result<Option<(T, bool)>> {
    let Some((name, pane)) = observe_agent_pane(instance, expected)? else {
        return Ok(None);
    };
    let mut waiting = false;
    match instance.pane_readiness(&pane, trust_hook_status)? {
        crate::session::PaneReadiness::Ready => {}
        crate::session::PaneReadiness::WaitingForIdleScreen if require_idle_evidence => {
            return Err(crate::session::LaunchIndeterminateCause::StabilizationExpired.into());
        }
        crate::session::PaneReadiness::WaitingForIdleScreen => waiting = true,
        crate::session::PaneReadiness::Unavailable if require_idle_evidence => {
            return Err(crate::session::LaunchIndeterminateCause::ObservationFailed.into());
        }
        crate::session::PaneReadiness::Unavailable => waiting = true,
        crate::session::PaneReadiness::NotReady => return Ok(None),
    }
    let agent_process_confirmed = !instance.expects_shell()
        && pane.pane_current_command.as_deref().is_some_and(|command| {
            !crate::tmux::utils::is_pane_running_shell_command(
                command,
                pane.pane_start_command_is_protected,
            )
        });
    Ok(Some((
        ready(&name, &pane, agent_process_confirmed),
        waiting,
    )))
}

fn observe_agent_pane(
    instance: &Instance,
    expected: Option<&crate::daemon::LegacyToolObservation>,
) -> anyhow::Result<Option<(String, crate::tmux::PaneMetadata)>> {
    anyhow::ensure!(
        instance.terminal_handoff.is_none(),
        crate::session::LaunchIndeterminateCause::OwnershipUnproven
    );
    let Some(name) = crate::tmux::unique_agent_session_name(&instance.id)? else {
        return Ok(None);
    };
    let deadline = crate::tmux::TmuxCommandDeadline::new();
    let pane = match expected {
        Some(target) => {
            crate::tmux::agent_pane_metadata_on_server(&name, &target.server, &deadline)?
        }
        None => crate::tmux::agent_pane_metadata_by_name(&name, &deadline)?,
    };
    let Some(pane) = pane else {
        return Ok(None);
    };
    if crate::tmux::SessionKind::of(&name, pane.session_kind.as_deref())
        != Some(crate::tmux::SessionKind::Agent)
        || expected.is_some_and(|target| {
            pane.session_id != target.identity.session_id
                || pane.pane_id != target.identity.pane_id
                || pane.pane_pid != target.identity.pane_pid
        })
    {
        return Ok(None);
    }
    Ok(Some((name, pane)))
}

#[derive(Debug, thiserror::Error)]
#[error("Agent pane is not ready")]
struct AgentTargetUnavailable;

pub(super) fn indeterminate_launch_response(
    cause: crate::session::LaunchIndeterminateCause,
) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        crate::daemon::ApiErrorCode::LaunchIndeterminate.header(),
        Json(serde_json::json!({
            "error": "launch_indeterminate", "cause": cause.as_str(), "message": cause.message(),
        })),
    )
        .into_response()
}

pub(super) fn resume_failed_response(sid: String) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        crate::daemon::ApiErrorCode::ResumeFailed.header(),
        Json(serde_json::json!({
            "error": "resume_failed", "message": "Resume failed; preserved for explicit retry", "resume_session_id": sid,
        })),
    )
        .into_response()
}

pub(super) async fn agent_target_response(
    state: &Arc<AppState>,
    id: &str,
    outcome: Option<crate::session::StartOutcome>,
    launch_generation: Option<u64>,
    only_if_running: bool,
    require_idle_evidence: bool,
) -> axum::response::Response {
    use crate::session::StartOutcome;
    let already_running = outcome.is_none();
    let resume_outcome = match outcome {
        None => None,
        Some(StartOutcome::Resumed) => Some("resumed"),
        Some(StartOutcome::Fresh) => Some("fresh"),
        Some(StartOutcome::ResumeFailed { sid }) => return resume_failed_response(sid),
        Some(StartOutcome::Indeterminate { cause }) => return indeterminate_launch_response(cause),
    };
    let Some(mut instance) = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
    else {
        return crate::server::api::session_not_found();
    };
    if launch_generation.is_some_and(|generation| generation != instance.lifecycle_generation) {
        return agent_target_error(
            state,
            crate::session::LifecycleReservationError::Superseded.into(),
        );
    }
    if instance.is_structured() {
        return crate::server::api::api_error_with_code_header(
            crate::daemon::ApiErrorCode::SurfaceUnavailable,
            "This Session runs in Structured view only and has no terminal.",
        );
    }
    if resume_outcome.is_some() {
        instance = match tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            instance.wait_for_pane_ready()?;
            Ok(instance)
        })
        .await
        {
            Ok(Ok(instance)) => instance,
            Ok(Err(error)) => return agent_target_error(state, error),
            Err(error) => return agent_target_error(state, error.into()),
        };
    }
    let namespace = state.profile_namespace.read().await;
    let lock = state.instance_lock(id).await;
    let guard = lock.lock().await;
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        use crate::session::SessionStore;
        let read_only = worker_state.read_only;
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state,
            &instance.source_profile,
            None,
        )?;
        let generation = instance.lifecycle_generation;
        let title = instance.title.clone();
        let ownership = instance.acquire_auxiliary_locks_in(&native)?;
        anyhow::ensure!(
            instance.lifecycle_generation == generation && instance.title == title,
            crate::session::LifecycleReservationError::Superseded
        );
        anyhow::ensure!(!instance.is_structured(), AgentTargetUnavailable);
        native.configuration(Some(&instance.source_profile))?;
        let (
            (name, agent_process_confirmed, agent_pane_id, agent_pane_identity, input_pane),
            waiting,
        ) = agent_pane_in(
            &instance,
            None,
            true,
            require_idle_evidence,
            |name, pane, confirmed| {
                let eligible = already_running && confirmed;
                let identity = if eligible && pane.pane_pid.is_some() {
                    crate::tmux::Session::from_name(name)
                        .agent_pane_identity(
                            &pane.pane_id,
                            &crate::tmux::TmuxCommandDeadline::new(),
                        )
                        .ok()
                        .flatten()
                        .filter(|identity| {
                            Some(identity.pane_pid) == pane.pane_pid
                                && Some(identity.foreground_command.as_str())
                                    == pane.pane_current_command.as_deref()
                        })
                } else {
                    None
                };
                let input_pane = crate::tmux::Session::from_name(name)
                    .observe_input_pane(&pane.pane_id)
                    .and_then(|receipt| {
                        anyhow::ensure!(
                            receipt.identity.pane_pid == pane.pane_pid,
                            crate::tmux::InputTargetChanged
                        );
                        Ok(receipt)
                    });
                (
                    name.to_owned(),
                    confirmed,
                    eligible.then(|| pane.pane_id.clone()),
                    identity,
                    input_pane,
                )
            },
        )?
        .ok_or(AgentTargetUnavailable)?;
        let input_pane = match input_pane {
            Err(error) if only_if_running => {
                let ended = error.is::<crate::tmux::InputTargetChanged>()
                    || crate::tmux::utils::pane_ended(&name);
                anyhow::ensure!(!ended, AgentTargetUnavailable);
                return Err(error);
            }
            observed => observed.ok(),
        };
        native.adopt_agent_observation(
            &instance,
            crate::session::PaneObservation {
                state: crate::session::PanePresence::Alive,
                tmux_session: Some(name.clone()),
                legacy_tool: None,
            },
            input_pane.as_ref(),
        )?;
        if !waiting && !read_only && instance.sandbox_idle_required_generation.is_some() {
            let store: &dyn crate::session::SessionStore = &native;
            store.update(|rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == instance.id) {
                    if row.lifecycle_generation == generation {
                        row.sandbox_idle_required_generation = None;
                    }
                }
                Ok(())
            })?;
        }
        Ok((
            title,
            crate::daemon::TerminalTarget {
                tmux_session: name,
                status: if already_running {
                    crate::daemon::TerminalTargetStatus::Alive
                } else {
                    crate::daemon::TerminalTargetStatus::Restarted
                },
                lifecycle_generation: generation,
                profile: instance.source_profile,
                agent_process_confirmed,
                agent_pane_id,
                agent_pane_identity,
                input_pane,
            },
            ownership,
        ))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    let (title, target, ownership) = match result {
        Ok(target) => target,
        Err(error) => return agent_target_error(state, error),
    };
    let current = {
        let _publication = state.publication.read().await;
        state.instances.read().await.iter().any(|row| {
            row.id == id
                && row.lifecycle_generation == target.lifecycle_generation
                && row.source_profile == target.profile
                && row.title == title
        })
    };
    drop(ownership);
    drop(guard);
    drop(namespace);
    if !current {
        return agent_target_error(
            state,
            crate::session::LifecycleReservationError::Superseded.into(),
        );
    }
    let snapshot = match state.runtime.publish(state).await {
        Ok(snapshot) => snapshot,
        Err(error) => return agent_target_error(state, error),
    };
    if snapshot.value.contents.health != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !snapshot.value.contents.sessions.iter().any(|row| {
        row.id == id
            && row.lifecycle_generation == target.lifecycle_generation
            && row.profile == target.profile
            && row.title == title
    }) {
        return agent_target_error(
            state,
            crate::session::LifecycleReservationError::Superseded.into(),
        );
    }
    let mut body = serde_json::json!(target);
    if let Some(resume_outcome) = resume_outcome {
        body["resume_outcome"] = resume_outcome.into();
    }
    crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(body))
}

fn agent_target_error(state: &AppState, error: anyhow::Error) -> axum::response::Response {
    if let Some(cause) = error.downcast_ref::<crate::session::LaunchIndeterminateCause>() {
        return indeterminate_launch_response(*cause);
    }
    if let Some(response) = lifecycle_rejection(state, &error) {
        return response;
    }
    if error.is::<crate::session::NativeStoreUnavailable>()
        || error.is::<crate::session::LaunchFinalizationPending>()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if error.is::<AgentTargetUnavailable>() {
        return if state.read_only {
            crate::server::api::read_only_response()
        } else {
            crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::SessionNotRunning,
                "The agent is not running in its pane",
            )
        };
    }
    tracing::warn!(target: "http.api.sessions", %error, "agent preparation failed");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

pub async fn ensure_terminal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<crate::server::live_ws::TerminalIndexQuery>,
    body: Result<
        Option<Json<crate::daemon::StartSessionBody>>,
        axum::extract::rejection::JsonRejection,
    >,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let body = match body {
        Ok(body) => body.map(|Json(body)| body).unwrap_or_default(),
        Err(rejection) => return rejection.into_response(),
    };
    let index = query.index;
    if index > crate::server::pane::MAX_TERMINAL_INDEX {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "index_out_of_range"})),
        )
            .into_response();
    }
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    let Some(mut instance) = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
    else {
        return crate::server::api::session_not_found();
    };
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let native = crate::server::session_store::NativeSessionStore::open(
            worker_state,
            &instance.source_profile,
            None,
        )?;
        let (terminal, created) = instance.start_terminal_with_size_indexed_in(
            index,
            body.size.map(|size| (size.cols.get(), size.rows.get())),
            &native,
            None,
            body.only_if_running,
        )?;
        let receipt = crate::server::pane::auxiliary_receipt(
            &native,
            &mut instance,
            crate::session::AuxiliaryTarget::Host { index },
            terminal.name(),
            body.only_if_running,
        );
        Ok((terminal, created, instance, receipt))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    drop(guard);
    drop(namespace);
    let result = match result {
        Ok((terminal, created, instance, receipt)) => {
            let identity = (instance.lifecycle_generation, instance.source_profile);
            crate::server::pane::publish_receipt(&state, &id, receipt)
                .await
                .map(|(cursor, receipt)| (terminal, created, cursor, identity, receipt))
        }
        Err(error) => Err(error),
    };
    let (terminal, created, cursor, (lifecycle_generation, profile), receipt) = match result {
        Ok(result) => result,
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "terminal ensure failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    crate::server::runtime::mutation_response(
        &cursor,
        (
            if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(crate::daemon::TerminalTarget {
                tmux_session: terminal.name().to_owned(),
                status: if created {
                    crate::daemon::TerminalTargetStatus::Created
                } else {
                    crate::daemon::TerminalTargetStatus::Exists
                },
                lifecycle_generation,
                profile,
                agent_process_confirmed: false,
                agent_pane_id: None,
                agent_pane_identity: None,
                input_pane: Some(receipt),
            }),
        ),
    )
}

pub async fn ensure_container_terminal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<crate::server::live_ws::TerminalIndexQuery>,
    body: Result<
        Option<Json<crate::daemon::StartSessionBody>>,
        axum::extract::rejection::JsonRejection,
    >,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    if q.index > crate::server::pane::MAX_TERMINAL_INDEX {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "index_out_of_range"})),
        )
            .into_response();
    }
    let body = match body {
        Ok(body) => body.map(|Json(body)| body).unwrap_or_default(),
        Err(error) => return error.into_response(),
    };
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    if !state.instances.read().await.iter().any(|row| row.id == id) {
        return crate::server::api::session_not_found();
    }
    let size = body.size.map(|size| (size.cols.get(), size.rows.get()));
    drop(guard);
    drop(namespace);
    match crate::server::pane::ensure_native_container_terminal(
        &state,
        &id,
        q.index,
        size,
        body.only_if_running,
        None,
    )
    .await
    {
        Ok((target, cursor)) => {
            let status = if matches!(&target.status, crate::daemon::TerminalTargetStatus::Created) {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            crate::server::runtime::mutation_response(&cursor, (status, Json(target)))
        }
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if let Some(response) =
                super::lifecycle::sandbox_migration_response(&state, &id, &error).await
            {
                return response;
            }
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "container terminal ensure failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Kill an additional paired terminal (host + container) at `index`. Used when
/// the web dashboard closes an extra terminal tab so its tmux shell does not
/// leak for the session's lifetime. Index 0 is the primary terminal shared with
/// the native TUI; closing it in the web UI only hides the pane (the TUI keeps
/// its shell), so this endpoint rejects index 0. See #2437.
pub async fn kill_terminal(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<crate::server::live_ws::TerminalIndexQuery>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(resp) = crate::server::api::cityhall_block(&state) {
        return resp;
    }
    let index = q.index;
    if index == 0 || index > crate::server::pane::MAX_TERMINAL_INDEX {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "index_out_of_range"})),
        )
            .into_response();
    }
    let namespace = state.profile_namespace.read().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let lock = state.instance_lock(&id).await;
    let guard = lock.lock().await;
    if !state.instances.read().await.iter().any(|row| row.id == id) {
        return crate::server::api::session_not_found();
    }
    drop(guard);
    drop(namespace);
    match crate::server::pane::stop_native_auxiliary(
        &state,
        &id,
        crate::server::pane::AuxiliaryStopRequest::PairedTerminals { index },
    )
    .await
    {
        Ok(cursor) => {
            tracing::info!(target: "session.lifecycle", session = %id, index, "terminal killed");
            crate::server::runtime::mutation_response(
                &cursor,
                (
                    StatusCode::OK,
                    Json(serde_json::json!({"status": "killed"})),
                ),
            )
        }
        Err(error) => {
            if let Some(response) = lifecycle_rejection(&state, &error) {
                return response;
            }
            if error.is::<crate::session::NativeStoreUnavailable>() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            tracing::error!(target: "http.api.sessions", session = %id, %error, "Terminal kill failed");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": "kill_failed", "message": "Failed to kill terminal"}))).into_response()
        }
    }
}

#[cfg(test)]
mod indeterminate_tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn indeterminate_launch_never_returns_a_ready_target() {
        let _home = crate::session::test_support::isolate_app_dir();
        let row = Instance::new("uncertain", "/tmp");
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        for cause in [
            crate::session::LaunchIndeterminateCause::CommandTimedOut,
            crate::session::LaunchIndeterminateCause::ObservationFailed,
            crate::session::LaunchIndeterminateCause::StabilizationExpired,
            crate::session::LaunchIndeterminateCause::OwnershipUnproven,
        ] {
            let response = agent_target_response(
                &state,
                &row.id,
                Some(crate::session::StartOutcome::Indeterminate { cause }),
                None,
                false,
                false,
            )
            .await;
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert_eq!(
                response.headers()[crate::daemon::ERROR_CODE_HEADER],
                "launch_indeterminate"
            );
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["cause"], cause.as_str());
            assert!(body.get("tmux_session").is_none());
            assert!(body.get("resume_outcome").is_none());
            let rows = state.instances.read().await;
            assert_eq!(rows[0].lifecycle_generation, row.lifecycle_generation);
            assert_eq!(rows[0].conversation_state(), row.conversation_state());
            assert_eq!(rows[0].resume_probe_failed_sid, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux::test_helpers::{
        only_pane_id, wait_for_pane_command, wait_for_pane_shell, TmuxTestSession,
    };

    #[tokio::test]
    #[serial_test::serial(hook_base)]
    async fn terminal_attach_distinguishes_contention_before_and_after_selection() {
        use crate::daemon::{
            ApiErrorCode, TerminalAttachQuery, ERROR_CODE_HEADER, RUNTIME_EPOCH_HEADER,
        };
        let _home = crate::session::test_support::isolate_app_dir();
        let mut row = Instance::new("Attach while publishing", "/tmp");
        row.source_profile = "test".into();
        let identifier = row.id.clone();
        let query = || TerminalAttachQuery {
            identifier: identifier.clone(),
            profile: "test".into(),
        };
        let state = crate::server::test_support::build_test_app_state(vec![row]);
        let _storage = crate::session::Storage::new("test", state.file_watch.clone()).unwrap();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(RUNTIME_EPOCH_HEADER, state.runtime.epoch().parse().unwrap());
        let admit = async |expected: ApiErrorCode| {
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                terminal_attach_target(
                    State(state.clone()),
                    Some(axum::Extension(
                        crate::server::principal::Principal::LocalPeer { uid: 1000 },
                    )),
                    headers.clone(),
                    axum::extract::Query(query()),
                ),
            )
            .await
            .expect("admission must not wait long for an exclusion");
            assert_eq!(response.headers()[ERROR_CODE_HEADER], expected.as_str());
            assert!(state.profile_namespace.try_write().is_ok());
        };

        let publication = state.publication.write().await;
        admit(ApiErrorCode::AttachSelectionBusy).await;
        drop(publication);

        let instance = state.instance_lock(&identifier).await.lock_owned().await;
        admit(ApiErrorCode::LifecycleLocked).await;

        // Released after the first try; the row was never stored, so the next one gets that far.
        tokio::join!(admit(ApiErrorCode::SessionNotFound), async {
            drop(instance)
        });
    }

    #[tokio::test]
    #[serial_test::serial(hook_base)]
    async fn terminal_attach_distinguishes_ambiguity_from_a_malformed_query() {
        use crate::daemon::{ApiErrorCode, RUNTIME_EPOCH_HEADER};
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt as _;

        let _home = crate::session::test_support::isolate_app_dir();
        let rows = ["/one", "/two"].map(|path| {
            let mut row = Instance::new("same", path);
            row.source_profile = "test".into();
            row
        });
        let state = crate::server::test_support::build_test_app_state(Vec::from(rows));
        let _storage = crate::session::Storage::new("test", state.file_watch.clone()).unwrap();
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let epoch = state.runtime.epoch().to_owned();
        let app = Router::new()
            .route("/attach", get(terminal_attach_target))
            .layer(Extension(crate::server::principal::Principal::LocalPeer {
                uid: 1000,
            }))
            .with_state(state);
        for (uri, code) in [
            (
                "/attach?identifier=same&profile=test",
                Some(ApiErrorCode::AmbiguousSession),
            ),
            ("/attach?identifier=same", None),
        ] {
            let request = Request::builder()
                .uri(uri)
                .header(RUNTIME_EPOCH_HEADER, &epoch)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                ApiErrorCode::from_headers(response.status(), response.headers(), false),
                code
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial(hook_base)]
    async fn writable_ensure_requires_idle_evidence_but_manual_attach_does_not_clear_the_hold() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance = Instance::new("held-ensure", "/tmp/held-ensure");
        instance.source_profile = "default".into();
        instance.tool = "claude".into();
        instance.command = "claude".into();
        instance.status = Status::Running;
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "alpine".into(),
            container_name: "held-ensure".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        instance.sandbox_idle_required_generation = Some(instance.lifecycle_generation);
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let pane = TmuxTestSession::from_name(name.clone());
        let mut args: Vec<String> = vec![
            "new-session".into(),
            "-d".into(),
            "-s".into(),
            name.clone(),
            "sh".into(),
            "-c".into(),
            "printf 'Claude Code starting...\\n'; exec cat".into(),
        ];
        crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
        crate::tmux::test_helpers::settle_server();
        assert!(crate::tmux::tmux_command()
            .args(&args)
            .status()
            .unwrap()
            .success());
        let pane_id = only_pane_id(&name);
        wait_for_pane_command(&pane_id, "cat");
        crate::tmux::refresh_session_cache();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

        let response = ensure_session(
            State(state.clone()),
            Path(instance.id.clone()),
            Ok(Some(Json(crate::daemon::StartSessionBody {
                only_if_running: false,
                require_idle_evidence: true,
                ..Default::default()
            }))),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "launch_indeterminate"
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "launch_indeterminate");
        assert!(body.get("tmux_session").is_none());
        assert_eq!(
            state.instances.read().await[0].sandbox_idle_required_generation,
            Some(instance.lifecycle_generation)
        );

        let response = ensure_session(
            State(state.clone()),
            Path(instance.id.clone()),
            Ok(Some(Json(crate::daemon::StartSessionBody {
                only_if_running: false,
                require_idle_evidence: false,
                ..Default::default()
            }))),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(body.get("tmux_session").is_some());
        assert_eq!(
            state.instances.read().await[0].sandbox_idle_required_generation,
            Some(instance.lifecycle_generation),
            "manual attachment must not clear the hold"
        );
        drop(pane);
    }

    #[test]
    #[serial_test::serial(hook_base)]
    fn ensure_agent_confirms_the_foreground_process_not_the_hook() -> anyhow::Result<()> {
        if !crate::tmux::test_helpers::tmux_available() {
            return Ok(());
        }
        let _home = crate::session::test_support::isolate_app_dir();
        let mut instance = Instance::new("foreground-proof", "/tmp");
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let pane = TmuxTestSession::from_name(name);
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
        crate::tmux::test_helpers::settle_server();
        assert!(crate::tmux::tmux_command().args(args).status()?.success());
        let pane_id = only_pane_id(pane.name());
        wait_for_pane_shell(&pane_id);

        assert!(ready_agent_session(&mut instance)?.is_none());
        assert!(ready_agent_pane_for_automatic_input(&instance)?.is_none());

        assert!(crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane_id, "cat"])
            .status()?
            .success());
        wait_for_pane_command(&pane_id, "cat");
        let ((ready_id, confirmed), _) =
            agent_pane_in(&instance, None, true, true, |_, pane, confirmed| {
                (pane.pane_id.clone(), confirmed)
            })?
            .expect("foreground process readiness");
        assert_eq!(ready_id, pane_id);
        assert!(confirmed);
        let target = instance.capture_revival_target()?.expect("live agent pane");
        assert!(captured_agent_ready(
            &mut instance,
            target.observation(),
            false,
            true,
        )?);
        let mut stale = target.observation().clone();
        stale.identity.pane_id.push('0');
        assert!(!captured_agent_ready(&mut instance, &stale, false, true)?);

        instance.command = "sh".into();
        assert_eq!(
            agent_pane_in(&instance, None, true, true, |_, _, confirmed| confirmed)?
                .map(|(confirmed, _)| confirmed),
            Some(false)
        );
        Ok(())
    }
}
