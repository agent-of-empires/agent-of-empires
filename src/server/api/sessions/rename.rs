//! Rename, worktree-edit, and attach-project endpoints.

use super::*;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

use crate::daemon::{
    ApiErrorCode, AttachProjectBody, AttachProjectOutcome, AttachedProject, AttachedWorkerOutcome,
    CliRenameOutcome, RenameOutcome, RenameSessionBody, SetWorktreeNameBody, WorktreeEditOutcome,
    RUNTIME_EPOCH_HEADER,
};
use crate::server::api::api_error_with_code_header;
use crate::session::rename_transaction::{
    apply_worktree_edit, ensure_container_released, ensure_idle, ensure_unique, rekey_tmux,
    rekey_warning, RenameRefusal, WorktreeChange,
};
use crate::session::worktree_edit::{
    self, BranchRenameRefused, BranchRenameUnconfirmed, ExplicitBranchEdit, SandboxReleaseRemoval,
    WorktreeEditError,
};
use crate::session::worktree_reconcile::{inspect_worktree_path, WorktreePathResolution};
use crate::session::SessionStore;

pub async fn rename_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    body: Result<Json<RenameSessionBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let cli = body.cli.is_some();
    if cli && !headers.contains_key(RUNTIME_EPOCH_HEADER) {
        return api_error_with_code_header(
            ApiErrorCode::RuntimeEpochMismatch,
            "An epoch is required for CLI rename.",
        );
    }
    match edit_session(&state, &id, SessionEdit::Rename(body)).await {
        Ok(result) => {
            let response = crate::server::runtime::session_mutation_response(
                &state,
                &id,
                Some(RenameOutcome {
                    warnings: result.warnings,
                    cli: result.cli,
                }),
            )
            .await;
            if cli && !response.status().is_success() {
                api_error_with_code_header(
                    ApiErrorCode::OutcomeUnconfirmed,
                    "Rename committed, but its final state could not be published",
                )
            } else {
                response
            }
        }
        Err(response) => response,
    }
}

pub async fn set_worktree_name(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<SetWorktreeNameBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = cityhall_block_non_structured(&state, &id).await {
        return response;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    match edit_session(&state, &id, SessionEdit::Worktree(body)).await {
        Ok(result) => {
            let worktree = result
                .worktree
                .expect("standalone edit must apply a worktree change");
            crate::server::runtime::session_mutation_response(
                &state,
                &id,
                Some(WorktreeEditOutcome {
                    warnings: result.warnings,
                    new_path: Some(worktree.new_path.to_string_lossy().into_owned()),
                    new_branch: worktree.new_branch,
                }),
            )
            .await
        }
        Err(response) => response,
    }
}

enum SessionEdit {
    Rename(RenameSessionBody),
    Worktree(SetWorktreeNameBody),
}

struct EditOutcome {
    warnings: Vec<String>,
    worktree: Option<worktree_edit::WorktreeEditOutcome>,
    cli: Option<CliRenameOutcome>,
}

fn edit_identity_matches(row: &Instance, expected: &Instance) -> bool {
    row.id == expected.id
        && row.title == expected.title
        && row.project_path == expected.project_path
        && row.group_path == expected.group_path
        && row.lifecycle_generation == expected.lifecycle_generation
        && row.lifecycle_reservation.is_none()
        && row.worktree_info == expected.worktree_info
}

#[derive(Debug, thiserror::Error)]
#[error("The Daemon could not verify branch ownership")]
struct BranchOwnershipUnavailable;

fn rename_not_applied() -> axum::response::Response {
    api_error_with_code_header(
        ApiErrorCode::RenameNotApplied,
        "The Daemon could not verify the rename prerequisites. No rename was applied.",
    )
}

fn check_explicit_branch_claims(
    storage: &Storage,
    before: &Instance,
    current_path: &FsPath,
    edit: &ExplicitBranchEdit,
) -> anyhow::Result<()> {
    if !edit.changes_branch() {
        return Ok(());
    }
    let id = before.id.clone();
    let registry = storage.sessions_path().to_owned();
    let path = current_path.to_owned();
    let repo = edit.common_dir().to_owned();
    let branch = before
        .worktree_info
        .as_ref()
        .expect("explicit branch worktree")
        .branch
        .clone();
    let sample = crate::server::alias_io::sample(
        &before.source_profile,
        "rename-branch-claims",
        move || -> anyhow::Result<bool> {
            let path = path.canonicalize()?;
            let same_branch = |main_repo: &str, name: &str| {
                name == branch
                    && git2::Repository::open(main_repo)
                        .ok()
                        .and_then(|git| git.commondir().canonicalize().ok())
                        .as_ref()
                        == Some(&repo)
            };
            Storage::any_peer_claim(&registry, &id, |other| {
                Ok(!other.is_trashed()
                    && (FsPath::new(&other.project_path)
                        .canonicalize()
                        .ok()
                        .as_ref()
                        == Some(&path)
                        || other
                            .worktree_info
                            .as_ref()
                            .is_some_and(|wt| same_branch(&wt.main_repo_path, &wt.branch))
                        || other.workspace_info.as_ref().is_some_and(|workspace| {
                            workspace
                                .repos
                                .iter()
                                .any(|wt| same_branch(&wt.main_repo_path, &wt.branch))
                        })))
            })
        },
    );
    match (sample.fresh, sample.value.as_deref()) {
        (true, Some(Ok(false))) => Ok(()),
        (true, Some(Ok(true))) => Err(BranchRenameRefused::Shared.into()),
        (true, Some(Err(error))) => {
            tracing::warn!(target: "http.api.sessions", session = %before.id, %error, "could not verify branch ownership");
            Err(BranchOwnershipUnavailable.into())
        }
        _ => Err(BranchOwnershipUnavailable.into()),
    }
}

fn rollback_explicit_branch(
    storage: &Storage,
    before: &Instance,
    edit: &ExplicitBranchEdit,
    commit_error: &anyhow::Error,
) -> anyhow::Result<bool> {
    if commit_error.is::<crate::session::SessionCommitApplied>()
        || commit_error.is::<BranchRenameUnconfirmed>()
    {
        return Ok(false);
    }
    // A durability error can arrive after replacement. Undo Git only if
    // the still-bound registry proves the pre-edit row is still current.
    let rows = storage.load_instances_complete()?;
    storage.verify_bound_profile()?;
    if !rows.iter().any(|row| edit_identity_matches(row, before)) {
        return Ok(false);
    }
    edit.rollback()?;
    Ok(true)
}

struct RecoveredWorktree {
    recorded: Instance,
    profile: String,
    profile_identity: (u64, u64),
    path: PathBuf,
    reference: String,
    proof: crate::git::diff::CheckoutProof,
    git: crate::git::GitWorktree,
}

fn edit_checkout<'a>(before: &'a Instance, recovered: Option<&'a RecoveredWorktree>) -> &'a FsPath {
    recovered.map_or_else(|| FsPath::new(&before.project_path), |found| &found.path)
}

fn path_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn ensure_standalone_worktree_idle(before: &mut Instance, tied: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        before
            .worktree_info
            .as_ref()
            .is_some_and(|info| info.managed_by_aoe),
        WorktreeEditError::NotManaged
    );
    anyhow::ensure!(!tied, RenameRefusal::Tied);
    if !before.status.blocks_worktree_edit()
        && before.status != Status::Stopped
        && !before.is_structured()
    {
        refresh_terminal_rename_status(before);
    }
    anyhow::ensure!(
        !before.status.blocks_worktree_edit(),
        RenameRefusal::Running
    );
    Ok(())
}

fn refresh_terminal_rename_status(before: &mut Instance) {
    before.last_error_check = None;
    before.detection = Default::default();
    crate::tmux::refresh_session_cache();
    before.update_status_once(None, None);
}

