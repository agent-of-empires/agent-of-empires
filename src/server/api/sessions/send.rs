//! Send-message, paste-image, and read-output endpoints.

use super::*;

use crate::daemon::NativePreparationIdentityExt as _;
use crate::server::session_service::SessionService;
use crate::session::SessionStore;

#[derive(Deserialize)]
pub struct SendMessageRequest {
    pub message: String,
    /// Whether to auto-revive a dead/stopped session before sending. Defaults
    /// to `true`; set to `false` for fail-loud behavior (parity with the
    /// `--no-revive` CLI flag).
    #[serde(default = "default_revive")]
    pub revive: bool,
}

fn default_revive() -> bool {
    true
}

/// Terminal delivery failures shared by HTTP and plugin callers.
pub(crate) enum SendKeysError {
    NotFound,
    NotRunning,
    Transient(Status),
    StructuredView,
    Ignored,
    Blocked(crate::session::StartBlocked),
    /// The agent's input box held a person's unsent text for the whole wait.
    InputLineBusy,
    Gone,
    Tmux(anyhow::Error),
    Preparation {
        response: Box<axum::response::Response>,
        detail: serde_json::Value,
    },
    Internal,
}

pub(crate) struct TerminalSendError {
    pub error: SendKeysError,
    committed_cursor: Option<Box<(axum::http::HeaderValue, axum::http::HeaderValue)>>,
}

/// Native row and physical pane captured before MCP inspects the prompt.
pub(crate) struct CheckedSendPane {
    id: String,
    identity: crate::daemon::NativePreparationIdentity,
    name: String,
    physical: Arc<crate::session::LegacyToolObservation>,
}

impl CheckedSendPane {
    pub(crate) fn capture(
        instance: &Instance,
        name: &str,
        pane: &str,
        deadline: &crate::tmux::TmuxCommandDeadline,
    ) -> anyhow::Result<Option<Self>> {
        let storage = crate::session::Storage::open_reference(&instance.source_profile)?;
        let identity = crate::daemon::NativePreparationIdentity::from_instance(
            instance,
            storage.bound_profile_identity()?,
        );
        let Some((first, _, _)) = crate::tmux::utils::observe_pane(name, deadline)? else {
            return Ok(None);
        };
        let Some(physical) =
            crate::tmux::utils::observe_selected_pane(name, &first, pane, deadline)?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            id: instance.id.clone(),
            identity,
            name: name.to_owned(),
            physical: Arc::new(physical),
        }))
    }

    pub(crate) fn pane_id(&self) -> &str {
        &self.physical.identity.pane_id
    }

    pub(crate) fn session(&self) -> crate::tmux::Session {
        crate::tmux::Session::from_observation(&self.name, Arc::clone(&self.physical))
    }
}

/// Which pane a terminal send types into, and how long it waits there for a draft to clear.
pub(crate) struct SendPane {
    /// A pane the caller already checked (MCP's dialog check), addressed instead of the live one.
    pub checked: Option<CheckedSendPane>,
    pub draft_wait: std::time::Duration,
}

impl SendPane {
    /// The session's live pane, with [`INPUT_LINE_WAIT`] for a draft.
    pub(crate) const LIVE: SendPane = SendPane {
        checked: None,
        draft_wait: INPUT_LINE_WAIT,
    };
}

/// Revive through the native lifecycle command, then send under immutable pane ownership.
pub(crate) async fn send_terminal_message(
    service: &SessionService,
    id: &str,
    message: String,
    revive: bool,
    refuse_if_ignored: bool,
    target: SendPane,
) -> Result<bool, TerminalSendError> {
    let mut committed_cursor = None;
    send_terminal_message_inner(
        service,
        id,
        message,
        revive,
        refuse_if_ignored,
        target,
        &mut committed_cursor,
    )
    .await
    .map_err(|error| TerminalSendError {
        error,
        committed_cursor: committed_cursor.map(Box::new),
    })
}