impl RecoveredWorktree {
    fn ensure_authority(
        self: &Arc<Self>,
        storage: &Storage,
        moves_directory: bool,
    ) -> anyhow::Result<()> {
        use crate::session::NativeStoreUnavailable;

        let registry = storage.sessions_path().to_path_buf();
        let id = self.recorded.id.clone();
        let observed = self.clone();
        // Registries and checkout aliases may both live on stalled mounts.
        // Never use a cached ownership result or wait indefinitely under exclusion.
        let sample =
            crate::server::alias_io::sample(&self.profile, "set-worktree-name-claims", move || {
                if Storage::checkout_claimed_elsewhere(
                    &registry,
                    &id,
                    &observed.path,
                    moves_directory,
                )?
                .is_some()
                {
                    return Ok(true);
                }
                observed.recheck_checkout()?;
                Ok::<_, anyhow::Error>(false)
            });
        match (sample.fresh, sample.value.as_deref()) {
            (true, Some(Ok(false))) => Ok(()),
            (true, Some(Ok(true))) => Err(WorktreeEditError::SourceMissing(
                self.recorded.project_path.clone().into(),
            )
            .into()),
            (true, Some(Err(error))) if error.is::<crate::session::LifecycleReservationError>() => {
                Err(crate::session::LifecycleReservationError::Superseded.into())
            }
            (true, Some(Err(error))) => {
                tracing::warn!(target: "http.api.sessions", session = %self.recorded.id, %error, "could not verify checkout ownership");
                Err(NativeStoreUnavailable.into())
            }
            _ => Err(NativeStoreUnavailable.into()),
        }
    }