async fn send_terminal_message_inner(
    service: &SessionService,
    id: &str,
    message: String,
    revive: bool,
    refuse_if_ignored: bool,
    send_pane: SendPane,
    committed_cursor: &mut Option<(axum::http::HeaderValue, axum::http::HeaderValue)>,
) -> Result<bool, SendKeysError> {
    let state = service.native_state().map_err(SendKeysError::Tmux)?;
    if state.read_only {
        return Err(SendKeysError::Preparation {
            response: Box::new(crate::server::api::read_only_response()),
            detail: serde_json::json!({"error": "read_only"}),
        });
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return Err(SendKeysError::Preparation {
            response: Box::new(response),
            detail: serde_json::json!({"error": "cityhall_mode"}),
        });
    }
    let initial_namespace = state.profile_namespace.read().await;
    let profile = service
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .map(|row| row.source_profile.clone())
        .ok_or(SendKeysError::NotFound)?;
    let worker_state = state.clone();
    let initial_id = id.to_owned();
    let SendPane {
        checked,
        draft_wait,
    } = send_pane;
    let (native, before, initial_identity, mut existing_target, initial_ready, selected) =
        tokio::task::spawn_blocking(move || -> Result<_, SendKeysError> {
            let error_state = worker_state.clone();
            let native = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                &profile,
                None,
            )
            .map_err(|error| terminal_send_failure(&error_state, error))?;
            let before = native
                .load()
                .map_err(|error| terminal_send_failure(&error_state, error))?
                .into_iter()
                .find(|row| row.id == initial_id)
                .ok_or(SendKeysError::NotFound)?;
            before.ensure_startable().map_err(SendKeysError::Blocked)?;
            if refuse_if_ignored && before.is_ignored() {
                return Err(SendKeysError::Ignored);
            }
            if before.is_structured() {
                return Err(SendKeysError::StructuredView);
            }
            if matches!(before.status, Status::Creating | Status::Deleting) {
                return Err(SendKeysError::Transient(before.status));
            }
            let captured = (|| -> anyhow::Result<_> {
                let identity = crate::daemon::NativePreparationIdentity::from_instance(
                    &before,
                    native.storage().bound_profile_identity()?,
                );
                let physical = super::ensure::physical_agent_target(&before)?;
                let ready = physical.as_ref().is_some_and(|(_, _, ready)| *ready);
                // Preparation owns the first pane; delivery can own an attested live pin.
                let selected = match (checked, &physical) {
                    (Some(checked), physical) => {
                        anyhow::ensure!(
                            !revive
                                && checked.id == before.id
                                && checked.identity.matches(&before)
                                && checked.identity.matches_source(native.storage()),
                            crate::session::LifecycleReservationError::Superseded
                        );
                        let (name, first, _) = physical.as_ref().ok_or(TerminalNotRunning)?;
                        anyhow::ensure!(
                            checked.name == name.as_str()
                                && checked.physical.server == first.server
                                && checked.physical.identity.session_id
                                    == first.identity.session_id,
                            crate::session::NativeInputError::Ownership
                        );
                        Some(checked.physical)
                    }
                    (None, Some((name, first, _))) => {
                        let deadline = crate::tmux::TmuxCommandDeadline::new();
                        crate::tmux::Session::from_name(name)
                            .live_channel_pane(&deadline)
                            .filter(|pane| pane != &first.identity.pane_id)
                            .map(|pane| {
                                crate::tmux::utils::observe_selected_pane(
                                    name, first, &pane, &deadline,
                                )
                                .map_err(|error| {
                                    error.context(crate::session::NativeInputError::Ownership)
                                })?
                                .map(Arc::new)
                                .ok_or_else(|| {
                                    anyhow::Error::new(crate::session::NativeInputError::Ownership)
                                })
                            })
                            .transpose()?
                    }
                    (None, None) => None,
                };
                let target =
                    physical.map(
                        |(tmux_session, physical, _)| crate::daemon::TerminalTarget {
                            tmux_session,
                            physical: Some(physical),
                            lifecycle_generation: before.lifecycle_generation,
                            profile: before.source_profile.clone(),
                            status: crate::daemon::TerminalTargetStatus::Alive,
                        },
                    );
                Ok((identity, target, ready, selected))
            })()
            .map_err(|error| terminal_send_failure(&error_state, error))?;
            Ok((
                native, before, captured.0, captured.1, captured.2, captured.3,
            ))
        })
        .await
        .map_err(|error| terminal_send_failure(&state, error.into()))??;
    #[cfg(test)]
    super::tests::terminal_custody::pause(
        id,
        super::tests::terminal_custody::Boundary::SendInitialSnapshot,
    )
    .await;
    let initial_lock = state.instance_lock(id).await;
    let initial_guard = initial_lock.lock().await;
    let (native, before, initial_identity) =
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut before = before;
            anyhow::ensure!(
                initial_identity.matches_source(native.storage()),
                crate::session::LifecycleReservationError::Superseded
            );
            let _ownership = before.acquire_auxiliary_locks_in(&native)?;
            anyhow::ensure!(!refuse_if_ignored || !before.is_ignored(), IgnoredSession);
            anyhow::ensure!(
                !before.is_structured(),
                crate::session::NativeInputError::Ownership
            );
            anyhow::ensure!(
                initial_identity.matches(&before),
                crate::session::LifecycleReservationError::Superseded
            );
            Ok((native, before, initial_identity))
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(|error| terminal_send_failure(&state, error))?;
    drop(initial_guard);
    drop(initial_namespace);
    let mut target = if revive {
        let response = super::lifecycle::prepare_captured_terminal_session(
            state.clone(),
            id.to_owned(),
            before,
            initial_identity.clone(),
            existing_target
                .as_ref()
                .and_then(|target| target.physical.clone()),
            refuse_if_ignored,
        )
        .await;
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, 64 * 1024)
            .await
            .map_err(|_| SendKeysError::Internal)?;
        if !parts.status.is_success() {
            let detail = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            if detail["error"] == "ignored" {
                return Err(SendKeysError::Ignored);
            }
            return Err(SendKeysError::Preparation {
                response: Box::new(axum::response::Response::from_parts(
                    parts,
                    axum::body::Body::from(bytes),
                )),
                detail,
            });
        }
        let target: crate::daemon::TerminalTarget =
            serde_json::from_slice(&bytes).map_err(|_| SendKeysError::Internal)?;
        if target.lifecycle_generation != initial_identity.lifecycle_generation {
            *committed_cursor = parts
                .headers
                .get(crate::daemon::RUNTIME_EPOCH_HEADER)
                .cloned()
                .zip(
                    parts
                        .headers
                        .get(crate::daemon::RUNTIME_REVISION_HEADER)
                        .cloned(),
                );
        }
        target
    } else {
        if !initial_ready && selected.is_none() {
            return Err(SendKeysError::NotRunning);
        }
        existing_target.take().ok_or(SendKeysError::NotRunning)?
    };
    if let Some(original) = existing_target {
        if target.lifecycle_generation != original.lifecycle_generation
            || target.profile != original.profile
            || target.tmux_session != original.tmux_session
            || target.physical != original.physical
        {
            return Err(terminal_send_failure(
                &state,
                crate::session::LifecycleReservationError::Superseded.into(),
            ));
        }
        // Keep the pre-queue observation's custody, not a deserialized replacement Arc.
        target.physical = original.physical;
    }
    let revived = target.lifecycle_generation != initial_identity.lifecycle_generation;
    #[cfg(test)]
    super::tests::terminal_custody::pause(
        id,
        super::tests::terminal_custody::Boundary::SendAdmitted,
    )
    .await;
    let namespace = state.profile_namespace.clone().read_owned().await;
    if *state.canonical_health.read().await != crate::daemon::RuntimeHealth::Healthy {
        return Err(SendKeysError::Tmux(
            crate::session::NativeStoreUnavailable.into(),
        ));
    }
    let submission = service
        .prompt_submission_for_session(id)
        .await
        .ok_or(SendKeysError::NotFound)?;
    let guard = service.instance_lock(id).await.lock_owned().await;
    let expected = crate::daemon::NativePreparationIdentity {
        created_at: initial_identity.created_at,
        lifecycle_generation: target.lifecycle_generation,
        profile: initial_identity.profile,
        profile_identity: initial_identity.profile_identity,
        selection: initial_identity.selection,
    };
    let input_id = id.to_owned();
    // The worker owns custody even if the caller drops the send after dispatch.
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
        let mut instance = native
            .load()?
            .into_iter()
            .find(|row| row.id == input_id)
            .ok_or(crate::session::SessionGone)?;
        anyhow::ensure!(
            target.profile == expected.profile
                && expected.matches(&instance)
                && expected.matches_source(native.storage()),
            crate::session::LifecycleReservationError::Superseded
        );
        let ownership = instance.acquire_auxiliary_locks_in(&native)?;
        anyhow::ensure!(
            expected.matches(&instance),
            crate::session::LifecycleReservationError::Superseded
        );
        anyhow::ensure!(!refuse_if_ignored || !instance.is_ignored(), IgnoredSession);
        instance.ensure_startable()?;
        anyhow::ensure!(
            !instance.is_structured(),
            "Session no longer has a terminal agent"
        );
        let require_first = selected.is_none();
        let physical = selected
            .or(target.physical)
            .ok_or(crate::session::NativeInputError::Ownership)?;
        drop(ownership);
        let fence = crate::session::NativeInputFence::capture(
            &expected.profile,
            &instance.id,
            instance.created_at,
            instance.lifecycle_generation,
            true,
            expected.profile_identity,
        )?;
        let pane = physical.identity.pane_id.as_str();
        let mut session =
            crate::tmux::Session::from_observation(&target.tmux_session, Arc::clone(&physical))
                .with_native_input_fence(fence);
        session
            .wait_until_ready_in(
                pane,
                std::time::Duration::from_secs(5),
                crate::agents::ready_markers(&instance.tool),
            )
            .map_err(|error| {
                if error.is::<crate::session::NativeInputError>() {
                    error
                } else {
                    TerminalNotRunning.into()
                }
            })?;
        session.admit_agent_input(instance.expects_shell(), require_first)?;
        // Readiness, draft detection, text and Enter all address the captured pane.
        anyhow::ensure!(
            instance.wait_for_input_line(&session, pane, draft_wait),
            InputLineBusy
        );
        session.send_keys_with_ack(
            pane,
            &message,
            instance.send_keys_enter_delay(),
            move |sent| {
                let _custody = (namespace, submission, guard);
                sent?;
                #[cfg(test)]
                tokio::runtime::Handle::current().block_on(super::tests::terminal_custody::pause(
                    &instance.id,
                    super::tests::terminal_custody::Boundary::SendAcknowledged,
                ));
                let _lifecycle = native
                    .storage()
                    .acquire_instance_lifecycle_lock(&instance.id)?;
                let store: &dyn SessionStore = &native;
                if let Some(pending) = &instance.pending_initial_turn {
                    let key = pending.key();
                    store.update(|rows, _| {
                        if let Some(row) = rows.iter_mut().find(|row| {
                            row.id == instance.id
                                && row.created_at == instance.created_at
                                && row.lifecycle_generation == instance.lifecycle_generation
                                && row
                                    .pending_initial_turn
                                    .as_ref()
                                    .is_some_and(|turn| turn.key() == key)
                        }) {
                            row.pending_initial_turn = None;
                        }
                        Ok(())
                    })?;
                }
                let recency = store.update(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == instance.id)
                        .ok_or(crate::session::SessionGone)?;
                    anyhow::ensure!(
                        row.created_at == instance.created_at
                            && row.lifecycle_generation == instance.lifecycle_generation,
                        crate::session::LifecycleReservationError::Superseded
                    );
                    row.last_accessed_at = Some(crate::time::Timestamp::now());
                    if !refuse_if_ignored
                        && row.ignored_at == instance.ignored_at
                        && row.ensure_startable().is_ok()
                    {
                        row.unignore();
                    }
                    Ok(())
                });
                if let Err(error) = recency {
                    if error.is::<crate::session::SessionCommitApplied>()
                        || !(error.is::<crate::session::SessionGone>()
                            || error.downcast_ref::<crate::session::LifecycleReservationError>()
                                == Some(&crate::session::LifecycleReservationError::Superseded))
                    {
                        return Err(error);
                    }
                }
                Ok(revived)
            },
        )
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    result.map_err(|error| terminal_send_failure(&state, error))
}

fn terminal_send_failure(state: &crate::server::AppState, error: anyhow::Error) -> SendKeysError {
    if let Some(blocked) = error.downcast_ref::<crate::session::StartBlocked>() {
        SendKeysError::Blocked(*blocked)
    } else if error.is::<IgnoredSession>() {
        SendKeysError::Ignored
    } else if error.is::<crate::session::SessionGone>() {
        SendKeysError::Gone
    } else if error.is::<TerminalNotRunning>() {
        SendKeysError::NotRunning
    } else if error.is::<InputLineBusy>() {
        SendKeysError::InputLineBusy
    } else if error.is::<crate::session::NativeInputError>() {
        let detail = serde_json::json!({
            "error": "terminal_input_unavailable", "message": error.to_string(),
        });
        SendKeysError::Preparation {
            response: Box::new((StatusCode::CONFLICT, Json(&detail)).into_response()),
            detail,
        }
    } else if let Some(response) = super::lifecycle::lifecycle_rejection(state, &error) {
        SendKeysError::Preparation {
            response: Box::new(response),
            detail: serde_json::json!({"error": "lifecycle_busy"}),
        }
    } else {
        SendKeysError::Tmux(error)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Terminal session is not running")]
struct TerminalNotRunning;

#[derive(Debug, thiserror::Error)]
#[error("Session is ignored")]
pub(super) struct IgnoredSession;

pub(super) fn ignored_response() -> axum::response::Response {
    crate::server::api::api_error(
        StatusCode::CONFLICT,
        "ignored",
        "The session is ignored because another session manages it",
    )
}

#[derive(Debug, thiserror::Error)]
#[error("The agent's input box holds unsent text")]
struct InputLineBusy;

/// How long a send waits for a person's draft to clear before refusing.
const INPUT_LINE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

impl IntoResponse for TerminalSendError {
    fn into_response(self) -> axum::response::Response {
        let mut response = match self.error {
            SendKeysError::NotFound | SendKeysError::Gone => bare_not_found(),
            SendKeysError::NotRunning => crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::SessionNotRunning,
                "Terminal session is not running",
            ),
            SendKeysError::InputLineBusy => crate::server::api::api_error_with_code_header(
                crate::daemon::ApiErrorCode::InputLineBusy,
                crate::tmux::InputLine::BUSY_MESSAGE,
            ),
            SendKeysError::Preparation { response, .. } => *response,
            SendKeysError::Transient(status) => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": "session_transient", "status": format!("{status:?}"),
                })),
            )
                .into_response(),
            SendKeysError::StructuredView => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "acp_mode_unsupported"})),
            )
                .into_response(),
            SendKeysError::Ignored => ignored_response(),
            SendKeysError::Blocked(blocked) => crate::server::api::start_blocked_response(blocked),
            SendKeysError::Tmux(error) => {
                tracing::warn!(target: "http.api.sessions", %error, "terminal send failed");
                if error.is::<crate::session::NativeStoreUnavailable>() {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                } else {
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tmux_error",
                        "Terminal send failed",
                    )
                }
            }
            SendKeysError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal"})),
            )
                .into_response(),
        };
        if let Some(cursor) = self.committed_cursor {
            let (epoch, revision) = *cursor;
            response
                .headers_mut()
                .insert(crate::daemon::RUNTIME_EPOCH_HEADER, epoch);
            response
                .headers_mut()
                .insert(crate::daemon::RUNTIME_REVISION_HEADER, revision);
        }
        response
    }
}