    fn recheck_checkout(&self) -> anyhow::Result<()> {
        let old_absent = match std::fs::metadata(&self.recorded.project_path) {
            Ok(_) => false,
            Err(error) if path_absent(&error) => true,
            Err(error) => return Err(error.into()),
        };
        let recorded_repo = self
            .recorded
            .worktree_info
            .as_ref()
            .expect("recovered managed checkout");
        let still_same_repo = git2::Repository::open(&recorded_repo.main_repo_path)
            .ok()
            .and_then(|repo| repo.commondir().canonicalize().ok())
            .is_some_and(|common| common == self.git.repo_path);
        anyhow::ensure!(
            old_absent
                && still_same_repo
                && self.proof.recheck_ref(&self.path, &self.reference) == Some(true),
            crate::session::LifecycleReservationError::Superseded
        );
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Cannot verify the original sandbox runtime. Start the session on its original runtime to refresh the binding, then stop it before renaming")]
struct RecoveredSandboxUnverified;

const SANDBOX_REMOVED_NOTICE: &str = "The session's sandbox container had already been removed, including files it wrote outside its mounted folders. The next start creates a new container";

fn release_recovered_sandbox(
    row: &Instance,
    release: bool,
    remove: bool,
    aside_removed: &mut bool,
) -> anyhow::Result<bool> {
    use crate::containers::{error::DockerError, DockerContainer};

    if !row.is_sandboxed() {
        return Ok(false);
    }
    let container = DockerContainer::from_session_id(&row.id);
    let recorded = row
        .sandbox_info
        .as_ref()
        .and_then(|info| info.container_id.as_deref());
    let ambient_present = if container.runtime().kind
        == crate::containers::RuntimeKind::AppleContainer
        && !container.exists().map_err(|_| RecoveredSandboxUnverified)?
    {
        false
    } else {
        match container.id() {
            Ok(id) if recorded == Some(id.as_str()) => true,
            Err(DockerError::ContainerNotFound(_)) => false,
            _ => return Err(RecoveredSandboxUnverified.into()),
        }
    };
    match (&row.sandbox_pin, recorded) {
        (Some(pin), Some(id)) if pin.container_id == id => {
            let (elsewhere, runtime) = pin.resolve();
            anyhow::ensure!(!(ambient_present && elsewhere), RecoveredSandboxUnverified);
            runtime
                .release_stopped_slot(&container.name, id, release, remove, aside_removed)
                .map_err(|error| {
                    tracing::warn!(target: "containers.runtime", session = %row.id, %error, "could not release recovered worktree sandbox");
                    match error.downcast::<DockerError>() {
                        Ok(DockerError::ContainerRemovalRequired(reason)) => {
                            RenameRefusal::ContainerRemovalRequired(reason).into()
                        }
                        Ok(DockerError::PinnedUnreachable(reason)) => {
                            RenameRefusal::ContainerLeaveRequired(reason).into()
                        }
                        Ok(DockerError::PinnedRefused(reason)) => {
                            RenameRefusal::SandboxUnreachable(reason).into()
                        }
                        _ => RenameRefusal::ContainerHoldsWorktree.into(),
                    }
                })
        }
        (None, None) => Ok(false),
        _ => Err(RecoveredSandboxUnverified.into()),
    }
}

/// Forgets the pin of a container deleted for an edit, also when the edit then fails.
struct ForgetRemovedPin<'a> {
    stores: [Option<&'a crate::server::session_store::NativeSessionStore>; 2],
    row: &'a Instance,
    removed: &'a std::sync::atomic::AtomicBool,
}

impl Drop for ForgetRemovedPin<'_> {
    fn drop(&mut self) {
        let Some(pin) = self.row.sandbox_pin.as_ref() else {
            return;
        };
        if self.removed.load(std::sync::atomic::Ordering::SeqCst) {
            for store in self.stores.into_iter().flatten() {
                worktree_edit::forget_deleted_pin(store, &self.row.id, &pin.container_id);
            }
        }
    }
}

fn observe_recovered_worktree(
    state: Arc<AppState>,
    live: &Instance,
    standalone: bool,
) -> anyhow::Result<Option<Arc<RecoveredWorktree>>> {
    use crate::session::LifecycleReservationError::Superseded;

    let profile = &live.source_profile;
    let id = &live.id;
    let native = crate::server::session_store::NativeSessionStore::open(state, profile, None)?;
    let storage = native.storage();
    let Some(mut recorded) = storage
        .load_instances_complete()?
        .into_iter()
        .find(|row| row.id == *id)
    else {
        return Ok(None);
    };
    if recorded.is_trashed() || FsPath::new(&recorded.project_path).exists() {
        return Ok(None);
    }
    if standalone {
        recorded.merge_runtime_from_reload(live);
        let tied = recorded.tie_workdir_applies(
            native
                .configuration(Some(profile))?
                .session
                .tie_workdir_to_name,
        );
        ensure_standalone_worktree_idle(&mut recorded, tied)?;
    }
    let path = match inspect_worktree_path(&recorded, &mut Default::default()) {
        Ok(WorktreePathResolution::Moved(path)) => path,
        Ok(_) => return Ok(None),
        Err(error) => {
            tracing::warn!(target: "http.api.sessions", session = %id, %error, "could not locate moved worktree");
            return Ok(None);
        }
    };
    let info = recorded
        .worktree_info
        .as_ref()
        .expect("recovered managed worktree");
    let reference = format!("refs/heads/{}", info.branch);
    let proof = crate::git::diff::validate_ref(
        &path,
        &reference,
        Some(FsPath::new(&info.main_repo_path)),
        true,
    )
    .map_err(|error| error.context(Superseded))?;
    anyhow::ensure!(
        crate::git::GitWorktree::get_current_branch(&path).is_ok_and(|name| name == info.branch),
        Superseded
    );
    // Both branch and directory commands must use the verified repository, not a mutable alias.
    let git = crate::git::GitWorktree::new(proof.common_dir().canonicalize()?)?;
    #[cfg(test)]
    notify_recovery_hook(&AFTER_WORKTREE_OBSERVATION, id);
    Ok(Some(Arc::new(RecoveredWorktree {
        recorded,
        profile: profile.to_owned(),
        profile_identity: storage.bound_profile_identity()?,
        path,
        reference,
        proof,
        git,
    })))
}

#[cfg(test)]
type WorktreeObservationHook = (String, Box<dyn FnOnce() + Send>);
#[cfg(test)]
pub(super) static AFTER_WORKTREE_OBSERVATION: std::sync::Mutex<Option<WorktreeObservationHook>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
pub(super) static BEFORE_RECOVERED_COMMIT: std::sync::Mutex<Option<WorktreeObservationHook>> =
    std::sync::Mutex::new(None);

#[cfg(test)]
fn notify_recovery_hook(hook: &std::sync::Mutex<Option<WorktreeObservationHook>>, id: &str) {
    let hook = {
        let mut slot = hook.lock().unwrap();
        if slot.as_ref().is_some_and(|(target, _)| target == id) {
            slot.take()
        } else {
            None
        }
    };
    if let Some((_, hook)) = hook {
        hook();
    }
}

/// Committed rows before and after an edit; caller holds the session lock.
fn log_committed_edit(id: &str, before: &Instance, after: &Instance) {
    if before.title != after.title {
        tracing::info!(target: "session.rename", session = %id, from = %before.title, to = %after.title, "session renamed");
    }
    if before.project_path != after.project_path {
        let leaf = |path: &str| {
            std::path::Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        tracing::info!(target: "session.rename", session = %id, from = %leaf(&before.project_path), to = %leaf(&after.project_path), "worktree renamed");
    }
    if before.group_path != after.group_path {
        tracing::info!(target: "session.sync", session = %id, field = "group", value = %after.group_path, "session updated");
    }
    if before.source_profile != after.source_profile {
        tracing::info!(target: "session.sync", session = %id, field = "profile", value = %after.source_profile, "session updated");
    }
}

async fn edit_session(
    state: &Arc<AppState>,
    id: &str,
    edit: SessionEdit,
) -> Result<EditOutcome, axum::response::Response> {
    if state.read_only {
        return Err(crate::server::api::read_only_response());
    }
    if let Some(response) = cityhall_block_non_structured(state, id).await {
        return Err(response);
    }
    let cli_rename = matches!(&edit, SessionEdit::Rename(body) if body.cli.is_some());
    let remove_container = match &edit {
        SessionEdit::Rename(body) => body.remove_container,
        SessionEdit::Worktree(body) => body.remove_container,
    };
    let leave_container = match &edit {
        SessionEdit::Rename(body) => body.leave_container,
        SessionEdit::Worktree(body) => body.leave_container,
    };
    let typed_worktree_errors = cli_rename
        || matches!(&edit, SessionEdit::Worktree(body) if body.expected_profile.is_some());
    match &edit {
        SessionEdit::Rename(body) => {
            if let Some(cli) = &body.cli {
                if cli.expected_profile.is_empty()
                    || body.profile.is_some()
                    || (cli.branch.is_some() && body.rename_branch)
                    || (cli.branch.is_none() && body.title.is_none() && body.group.is_none())
                {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_cli_rename",
                        "CLI rename requires a selected profile and a title, group or exact branch edit. An exact branch cannot be combined with a title-derived branch rename.",
                    ));
                }
            }
            if let Some(title) = &body.title {
                if title.trim().is_empty() {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_title",
                        "Title cannot be empty",
                    ));
                }
                if let Err(message) = validate_display_label(title.trim(), "title") {
                    return Err(api_error(StatusCode::BAD_REQUEST, "invalid_title", message));
                }
            }
            if let Some(group) = &body.group {
                if !group.is_empty() {
                    if let Err(message) = validate_display_label(group, "group") {
                        return Err(api_error(StatusCode::BAD_REQUEST, "invalid_group", message));
                    }
                }
            }
            if body
                .profile
                .as_ref()
                .is_some_and(|profile| profile.is_empty())
            {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_profile",
                    "Profile cannot be empty",
                ));
            }
        }
        SessionEdit::Worktree(body) if body.name.trim().is_empty() => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_worktree_name",
                "Workdir name cannot be empty",
            ));
        }
        SessionEdit::Worktree(_) => {}
    }
    // Repository discovery can touch arbitrary checkout filesystems.
    let recovery_scope = match &edit {
        SessionEdit::Worktree(body) => Some((body.expected_profile.as_deref(), true)),
        SessionEdit::Rename(body) => body.cli.as_ref().and_then(|cli| {
            (body.title.is_some() || cli.branch.is_some() || body.rename_branch)
                .then_some((Some(cli.expected_profile.as_str()), false))
        }),
    };
    let recovery = if let Some((expected, standalone)) = recovery_scope {
        let live = state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .filter(|row| expected.is_none_or(|profile| profile == row.source_profile))
            .filter(|row| {
                standalone
                    || row
                        .worktree_info
                        .as_ref()
                        .is_some_and(|info| info.managed_by_aoe)
            })
            .cloned();
        if let Some(live) = live {
            let state = state.clone();
            match tokio::task::spawn_blocking(move || {
                observe_recovered_worktree(state, &live, standalone)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            }
        } else {
            Ok(None)
        }
    } else {
        Ok(None)
    };
    let busy = || {
        api_error_with_code_header(
            ApiErrorCode::LifecycleLocked,
            "Another operation is in progress on this Session; nothing changed",
        )
    };
    let mut deadline = None;
    let mut contention_deadline =
        || *deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(250));
    state.session_service.wait_for_receipt_save(id).await;
    let mut namespace = state.profile_namespace.clone().write_owned().await;
    let (namespace, submission, guard) = loop {
        // Wait on a contended gate alone, then retry namespace -> submission -> instance.
        if let Some(submission) = state.session_service.try_prompt_submission(id).await {
            let instance = state.instance_lock(id).await;
            if let Ok(guard) = instance.clone().try_lock_owned() {
                break (namespace, submission, guard);
            }
            drop(submission);
            drop(namespace);
            drop(
                timeout_at(contention_deadline(), instance.lock_owned())
                    .await
                    .map_err(|_| busy())?,
            );
        } else {
            drop(namespace);
            drop(
                timeout_at(
                    contention_deadline(),
                    state.session_service.prompt_submission_for_session(id),
                )
                .await
                .map_err(|_| busy())?
                .ok_or_else(session_not_found)?,
            );
        }
        let deadline = contention_deadline();
        if Instant::now() >= deadline {
            return Err(busy());
        }
        namespace = timeout_at(deadline, state.profile_namespace.clone().write_owned())
            .await
            .map_err(|_| busy())?;
    };
    let live = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .cloned()
        .ok_or_else(session_not_found)?;
    let requested_profile = match &edit {
        SessionEdit::Rename(body) => {
            if body
                .cli
                .as_ref()
                .is_some_and(|cli| cli.expected_profile != live.source_profile)
            {
                return Err(api_error_with_code_header(
                    ApiErrorCode::ProfileMismatch,
                    "Session no longer belongs to the selected profile",
                ));
            }
            body.profile.as_deref().unwrap_or(&live.source_profile)
        }
        SessionEdit::Worktree(body) => {
            if body
                .expected_profile
                .as_ref()
                .is_some_and(|profile| profile != &live.source_profile)
            {
                return Err(api_error_with_code_header(
                    ApiErrorCode::ProfileMismatch,
                    "Session no longer belongs to the selected profile",
                ));
            }
            &live.source_profile
        }
    };
    if !state
        .canonical_metadata
        .read()
        .await
        .profiles
        .iter()
        .any(|profile| profile.name == requested_profile)
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "profile_not_found",
            "Target profile does not exist",
        ));
    }
    let target_profile = requested_profile.to_owned();
    let prepare_state = state.clone();
    let prepared = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let identity = crate::session::acquire_session_identity_lock()?;
        let title_lock = crate::session::acquire_session_title_lock(&live.id)?;
        let native = crate::server::session_store::NativeSessionStore::open(
            prepare_state.clone(),
            &live.source_profile,
            None,
        )?;
        let lifecycle = native.storage().acquire_instance_lifecycle_lock(&live.id)?;
        let rows = native.load()?;
        let durable = rows
            .iter()
            .find(|row| row.id == live.id)
            .ok_or(crate::session::SessionGone)?;
        let mut before = durable.clone();
        before.source_profile.clone_from(&live.source_profile);
        before.merge_runtime_from_reload(&live);
        anyhow::ensure!(
            before.lifecycle_reservation.is_none(),
            crate::session::LifecycleReservationError::Superseded
        );
        let mut after = before.clone();
        let tied = before.tie_workdir_applies(
            native
                .configuration(Some(&live.source_profile))?
                .session
                .tie_workdir_to_name,
        );
        let mut explicit_branch = None;
        let (name, rename_branch, allow_unchanged) = match edit {
            SessionEdit::Rename(body) => {
                let title_requested = body.title.is_some();
                if let Some(title) = body.title {
                    after.title = title.trim().to_owned();
                }
                if let Some(group) = body.group {
                    after.group_path = group;
                }
                explicit_branch = body.cli.and_then(|cli| cli.branch);
                if let Some(branch) = &explicit_branch {
                    let info = after
                        .worktree_info
                        .as_mut()
                        .filter(|info| info.managed_by_aoe)
                        .ok_or(BranchRenameRefused::NotManaged)?;
                    info.branch.clone_from(branch);
                } else if cli_rename && body.rename_branch && !tied {
                    return Err(BranchRenameRefused::NotTied.into());
                }
                let name =
                    (explicit_branch.is_none() && tied && (title_requested || body.rename_branch))
                        .then(|| worktree_edit::worktree_leaf_from_title(&after.title));
                (name, body.rename_branch, true)
            }
            SessionEdit::Worktree(body) => {
                ensure_standalone_worktree_idle(&mut before, tied)?;
                (Some(body.name.trim().to_owned()), body.rename_branch, false)
            }
        };
        let recovered = if name.is_some() || explicit_branch.is_some() {
            recovery?
        } else {
            None
        };
        if let Some(found) = &recovered {
            anyhow::ensure!(
                before.source_profile == found.profile
                    && edit_identity_matches(&before, &found.recorded)
                    && !before.is_trashed()
                    && native.storage().bound_profile_identity()? == found.profile_identity,
                crate::session::LifecycleReservationError::Superseded
            );
            after.project_path = found.path.to_string_lossy().into_owned();
        }
        after.source_profile.clone_from(&target_profile);
        let change = if let Some(name) = &name {
            let current_path = edit_checkout(&before, recovered.as_deref());
            let worktree = before
                .worktree_info
                .as_ref()
                .ok_or(crate::session::worktree_edit::WorktreeEditError::NotManaged)?;
            after.project_path =
                crate::session::worktree_edit::target_worktree_path(current_path, name)
                    .ok_or_else(|| {
                        crate::session::worktree_edit::WorktreeEditError::NoParent(
                            before.project_path.clone().into(),
                        )
                    })?
                    .to_string_lossy()
                    .into_owned();
            if rename_branch {
                after.worktree_info.as_mut().expect("checked above").branch =
                    crate::session::builder::git_sanitize_branch_name(name);
            }
            Some(WorktreeChange {
                moves_dir: FsPath::new(&after.project_path) != current_path,
                renames_branch: worktree_edit::worktree_branch_rename_required(
                    worktree,
                    name,
                    rename_branch,
                ),
            })
        } else {
            None
        };
        let moves_directory =
            FsPath::new(&after.project_path) != edit_checkout(&before, recovered.as_deref());
        let moves_workspace = moves_directory || after.project_path != before.project_path;
        // Retry owns the durable profile and checkout, not the live status overlay.
        // Refuse before worker retirement, container release, or Git effects.
        if moves_workspace || after.source_profile != before.source_profile {
            durable.require_sandbox_cleanup_resolved()?;
        }
        if let Some(change) = change {
            if allow_unchanged {
                if cli_rename
                    && (change.moves_dir || change.renames_branch)
                    && !before.is_structured()
                {
                    refresh_terminal_rename_status(&mut before);
                }
                ensure_idle(before.status.blocks_worktree_edit(), change, false)?;
            } else {
                anyhow::ensure!(
                    change.moves_dir || change.renames_branch,
                    WorktreeEditError::Unchanged
                );
            }
        }
        let current_path = edit_checkout(&before, recovered.as_deref());
        if let Some(change) = change {
            let target_branch = change.renames_branch.then_some(
                after
                    .worktree_info
                    .as_ref()
                    .expect("checked above")
                    .branch
                    .as_str(),
            );
            if let Some(found) = recovered.as_ref().filter(|_| before.is_structured()) {
                found.ensure_authority(native.storage(), change.moves_dir)?;
                worktree_edit::check_worktree_edit_target(
                    &found.git,
                    current_path,
                    FsPath::new(&after.project_path),
                    target_branch,
                )?;
            } else if change.moves_dir
                && (before.is_sandboxed() || (cli_rename && before.is_structured()))
            {
                // For a sandbox, before the user is asked about its container.
                let worktree = before
                    .worktree_info
                    .as_ref()
                    .expect("worktree change validated");
                let git = crate::git::GitWorktree::new(PathBuf::from(&worktree.main_repo_path))?;
                worktree_edit::check_worktree_edit_target(
                    &git,
                    current_path,
                    FsPath::new(&after.project_path),
                    target_branch,
                )?;
            }
        }
        let target = if target_profile != before.source_profile {
            Some(crate::server::session_store::NativeSessionStore::open(
                prepare_state,
                &target_profile,
                None,
            )?)
        } else {
            None
        };
        // Advisory preflight before ACP quiescence. The locked commit repeats this
        // before git/container effects, including for cross-profile duplicates.
        let target_rows = target.as_ref().map(SessionStore::load).transpose()?;
        ensure_unique(target_rows.as_deref().unwrap_or(&rows), &before, &after)?;
        let explicit_branch = explicit_branch
            .map(|branch| {
                let info = before
                    .worktree_info
                    .as_ref()
                    .expect("explicit branch worktree");
                ExplicitBranchEdit::prepare(info, current_path, branch)
            })
            .transpose()?;
        if moves_workspace && before.is_structured() {
            if let Some(edit) = &explicit_branch {
                if let Some(found) = &recovered {
                    found.ensure_authority(native.storage(), false)?;
                }
                edit.validate()?;
                check_explicit_branch_claims(native.storage(), &before, current_path, edit)?;
            }
        }
        let left_behind = if leave_container && moves_workspace {
            worktree_edit::leave_unreachable_pin(&mut before)?
        } else {
            None
        };
        // Before its worker is stopped.
        let removes_container = if recovered.is_some() {
            if moves_workspace && (before.is_structured() || cli_rename) {
                release_recovered_sandbox(&before, false, remove_container, &mut false)?;
            }
            remove_container
        } else {
            moves_directory
                && worktree_edit::agree_to_container_loss(
                    &before.id,
                    before.is_sandboxed(),
                    before.sandbox_pin.as_ref(),
                    before.is_structured(),
                    remove_container,
                )?
        };
        Ok((
            native,
            target,
            before,
            after,
            name,
            rename_branch,
            allow_unchanged,
            explicit_branch,
            moves_workspace,
            moves_directory,
            removes_container,
            left_behind,
            recovered,
            identity,
            title_lock,
            lifecycle,
        ))
    })
    .await;
    let (
        native,
        target,
        before,
        after,
        name,
        rename_branch,
        allow_unchanged,
        explicit_branch,
        moves_workspace,
        moves_directory,
        removes_container,
        left_behind,
        recovered,
        identity,
        title_lock,
        lifecycle,
    ) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => {
            let response = session_edit_error(&error, false, typed_worktree_errors, None);
            return Err(if cli_rename && response.status().is_server_error() {
                rename_not_applied()
            } else {
                response
            });
        }
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "session edit preparation task failed");
            if cli_rename {
                return Err(rename_not_applied());
            }
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "title_lock_failed",
                "Could not prepare session edit",
            ));
        }
    };
    // Never call the supervisor while a storage/publication lock is held.
    if moves_workspace || after.source_profile != before.source_profile {
        quiesce_structured_worker(state, id, &before).await?;
    }
    #[cfg(test)]
    if recovered.is_some() {
        notify_recovery_hook(&BEFORE_RECOVERED_COMMIT, id);
    }
    let effect_applied = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let effect_flag = effect_applied.clone();
    let sandbox_removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let removed_flag = sandbox_removed.clone();
    let sandbox_aside_removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let aside_removed_flag = sandbox_aside_removed.clone();
    let worktree_outcome = Arc::new(std::sync::Mutex::new(None));
    let worktree_outcome_slot = worktree_outcome.clone();
    let old_title = before.title.clone();
    let new_title = after.title.clone();
    let (log_before, log_after) = (before.clone(), after.clone());
    let structured = before.is_structured();
    let stops_container = structured && remove_container && moves_directory && recovered.is_none();
    let profiles = vec![before.source_profile.clone(), after.source_profile.clone()];
    let committed = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let changes = [(before, after)];
        let (before, after) = (&changes[0].0, &changes[0].1);
        let current_path = edit_checkout(before, recovered.as_deref());
        let pin_removed = std::sync::atomic::AtomicBool::new(false);
        let _forget = ForgetRemovedPin {
            stores: [Some(&native), target.as_ref()],
            row: before,
            removed: &pin_removed,
        };
        if stops_container {
            // The worker's container outlives it, and the user agreed to lose it.
            if let Err(error) = worktree_edit::stop_sandbox_container(
                &before.id,
                before.is_sandboxed(),
                before.sandbox_pin.as_ref(),
            ) {
                tracing::warn!(target: "containers.runtime", session = %before.id, %error,
                    "could not stop the sandbox container before the worktree move");
            }
        }
        let release_recovered = || -> anyhow::Result<()> {
            let mut aside_removed = false;
            let released =
                release_recovered_sandbox(before, true, remove_container, &mut aside_removed);
            aside_removed_flag.store(aside_removed, std::sync::atomic::Ordering::SeqCst);
            let removed = released?;
            pin_removed.store(removed, std::sync::atomic::Ordering::SeqCst);
            removed_flag.store(removed, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };
        let effect = |candidate: &Instance| -> anyhow::Result<()> {
            if let Some(edit) = &explicit_branch {
                if let Some(found) = &recovered {
                    found.ensure_authority(native.storage(), false)?;
                }
                check_explicit_branch_claims(native.storage(), before, current_path, edit)?;
                if let Some(found) = recovered
                    .as_ref()
                    .filter(|_| moves_workspace && before.is_sandboxed())
                {
                    edit.validate()?;
                    release_recovered()?;
                    found.ensure_authority(native.storage(), false)?;
                }
                match edit.apply() {
                    Ok(false) => {}
                    Ok(true) => {
                        effect_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        *worktree_outcome_slot.lock().expect("worktree outcome slot") =
                            Some(worktree_edit::WorktreeEditOutcome {
                                new_path: current_path.to_owned(),
                                new_branch: Some(edit.branch().to_owned()),
                                warning: None,
                            });
                    }
                    Err(error) => {
                        if error.is::<BranchRenameUnconfirmed>() {
                            effect_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        return Err(error);
                    }
                }
                return Ok(());
            }
            let Some(name) = name.as_deref() else {
                return Ok(());
            };
            let request = worktree_edit::WorktreeEditRequest {
                worktree_info: before
                    .worktree_info
                    .as_ref()
                    .expect("validated managed worktree"),
                current_path,
                new_name: name,
                rename_branch,
            };
            let result = if let Some(found) = &recovered {
                found.ensure_authority(native.storage(), moves_directory)?;
                let target_branch = after
                    .worktree_info
                    .as_ref()
                    .filter(|info| info.branch != request.worktree_info.branch)
                    .map(|info| info.branch.as_str());
                worktree_edit::check_worktree_edit_target(
                    &found.git,
                    current_path,
                    FsPath::new(&after.project_path),
                    target_branch,
                )?;
                if moves_workspace {
                    release_recovered()?;
                }
                if before.is_sandboxed() {
                    found.ensure_authority(native.storage(), moves_directory)?;
                }
                if allow_unchanged && !moves_directory && target_branch.is_none() {
                    return Ok(());
                }
                worktree_edit::edit_worktree_workdir_in(request, Some(&found.git)).map_err(
                    |error| match error {
                        WorktreeEditError::Move(error) if before.is_sandboxed() => {
                            crate::containers::DockerContainer::from_session_id(&before.id)
                                .still_holds_folder(&error.to_string())
                                .map_or(
                                    WorktreeEditError::Move(error),
                                    WorktreeEditError::ContainerHolds,
                                )
                        }
                        error => error,
                    },
                )
            } else {
                let mut removal = SandboxReleaseRemoval::default();
                let released = ensure_container_released(
                    &before.id,
                    before.is_sandboxed(),
                    before.sandbox_pin.as_ref(),
                    WorktreeChange {
                        moves_dir: moves_directory,
                        renames_branch: false,
                    },
                    current_path,
                    removes_container,
                    &mut removal,
                );
                pin_removed.store(removal.pin_removed, std::sync::atomic::Ordering::SeqCst);
                aside_removed_flag.store(
                    removal.recorded_aside_removed,
                    std::sync::atomic::Ordering::SeqCst,
                );
                removed_flag.store(
                    (removal.container_removed && !removal.recorded_aside_removed)
                        || removal.pin_removed
                        || (removes_container && released.is_ok()),
                    std::sync::atomic::Ordering::SeqCst,
                );
                let released = released?;
                apply_worktree_edit(request, released)
            };
            match result {
                Ok(result) => {
                    effect_flag.store(
                        result.new_path != current_path || result.new_branch.is_some(),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    anyhow::ensure!(
                        result.new_path == std::path::Path::new(&candidate.project_path)
                            && result.new_branch.as_deref().is_none_or(|branch| candidate
                                .worktree_info
                                .as_ref()
                                .is_some_and(|worktree| worktree.branch == branch)),
                        "git edit landed at a different path or branch than the metadata candidate"
                    );
                    *worktree_outcome_slot.lock().expect("worktree outcome slot") = Some(result);
                    Ok(())
                }
                Err(crate::session::worktree_edit::WorktreeEditError::Unchanged)
                    if allow_unchanged =>
                {
                    Ok(())
                }
                Err(error) => {
                    if matches!(
                        error,
                        crate::session::worktree_edit::WorktreeEditError::RollbackFailed { .. }
                    ) {
                        effect_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Err(error.into())
                }
            }
        };
        if let Some(target) = &target {
            let group_move =
                crate::session::GroupMovePlan::single(&before.group_path, &after.group_path);
            native.move_instances_to_with_effect(
                target,
                &changes,
                crate::session::ProfileMovePlan {
                    group_move: &group_move,
                    merge_complete_post: true,
                    account_swap: false,
                },
                |rows, candidates| {
                    let candidate = &candidates[0];
                    anyhow::ensure!(
                        edit_identity_matches(candidate, after),
                        crate::session::LifecycleReservationError::Superseded
                    );
                    ensure_unique(rows, before, candidate).map_err(Into::into)
                },
                |candidates| effect(&candidates[0]),
            )?;
        } else {
            let result = (&native as &dyn SessionStore).update(|rows, groups| {
                let row = rows
                    .iter()
                    .find(|row| row.id == before.id)
                    .ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    edit_identity_matches(row, before),
                    crate::session::LifecycleReservationError::Superseded
                );
                ensure_unique(rows, before, after)?;
                effect(after)?;
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == before.id)
                    .expect("row validated above");
                row.title.clone_from(&after.title);
                row.group_path.clone_from(&after.group_path);
                row.project_path.clone_from(&after.project_path);
                if (rename_branch && name.is_some()) || explicit_branch.is_some() {
                    row.worktree_info.clone_from(&after.worktree_info);
                }
                if !row.group_path.is_empty() {
                    let mut tree = crate::session::GroupTree::new_with_groups(&[], groups);
                    tree.create_group(&row.group_path);
                    *groups = tree.get_all_groups();
                }
                Ok(())
            });
            if let Err(error) = result {
                if let Some(edit) = explicit_branch
                    .as_ref()
                    .filter(|_| effect_flag.load(std::sync::atomic::Ordering::SeqCst))
                {
                    match rollback_explicit_branch(native.storage(), before, edit, &error) {
                        Ok(true) => effect_flag.store(false, std::sync::atomic::Ordering::SeqCst),
                        Ok(false) => {}
                        Err(rollback) => tracing::error!(
                            target: "http.api.sessions", session = %before.id, %rollback,
                            "could not roll back explicit branch rename",
                        ),
                    }
                }
                return Err(error);
            }
        }
        // Only explicit abandonment uses the unconditional forget. The drop guard
        // handles verified pin removal; removing a different container is not enough.
        if left_behind.is_some() {
            let store = target.as_ref().unwrap_or(&native);
            worktree_edit::forget_saved_pin(store, &changes[0].0.id);
        }
        Ok((identity, title_lock, lifecycle, left_behind))
    })
    .await;
    let (locks, left_behind) = match committed {
        Ok(Ok((identity, title_lock, lifecycle, left_behind))) => {
            ((identity, title_lock, lifecycle), left_behind)
        }
        Ok(Err(error)) => {
            let partial = effect_applied.load(std::sync::atomic::Ordering::SeqCst);
            if partial {
                state
                    .mark_reload_failure(crate::daemon::RuntimeHealth::Degraded {
                        code: crate::daemon::ReloadFailureCode::ProfileData,
                        profiles,
                    })
                    .await;
            }
            return Err(session_edit_error(
                &error,
                partial,
                typed_worktree_errors,
                if sandbox_removed.load(std::sync::atomic::Ordering::SeqCst) {
                    Some(SANDBOX_REMOVED_NOTICE)
                } else {
                    sandbox_aside_removed
                        .load(std::sync::atomic::Ordering::SeqCst)
                        .then_some(worktree_edit::RECORDED_ASIDE_REMOVED_NOTICE)
                },
            ));
        }
        Err(error) => {
            tracing::error!(target: "http.api.sessions", %error, "session edit task failed after admission");
            state
                .mark_reload_failure(crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles,
                })
                .await;
            return Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "persist_failed",
                "Session edit task failed; git effects may have occurred and were not rolled back",
            ));
        }
    };
    log_committed_edit(id, &log_before, &log_after);
    let mut warnings = Vec::new();
    let mut worktree = worktree_outcome
        .lock()
        .expect("worktree outcome slot")
        .take();
    warnings.extend(worktree.as_mut().and_then(|effect| effect.warning.take()));
    warnings.extend(left_behind);
    if old_title != new_title && !structured {
        let rekey_id = id.to_owned();
        match tokio::task::spawn_blocking(move || rekey_tmux(&rekey_id, &old_title, &new_title))
            .await
        {
            Ok(warning) => warnings.extend(warning),
            Err(error) => warnings.push(rekey_warning(&error)),
        }
    }
    drop(locks);
    drop(guard);
    drop(submission);
    drop(namespace);
    let cli = cli_rename.then(|| CliRenameOutcome {
        old_title: log_before.title,
        title: log_after.title,
        new_path: moves_directory.then_some(log_after.project_path),
        new_branch: worktree
            .as_mut()
            .and_then(|effect| effect.new_branch.take()),
    });
    Ok(EditOutcome {
        warnings,
        worktree,
        cli,
    })
}

fn session_edit_error(
    error: &anyhow::Error,
    partial: bool,
    typed_worktree_errors: bool,
    sandbox_notice: Option<&str>,
) -> axum::response::Response {
    let describe = |message: &str| match sandbox_notice {
        Some(notice) => format!("{message} {notice}."),
        None => message.to_owned(),
    };
    if error.is::<BranchOwnershipUnavailable>() {
        return rename_not_applied();
    }
    if error.is::<BranchRenameUnconfirmed>() {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persist_failed",
            describe("The Git branch rename outcome could not be verified; inspect the worktree before retrying."),
        );
    }
    if partial {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "persist_failed",
            describe("Git effects occurred, but the session edit could not be committed and published; the filesystem/branch effects were not rolled back"));
    }
    if error.is::<crate::session::SessionGone>() {
        return session_not_found();
    }
    if error.is::<crate::session::NativeStoreUnavailable>()
        || error.is::<crate::session::SessionCommitApplied>()
    {
        if sandbox_notice.is_some() {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "persist_failed",
                describe("Could not complete the edit"),
            );
        }
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if let Some(blocked) = error.downcast_ref::<crate::session::SandboxCleanupBlocked>() {
        return api_error_with_code_header(blocked.code(), describe(&blocked.to_string()));
    }
    if error.is::<crate::session::LifecycleReservationError>()
        || error.is::<crate::session::ProfileMoveRejected>()
    {
        return api_error(
            StatusCode::CONFLICT,
            "superseded",
            describe("Session changed while preparing its edit"),
        );
    }
    if let Some(error) = error.downcast_ref::<BranchRenameRefused>() {
        let code = match error {
            BranchRenameRefused::Conflict(_) => ApiErrorCode::WorktreeEditConflict,
            BranchRenameRefused::TargetExists => ApiErrorCode::RenameBranchExists,
            BranchRenameRefused::Shared => ApiErrorCode::RenameBranchShared,
            BranchRenameRefused::Invalid => ApiErrorCode::RenameBranchInvalid,
            BranchRenameRefused::Protected => ApiErrorCode::RenameBranchProtected,
            BranchRenameRefused::NotManaged => ApiErrorCode::RenameBranchNotManaged,
            BranchRenameRefused::NotTied => ApiErrorCode::RenameBranchNotTied,
        };
        return api_error_with_code_header(code, describe(&error.to_string()));
    }
    if let Some(error) = error.downcast_ref::<RecoveredSandboxUnverified>() {
        return if typed_worktree_errors {
            api_error_with_code_header(ApiErrorCode::WorktreeEditConflict, error.to_string())
        } else {
            api_error(
                StatusCode::CONFLICT,
                "worktree_edit_failed",
                error.to_string(),
            )
        };
    }
    if let Some(refusal) = error.downcast_ref::<RenameRefusal>() {
        let code = match refusal {
            RenameRefusal::Duplicate(_) => ApiErrorCode::DuplicateSession,
            RenameRefusal::Running | RenameRefusal::ContainerHoldsWorktree => {
                ApiErrorCode::SessionRunning
            }
            RenameRefusal::ContainerRemovalRequired(_) => ApiErrorCode::ContainerRemovalRequired,
            RenameRefusal::SandboxUnreachable(_) => ApiErrorCode::SandboxUnreachable,
            RenameRefusal::ContainerLeaveRequired(_) => ApiErrorCode::ContainerLeaveRequired,
            RenameRefusal::Tied => ApiErrorCode::WorktreeTied,
        };
        // A refused edit may still have removed the container on the first endpoint.
        // Do not send an endpoint diagnostic along with that public notice.
        if sandbox_notice.is_some() {
            let reason = match refusal {
                RenameRefusal::ContainerRemovalRequired(_) => {
                    "The sandbox container that still holds the worktree must be removed before its folder can move. Removal deletes files written outside the mounted folders."
                }
                RenameRefusal::ContainerLeaveRequired(_) => {
                    "The runtime with the remaining sandbox container did not answer. Its files outside mounted folders stay in that container, and its processes may still change the checkout."
                }
                RenameRefusal::SandboxUnreachable(_) => {
                    "AoE could not reach the runtime with the remaining sandbox container."
                }
                _ => return api_error_with_code_header(code, describe(&refusal.to_string())),
            };
            return api_error_with_code_header(code, describe(reason));
        }
        // Clients read the message only under a code they know.
        let carries_message = matches!(
            code,
            ApiErrorCode::ContainerRemovalRequired
                | ApiErrorCode::ContainerLeaveRequired
                | ApiErrorCode::SandboxUnreachable
        );
        return if typed_worktree_errors || carries_message {
            api_error_with_code_header(code, refusal.to_string())
        } else {
            api_error(code.status(), code.as_str(), refusal.to_string())
        };
    }
    if let Some(error) = error.downcast_ref::<WorktreeEditError>() {
        let (status, message) = worktree_edit_error_response(error);
        let message = describe(&message);
        if matches!(error, WorktreeEditError::ContainerHolds(_)) {
            return api_error_with_code_header(ApiErrorCode::ContainerRemovalRequired, message);
        }
        if !typed_worktree_errors {
            return api_error(status, "worktree_edit_failed", message);
        }
        let code = match error {
            WorktreeEditError::NotManaged => ApiErrorCode::WorktreeNotManaged,
            WorktreeEditError::Unchanged => ApiErrorCode::WorktreeNameUnchanged,
            _ if status == StatusCode::CONFLICT => ApiErrorCode::WorktreeEditConflict,
            _ => return api_error(status, "worktree_edit_failed", message),
        };
        return api_error_with_code_header(code, message);
    }
    tracing::error!(target: "http.api.sessions", %error, "session edit failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "persist_failed",
        describe("Could not persist the session edit"),
    )
}