pub async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SendMessageRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    // Terminal keystroke injection: CityHall sessions are structured-view only,
    // so close this explicitly rather than leaning on the downstream error.
    if let Some(resp) = crate::server::api::cityhall_block(&state) {
        return resp;
    }
    let Json(mut req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };

    crate::server::live_ws::strip_paste_escapes(&mut req.message);
    let len = req.message.trim_end_matches(['\r', '\n']).len();
    req.message.truncate(len);
    if req.message.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "message_empty"})),
        )
            .into_response();
    }

    let revive = req.revive;
    match send_terminal_message(
        &state.session_service,
        &id,
        req.message,
        revive,
        false,
        SendPane::LIVE,
    )
    .await
    {
        Ok(_) => {
            tracing::info!(target: "session.lifecycle", session = %id, len, revive, "terminal message sent");
            match state.runtime.publish(&state).await {
                Ok(snapshot) => crate::server::runtime::mutation_response(
                    &snapshot.value.cursor,
                    (StatusCode::OK, Json(serde_json::json!({"sent": true}))),
                ),
                Err(error) => {
                    tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
            }
        }
        Err(error) => error.into_response(),
    }
}

/// Max decoded size of a pasted image (5 MiB). Claude Code caps image
/// attachments around this size; the route body limit in `build_router`
/// leaves headroom for base64's ~33% overhead plus JSON framing.
const MAX_PASTE_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Directory, relative to the session worktree, holding images pasted into
/// the live terminal. It lives inside the worktree so a Docker-sandboxed
/// pane, which mounts the worktree but cannot see the host temp dir, can
/// still read the file. A self-ignoring `.gitignore` keeps the blobs out of
/// git. See #2678.
const PASTE_IMAGE_DIR: &str = ".aoe-pasted-images";