/// Quiesce a structured-view worker before its worktree directory or profile
/// moves. A live ACP worker is pinned to its launch cwd and profile: moving the
/// directory crash-loops it at the stale cwd (#2260), and a profile move leaves
/// it running under the old profile (#4919). `blocks_worktree_edit` misses both
/// because a "stopped" structured session sits at Idle yet still owns a worker.
///
/// The stop is reversible: it keeps the transcript and `acp_session_id`, so the
/// reconciler fresh-spawns under the new path and profile and resumes via
/// session/load. Callers hold `instance_lock` across shutdown, move and persist.
/// Waits for retirement to settle, since `shutdown` also succeeds for a worker
/// that is already stopping. Refuses the move (409) if a live worker is not
/// proven stopped within the deadline, or a host session's restart `sandbox.required` refuses.
async fn quiesce_structured_worker(
    state: &Arc<AppState>,
    id: &str,
    row: &Instance,
) -> Result<(), axum::response::Response> {
    if !row.is_structured() {
        return Ok(());
    }
    if let Some(refused) = crate::server::api::refuse_host_launch(row.is_sandboxed()) {
        return Err(refused);
    }
    match state
        .acp_supervisor
        .shutdown_and_wait(id, std::time::Duration::from_secs(5))
        .await
    {
        Ok(()) | Err(crate::acp::supervisor::SupervisorError::UnknownSession(_)) => Ok(()),
        Err(e) => {
            tracing::warn!(
                target: "http.api.sessions",
                session = %id,
                "could not stop structured-view worker before move: {e}"
            );
            Err(api_error(
                StatusCode::CONFLICT,
                "worker_shutdown_failed",
                "Could not stop the structured view worker before renaming; retry in a moment",
            ))
        }
    }
}