#[derive(Deserialize)]
pub struct PasteImageRequest {
    /// Client-declared MIME. Advisory only: the extension and the
    /// accept/reject decision come from magic-byte sniffing, never this field.
    #[serde(default)]
    pub mime_type: String,
    /// Standard-base64 image bytes.
    pub data: String,
}

fn paste_image_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

/// Write the decoded blob into the worktree's paste-image dir and return the
/// host path plus the generated file name. Sync (filesystem I/O); call from a
/// blocking pool.
fn write_paste_image(
    project_path: &str,
    bytes: &[u8],
    ext: &str,
) -> std::io::Result<(std::path::PathBuf, String)> {
    let dir = std::path::Path::new(project_path).join(PASTE_IMAGE_DIR);
    std::fs::create_dir_all(&dir)?;
    // A `.gitignore` of `*` also ignores itself, so the directory stays
    // invisible to `git add` with no git subprocess.
    let gitignore = dir.join(".gitignore");
    if !gitignore.exists() {
        std::fs::write(&gitignore, "*\n")?;
    }
    let file_name = format!("aoe-paste-{}.{}", uuid::Uuid::new_v4(), ext);
    let path = dir.join(&file_name);
    // create_new: uuid names never collide; fail loud if the impossible happens.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::io::Write::write_all(&mut f, bytes)?;
    Ok((path, file_name))
}

/// Map the host paste-image file to the path the tmux pane reads. Non-sandboxed
/// panes share the host filesystem, so the absolute host path is correct. A
/// sandboxed pane mounts the worktree under a container path (`/workspace/...`);
/// reuse `compute_volume_paths` so the pasted path matches that mount.
fn pane_visible_paste_path(project_path: &str, is_sandboxed: bool, file_name: &str) -> String {
    if is_sandboxed {
        if let Ok((_, working_dir)) = crate::session::config::container_config::compute_volume_paths(
            std::path::Path::new(project_path),
            project_path,
        ) {
            return format!("{working_dir}/{PASTE_IMAGE_DIR}/{file_name}");
        }
    }
    std::path::Path::new(project_path)
        .join(PASTE_IMAGE_DIR)
        .join(file_name)
        .to_string_lossy()
        .to_string()
}

/// Save a clipboard image pasted into the live terminal and return the path
/// the tmux pane can read, so the CLI agent (e.g. Claude Code) attaches it.
/// See #2678.
pub async fn paste_image(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<PasteImageRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    use base64::Engine as _;

    if state.read_only {
        return crate::server::api::read_only_response();
    }
    // Allowed for the CityHall composer, but only against a structured session:
    // a terminal target would let a locked-down client write into another
    // session's worktree.
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };

    let Some(instance) = crate::server::api::find_instance(&state, &id).await else {
        return bare_not_found();
    };

    let bytes = match base64::engine::general_purpose::STANDARD.decode(req.data.as_bytes()) {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "invalid_base64"})),
            )
                .into_response();
        }
    };
    if bytes.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "empty"})),
        )
            .into_response();
    }
    if bytes.len() > MAX_PASTE_IMAGE_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "too_large"})),
        )
            .into_response();
    }
    let Some(mime) = crate::server::api::acp::sniff_image_mime(&bytes) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "not_an_image"})),
        )
            .into_response();
    };
    let ext = paste_image_extension(mime);

    let project_path = instance.project_path.clone();
    let is_sandboxed = instance.is_sandboxed();
    let write_project = project_path.clone();
    let (host_path, file_name) =
        match tokio::task::spawn_blocking(move || write_paste_image(&write_project, &bytes, ext))
            .await
        {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => {
                tracing::warn!(target: "http.api.sessions", "paste_image: write failed: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "write_failed"})),
                )
                    .into_response();
            }
            Err(e) => {
                tracing::warn!(target: "http.api.sessions", "paste_image: join failed: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": "write_failed"})),
                )
                    .into_response();
            }
        };

    // Cancel only the timer; an in-progress removal must finish.
    let shutdown = state.shutdown.clone();
    state
        .runtime
        .work
        .spawn("server.paste_image_cleanup", async move {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(std::time::Duration::from_secs(3600)) => {}
            }
            let _ = tokio::fs::remove_file(&host_path).await;
        });

    let pane_path = pane_visible_paste_path(&project_path, is_sandboxed, &file_name);
    (
        StatusCode::OK,
        Json(serde_json::json!({ "path": pane_path })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct OutputQuery {
    #[serde(default = "default_output_lines")]
    pub lines: u32,
    #[serde(default = "default_output_format")]
    pub format: String,
}

fn default_output_lines() -> u32 {
    200
}

fn default_output_format() -> String {
    "text".to_string()
}

pub(crate) enum CaptureError {
    NotRunning,
    Tmux(anyhow::Error),
    /// The blocking capture task panicked.
    Panicked(String),
}

/// The last `lines` lines of a terminal session's pane, with ANSI escapes stripped
/// unless `ansi`.
pub(crate) async fn capture_terminal_output(
    instance: crate::session::Instance,
    lines: usize,
    ansi: bool,
) -> Result<String, CaptureError> {
    tokio::task::spawn_blocking(move || -> Result<String, CaptureError> {
        let tmux_session = instance.tmux_session().map_err(CaptureError::Tmux)?;
        if !tmux_session.exists() {
            return Err(CaptureError::NotRunning);
        }
        let raw = tmux_session
            .capture_pane(lines)
            .map_err(CaptureError::Tmux)?;
        if ansi {
            Ok(raw)
        } else {
            Ok(crate::tmux::utils::strip_ansi(&raw))
        }
    })
    .await
    .unwrap_or_else(|e| Err(CaptureError::Panicked(e.to_string())))
}

pub async fn read_output(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<OutputQuery>,
) -> impl IntoResponse {
    // Raw terminal pane content: CityHall hides the terminal UI and WS relay,
    // so this read must be closed too.
    if let Some(resp) = crate::server::api::cityhall_block(&state) {
        return resp;
    }
    let lines = (q.lines as usize).clamp(1, 2000);
    let want_ansi = match q.format.as_str() {
        "ansi" => true,
        "text" => false,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": "format_invalid",
                    "allowed": ["text", "ansi"]
                })),
            )
                .into_response();
        }
    };

    let Some(instance) = crate::server::api::find_instance(&state, &id).await else {
        return bare_not_found();
    };

    match capture_terminal_output(instance, lines, want_ansi).await {
        Ok(content) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "id": id,
                "lines": lines,
                "format": q.format,
                "content": content,
            })),
        )
            .into_response(),
        Err(CaptureError::NotRunning) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "session_not_running"})),
        )
            .into_response(),
        Err(CaptureError::Tmux(e)) => {
            tracing::error!(target: "http.api.sessions", "read_output: tmux error for {id}: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "tmux_error"})),
            )
                .into_response()
        }
        Err(CaptureError::Panicked(e)) => {
            tracing::error!(target: "http.api.sessions", "read_output: blocking task panicked for {id}: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "internal"})),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod send_output_tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn send_success_invalidates_a_reload_snapshot_from_before_the_mutation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut live = Instance::new("send-race", "/tmp/send-race");
        live.source_profile = "send-race".into();
        crate::server::test_support::seed_instances_on_disk_for_test(
            "send-race",
            vec![live.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![live.clone()]);
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)
                .unwrap()
                .metadata;
        let read_epoch = state
            .mutation_epoch
            .load(std::sync::atomic::Ordering::SeqCst);
        let mut stale = live.clone();
        stale.title = "stale disk row".into();
        stale.last_accessed_at = None;

        let worker_state = state.clone();
        let id = live.id.clone();
        tokio::task::spawn_blocking(move || {
            use crate::session::SessionStore;
            let native = crate::server::session_store::NativeSessionStore::open(
                worker_state,
                "send-race",
                None,
            )
            .unwrap();
            let store: &dyn SessionStore = &native;
            store
                .update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .touch_after_input();
                    Ok(())
                })
                .unwrap();
        })
        .await
        .unwrap();
        assert_eq!(
            state
                .mutation_epoch
                .load(std::sync::atomic::Ordering::SeqCst),
            read_epoch + 1
        );

        let metadata = state.canonical_metadata.read().await.clone();
        crate::server::reload::reload_state_instances_from_disk(
            &state,
            (vec![stale]).into(),
            Vec::new(),
            crate::server::state::StatusSource::DiskOnly,
            read_epoch,
            Ok(metadata),
            Default::default(),
        )
        .await;

        let current = state.instances.read().await;
        assert_eq!(current[0].title, live.title);
        assert!(current[0].last_accessed_at.is_some());
    }

    #[tokio::test]
    async fn post_preparation_send_failure_preserves_receipt_and_http_error() {
        let response = TerminalSendError {
            error: SendKeysError::NotRunning,
            committed_cursor: Some(Box::new((
                "committed-epoch".parse().unwrap(),
                "19".parse().unwrap(),
            ))),
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "session_not_running"
        );
        assert_eq!(
            response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER],
            "committed-epoch"
        );
        assert_eq!(
            response.headers()[crate::daemon::RUNTIME_REVISION_HEADER],
            "19"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["error"],
            "session_not_running"
        );

        let response = TerminalSendError {
            error: SendKeysError::InputLineBusy,
            committed_cursor: None,
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "input_line_busy"
        );

        let response = TerminalSendError {
            error: SendKeysError::Preparation {
                response: Box::new((
                    StatusCode::CONFLICT,
                    crate::daemon::ApiErrorCode::ResumeFailed.header(),
                    Json(serde_json::json!({"error": "resume_failed", "resume_session_id": "sid"})),
                )
                    .into_response()),
                detail: serde_json::json!({"error": "resume_failed"}),
            },
            committed_cursor: None,
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "resume_failed"
        );
    }
}