/// Map a worktree-edit failure to an HTTP status and client-safe message.
/// Validation failures are 400/409; git/IO failures stay generic, since raw git
/// stderr and IO paths must not reach the wire.
fn worktree_edit_error_response(
    e: &crate::session::worktree_edit::WorktreeEditError,
) -> (StatusCode, String) {
    use crate::session::worktree_edit::WorktreeEditError as E;
    match e {
        E::NotManaged => (
            StatusCode::BAD_REQUEST,
            "This worktree is not managed by aoe; its workdir name cannot be edited".to_string(),
        ),
        E::EmptyName => (
            StatusCode::BAD_REQUEST,
            "Workdir name cannot be empty".to_string(),
        ),
        E::Unchanged => (
            StatusCode::BAD_REQUEST,
            "The workdir name is unchanged".to_string(),
        ),
        E::NoParent(_) => (
            StatusCode::BAD_REQUEST,
            "Cannot determine the worktree's parent directory".to_string(),
        ),
        E::SourceMissing(_) => (
            StatusCode::CONFLICT,
            "The worktree directory no longer exists on disk".to_string(),
        ),
        E::TargetExists(_) => (
            StatusCode::CONFLICT,
            "A directory with that name already exists".to_string(),
        ),
        E::BranchExists(name) => (
            StatusCode::CONFLICT,
            format!("Branch '{name}' already exists"),
        ),
        E::RollbackFailed { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to move the worktree, and rolling back the branch rename also failed; the repository may be left on the new branch".to_string(),
        ),
        E::ContainerHolds(message) => (StatusCode::CONFLICT, message.clone()),
        E::Git(_) | E::Move(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to move the worktree".to_string(),
        ),
    }
}