#[cfg(test)]
mod paste_image_tests {
    use super::*;
    use tempfile::tempdir;

    const PNG_1PX: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89,
    ];

    #[test]
    fn write_paste_image_lands_in_worktree_and_ignores_itself() {
        let dir = tempdir().unwrap();
        let project = dir.path().to_string_lossy().to_string();

        let (path, name) = write_paste_image(&project, PNG_1PX, "png").unwrap();

        assert!(path.exists(), "image file must be written");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            PNG_1PX,
            "bytes must round-trip"
        );
        assert!(name.starts_with("aoe-paste-") && name.ends_with(".png"));
        let gitignore = dir.path().join(PASTE_IMAGE_DIR).join(".gitignore");
        assert_eq!(
            std::fs::read_to_string(gitignore).unwrap(),
            "*\n",
            "dir must self-ignore so pasted blobs never reach git"
        );
    }

    #[test]
    fn pane_path_is_host_path_or_container_mount() {
        let dir = tempdir().unwrap();
        let project = dir.path().to_string_lossy().to_string();
        let dir_name = dir.path().file_name().unwrap().to_string_lossy();

        assert_eq!(
            pane_visible_paste_path(&project, false, "aoe-paste-x.png"),
            dir.path()
                .join(PASTE_IMAGE_DIR)
                .join("aoe-paste-x.png")
                .to_string_lossy()
        );
        // A non-git worktree mounts under /workspace/<dir-name>; the pasted
        // path must be the container-visible path, not the host path.
        assert_eq!(
            pane_visible_paste_path(&project, true, "aoe-paste-x.png"),
            format!("/workspace/{dir_name}/{PASTE_IMAGE_DIR}/aoe-paste-x.png")
        );
    }
}