pub async fn attach_session_project(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    principal: Option<axum::Extension<crate::server::principal::Principal>>,
    body: Result<Json<AttachProjectBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return crate::server::api::read_only_response();
    }
    if let Some(response) = crate::server::api::cityhall_block(&state) {
        return response;
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let strict = body.expected_profile.is_some();
    let local = principal.is_some_and(|axum::Extension(principal)| principal.is_local_peer());
    let raw = if strict {
        &body.project
    } else {
        body.project.trim()
    };
    if raw.is_empty() {
        if strict {
            return attach_project_diagnostic(
                &id,
                ApiErrorCode::AttachProjectRefused,
                local,
                None,
                "Project path or name is required",
            );
        }
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_project",
            "Project path or name is required",
        );
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    let profile = match state.instances.read().await.iter().find(|row| row.id == id) {
        Some(row) => {
            if body
                .expected_profile
                .as_ref()
                .is_some_and(|profile| profile != &row.source_profile)
            {
                return attach_project_refusal(ApiErrorCode::ProfileMismatch);
            }
            row.source_profile.clone()
        }
        None if strict => return attach_project_refusal(ApiErrorCode::SessionNotFound),
        None => return session_not_found(),
    };
    let repo = match resolve_project_input(&profile, raw).await {
        Ok(repo) => repo,
        Err(message) if strict => {
            return attach_project_diagnostic(
                &id,
                ApiErrorCode::AttachProjectRefused,
                local,
                None,
                message,
            )
        }
        Err(message) => return api_error(StatusCode::BAD_REQUEST, "invalid_project", message),
    };
    let on_existing = if body.attach_existing_branch {
        crate::session::attach_project::ExistingBranch::Attach
    } else {
        crate::session::attach_project::ExistingBranch::Refuse
    };
    let result = crate::server::attach_project::attach_project(
        &state,
        &id,
        &repo,
        on_existing,
        strict,
        body.remove_container,
        body.leave_container,
    )
    .await;
    drop(namespace);
    match result {
        Ok((outcome, worker)) => {
            use crate::server::attach_project::WorkerOutcome;
            tracing::info!(target: "session.attach", session = %id, repo = %repo.display(), "project attached");
            let worker = match worker {
                WorkerOutcome::Restarted => AttachedWorkerOutcome::Restarted,
                WorkerOutcome::NotRunning => AttachedWorkerOutcome::NotRunning,
                WorkerOutcome::RestartFailed(message) => {
                    AttachedWorkerOutcome::RestartFailed { message }
                }
            };
            crate::server::runtime::session_mutation_response(
                &state,
                &id,
                Some(AttachProjectOutcome {
                    attached: AttachedProject {
                        name: outcome.repo.name,
                        worktree_path: outcome.repo.worktree_path,
                        branch: outcome.repo.branch,
                        branch_created: !outcome.repo.branch_preexisting,
                        moved_to: outcome.moved_to,
                    },
                    warnings: outcome.warnings,
                    worker,
                }),
            )
            .await
        }
        Err(error) => {
            use crate::server::attach_project::AttachError;
            match &error {
                AttachError::NotFound if strict => {
                    attach_project_refusal(ApiErrorCode::SessionNotFound)
                }
                AttachError::NotFound => session_not_found(),
                AttachError::Refused(code) => attach_project_refusal(*code),
                AttachError::SandboxPolicy(cause) => {
                    crate::server::api::sandbox_policy_response(cause)
                }
                AttachError::ContainerRemovalRequired(reason) => api_error_with_code_header(
                    ApiErrorCode::ContainerRemovalRequired,
                    reason.clone(),
                ),
                AttachError::ContainerLeaveRequired(reason) => {
                    api_error_with_code_header(ApiErrorCode::ContainerLeaveRequired, reason.clone())
                }
                AttachError::SandboxUnreachable(reason) => {
                    api_error_with_code_header(ApiErrorCode::SandboxUnreachable, reason.clone())
                }
                AttachError::Unconfirmed {
                    loss: Some(loss),
                    recovery,
                } => {
                    let mut message = format!(
                        "AoE could not confirm the result of the project attachment. {loss}. \
                         Check the session and its folders before trying again."
                    );
                    if let Some(recovery) = recovery.as_ref().filter(|_| local) {
                        message.push('\n');
                        message.push_str(recovery);
                    }
                    api_error_with_code_header(ApiErrorCode::OutcomeUnconfirmed, message)
                }
                AttachError::Unconfirmed { loss: None, .. } => {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                AttachError::TurnInFlight if strict => {
                    attach_project_refusal(ApiErrorCode::SessionRunning)
                }
                AttachError::TurnInFlight => {
                    api_error(StatusCode::CONFLICT, "turn_in_flight", error.to_string())
                }
                AttachError::Rejected(cause)
                    if cause
                        .is::<crate::session::attach_project::AttachPrimaryRecoveryRequired>()
                        || cause.is::<crate::session::attach_project::AttachPrimaryRecovered>() =>
                {
                    use crate::session::attach_project::{
                        AttachPrimaryRecovered, AttachPrimaryRecoveryRequired,
                    };
                    let recovery = cause
                        .downcast_ref::<AttachPrimaryRecoveryRequired>()
                        .map(ToString::to_string)
                        .or_else(|| {
                            cause
                                .downcast_ref::<AttachPrimaryRecovered>()
                                .map(ToString::to_string)
                        })
                        .expect("attachment recovery error");
                    attach_project_diagnostic(
                        &id,
                        ApiErrorCode::AttachProjectRefused,
                        local,
                        lost_container(cause),
                        format!("{recovery}\n{cause:#}"),
                    )
                }
                AttachError::Rejected(cause)
                    if cause.is::<crate::session::NativeStoreUnavailable>()
                        || cause.is::<crate::session::SessionCommitApplied>()
                        || cause
                            .is::<crate::session::attach_project::AttachRollbackIncomplete>() =>
                {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                AttachError::Rejected(cause) if strict || (local && !save_failed(cause)) => {
                    use crate::session::attach_project::{AttachBranchExists, AttachResumeBound};
                    let code = if cause.is::<AttachBranchExists>() {
                        ApiErrorCode::AttachBranchExists
                    } else if cause.is::<AttachResumeBound>() {
                        ApiErrorCode::AttachResumeBound
                    } else {
                        ApiErrorCode::AttachProjectRefused
                    };
                    let lost = lost_container(cause);
                    attach_project_diagnostic(&id, code, local, lost, format!("{cause:#}"))
                }
                AttachError::Rejected(cause) if save_failed(cause) => api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "persist_failed",
                    error.to_string(),
                ),
                AttachError::Rejected(_) => {
                    api_error(StatusCode::BAD_REQUEST, "attach_failed", error.to_string())
                }
            }
        }
    }
}

fn save_failed(cause: &anyhow::Error) -> bool {
    cause.is::<crate::session::attach_project::AttachPersistFailed>()
}

fn lost_container(cause: &anyhow::Error) -> Option<&str> {
    cause
        .downcast_ref::<crate::server::attach_project::ContainerLost>()
        .map(|lost| lost.notice.as_str())
}

fn attach_project_diagnostic(
    id: &str,
    code: ApiErrorCode,
    local: bool,
    lost: Option<&str>,
    message: impl Into<String>,
) -> axum::response::Response {
    let mut message = message.into();
    tracing::warn!(target: "session.attach", session = ?id, code = code.as_str(), reason = ?message, "project attachment refused");
    if local {
        // Leave room under the client's 8 KiB cap even after JSON escaping.
        const MAX_MESSAGE_BYTES: usize = 1024;
        if message.len() > MAX_MESSAGE_BYTES {
            message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES));
            message.push_str("… (see Daemon log)");
        }
        api_error_with_code_header(code, message)
    } else if let Some(lost) = lost {
        api_error_with_code_header(code, format!("Project attachment refused. {lost}."))
    } else {
        attach_project_refusal(code)
    }
}

fn attach_project_refusal(code: ApiErrorCode) -> axum::response::Response {
    api_error_with_code_header(code, "Project attachment refused")
}

/// Resolve the request's `project` field to a host path: an absolute path is
/// taken as-is, anything else is looked up in the project registry so the web
/// picker can send the name it displays.
async fn resolve_project_input(profile: &str, raw: &str) -> Result<std::path::PathBuf, String> {
    // `Path` here is axum's extractor, so std types are qualified.
    if std::path::Path::new(raw).is_absolute() {
        return Ok(std::path::PathBuf::from(raw));
    }
    let profile = profile.to_string();
    let name = raw.to_string();
    tokio::task::spawn_blocking(move || {
        crate::session::projects::resolve_names(&profile, &[name])
            .map_err(|e| format!("{e:#}"))
            .and_then(|projects| {
                projects
                    .into_iter()
                    .next()
                    .map(|p| std::path::PathBuf::from(p.path))
                    .ok_or_else(|| "Project not found in the registry".to_string())
            })
    })
    .await
    .map_err(|e| format!("project lookup panicked: {e}"))?
}
