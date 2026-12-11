//! Shared session deletion logic used by CLI, TUI, and web server.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::time::Timestamp;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::containers::DockerContainer;
use crate::git::cleanup::{remove_managed_worktree, WorktreeCleanupOptions};
use crate::git::GitWorktree;
use crate::session::config::repo_config;
use crate::session::path_identity::{canonicalize_or_raw, CleanupProtection};
use crate::session::storage::StorageFlock;
use crate::session::{
    Instance, LifecycleOperation, LifecycleReservationError, SessionStore, Storage,
};
#[derive(Clone, Serialize, Deserialize)]
pub struct DeletionRequest {
    pub session_id: String,
    pub instance: Instance,
    pub delete_worktree: bool,
    pub delete_branch: bool,
    pub delete_sandbox: bool,
    pub force_delete: bool,
    /// When `true`, on_destroy hooks run detached from the controlling
    /// terminal (TUI/web). When `false`, hooks inherit stdin/stdout so
    /// interactive prompts work (CLI).
    pub detach_hooks: bool,
    /// When `true` AND `instance.scratch` is `true`, the scratch directory
    /// is left on disk instead of being removed. The kept path is logged at
    /// info level and surfaced in the deletion result's messages. Has no
    /// effect on non-scratch sessions.
    pub keep_scratch: bool,
}

pub use aoe_daemon_client::CleanupIntent;

/// Returns `(delete_worktree, delete_branch, delete_sandbox)`.
fn resolve_cleanup(
    intent: &CleanupIntent,
    config: &crate::session::config::Config,
    managed: bool,
    sandboxed: bool,
) -> (bool, bool, bool) {
    let delete_worktree = intent.delete_worktree && managed;
    let delete_branch = managed
        && (intent.delete_branch || (delete_worktree && config.worktree.delete_branch_on_cleanup));
    let delete_sandbox = sandboxed && !intent.keep_container && config.sandbox.auto_cleanup;
    (delete_worktree, delete_branch, delete_sandbox)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionDisposition {
    Removed,
    KeptRestored,
    AlreadyGone,
    /// Another lifecycle operation holds the session; nothing changed, retry later.
    Busy,
    /// The selection changed after it was made; re-select before retrying.
    Superseded,
    Failed,
}

#[derive(Debug)]
pub struct DeletionResult {
    pub session_id: String,
    pub success: bool,
    pub messages: Vec<String>,
    pub errors: Vec<String>,
    pub disposition: DeletionDisposition,
    pub teardown_started: bool,
    /// Latest durable row when the transaction deliberately kept it.
    pub retained_instance: Option<Instance>,
    /// Operation that blocked a `Busy` result, as decided by the claim.
    busy_holder: Option<LifecycleOperation>,
}

impl DeletionResult {
    fn rejected(
        session_id: String,
        disposition: DeletionDisposition,
        message: impl Into<String>,
        retained_instance: Option<Instance>,
    ) -> Self {
        Self {
            session_id,
            success: false,
            messages: Vec::new(),
            errors: vec![message.into()],
            disposition,
            retained_instance,
            teardown_started: false,
            busy_holder: None,
        }
    }

    /// The reservation error for a `Busy` or `Superseded` result.
    pub fn conflict(&self) -> Option<LifecycleReservationError> {
        match self.disposition {
            DeletionDisposition::Busy => Some(
                self.busy_holder
                    .map_or(LifecycleReservationError::Superseded, |holder| {
                        LifecycleReservationError::Busy(holder)
                    }),
            ),
            DeletionDisposition::Superseded => Some(LifecycleReservationError::Superseded),
            _ => None,
        }
    }
}

pub(crate) struct TrashPurgeConsent {
    pub trashed_at: crate::time::Timestamp,
    pub trash_lifecycle_id: String,
    pub lifecycle_generation: u64,
    pub force_failed: bool,
}

impl TrashPurgeConsent {
    fn matches(&self, row: &Instance) -> bool {
        row.trashed_at == Some(self.trashed_at)
            && row.trash_lifecycle_id.as_ref() == Some(&self.trash_lifecycle_id)
            && row.lifecycle_generation == self.lifecycle_generation
    }
}

pub(crate) fn drop_failed_purge(
    store: &dyn SessionStore,
    id: &str,
    consent: &TrashPurgeConsent,
) -> Result<Option<Instance>> {
    let _identity = crate::session::acquire_session_identity_lock()?;
    let _title = crate::session::acquire_session_title_lock(id)?;
    let _lifecycle = store.storage().acquire_instance_lifecycle_lock(id)?;
    store.update(|rows, _| {
        let index = rows
            .iter()
            .position(|row| row.id == id)
            .ok_or(crate::session::SessionGone)?;
        let row = &rows[index];
        anyhow::ensure!(
            consent.matches(row),
            crate::session::LifecycleReservationError::Superseded
        );
        anyhow::ensure!(
            !row.has_fresh_lifecycle_reservation(Timestamp::now()),
            crate::session::LifecycleReservationError::Superseded
        );
        if row.failed_purge_forced() != Some(true) {
            return Ok(None);
        }
        Ok(Some(rows.remove(index)))
    })
}

/// Membership captured by a successful group-ungroup commit, before claiming purge.
pub(crate) struct PurgeSelection {
    pub profile: String,
    pub group_path: String,
    pub lifecycle_generation: u64,
}

impl PurgeSelection {
    fn matches_location(&self, row: &Instance, profile: &str) -> bool {
        self.profile == profile && self.group_path == row.group_path
    }
}

/// Owned purge transition. The durable reservation spans hooks, teardown, and
/// final commit. The lifecycle flock is deliberately released around hooks and
/// reacquired before any irreversible work.
pub(crate) struct PurgeTransaction<S: SessionStore + 'static> {
    store: Option<S>,
    request: Option<DeletionRequest>,
    selection: Option<PurgeSelection>,
    capture: Option<super::purge_owners::PurgeCapture>,
    generation: u64,
    lifecycle_lock: Option<StorageFlock>,
    active: bool,
    additional_protection: Option<CleanupProtection>,
}

/// A purge whose journal ownership and row removal are durable. Exclusion
/// is released while its captured producer retires, then reacquired for cleanup.
#[must_use = "committed purge sidecars must be finished"]
pub(crate) struct CommittedPurge<S: SessionStore> {
    store: S,
    request: DeletionRequest,
    owner: super::purge_owners::PurgeOwner,
    additional_protection: Option<CleanupProtection>,
    retirement_exclusion: Option<(StorageFlock, StorageFlock)>,
}

#[derive(Clone, Copy)]
enum CompletionGate {
    Proceed,
    AlreadyGone,
    KeptRestored,
    Superseded,
}

impl CompletionGate {
    fn for_row(
        stored: &mut Instance,
        selected: &Instance,
        generation: u64,
        selection: Option<&PurgeSelection>,
        profile: &str,
    ) -> Self {
        let gate = if crate::session::claim::purge_restored_row_must_be_kept(
            selected.is_trashed(),
            stored.is_trashed(),
        ) {
            Self::KeptRestored
        } else if stored.is_structured() != selected.is_structured()
            || (selected.is_trashed() && !stored.same_trash_lifecycle(selected))
            || !stored.lifecycle_reservation_is_owned(LifecycleOperation::Purge, generation)
            || selection.is_some_and(|selection| !selection.matches_location(stored, profile))
        {
            Self::Superseded
        } else {
            Self::Proceed
        };
        if !matches!(gate, Self::Proceed) {
            stored.release_lifecycle_reservation_if_owned(LifecycleOperation::Purge, generation);
        }
        gate
    }
}

impl PurgeTransaction<Storage> {
    pub fn reserve_unwatched(
        request: DeletionRequest,
    ) -> Result<std::result::Result<Self, Box<DeletionResult>>> {
        let profile = request.instance.source_profile.clone();
        anyhow::ensure!(
            !profile.is_empty(),
            "session has no source profile; refusing to use the default profile"
        );
        let storage = Storage::open_unwatched(&profile)?;
        Self::reserve(storage, request, None)
    }
}

impl<S: SessionStore + 'static> PurgeTransaction<S> {
    fn store(&self) -> &dyn SessionStore {
        self.store.as_ref().expect("active purge owns its backend")
    }

    fn request(&self) -> &DeletionRequest {
        self.request
            .as_ref()
            .expect("active purge owns its request")
    }

    pub(crate) fn instance(&self) -> &Instance {
        &self.request().instance
    }

    fn adopt_row(&mut self, mut row: Instance) {
        let request = self
            .request
            .as_mut()
            .expect("active purge owns its request");
        row.source_profile = std::mem::take(&mut request.instance.source_profile);
        request.instance = row;
    }

    pub(crate) fn reserve_selected_trash(
        backend: S,
        request: DeletionRequest,
        selection: Option<PurgeSelection>,
        consent: TrashPurgeConsent,
    ) -> Result<std::result::Result<Self, Box<DeletionResult>>> {
        Self::reserve_inner(backend, request, selection, None, Some(consent))
    }

    pub fn reserve(
        backend: S,
        request: DeletionRequest,
        selection: Option<PurgeSelection>,
    ) -> Result<std::result::Result<Self, Box<DeletionResult>>> {
        Self::reserve_inner(backend, request, selection, None, None)
    }

    /// Transfer only this creation's launch reservation into rollback ownership.
    pub(crate) fn reserve_failed_creation(
        backend: S,
        request: DeletionRequest,
        generation: u64,
    ) -> Result<std::result::Result<Self, Box<DeletionResult>>> {
        Self::reserve_inner(backend, request, None, Some(generation), None)
    }

    fn reserve_inner(
        backend: S,
        mut request: DeletionRequest,
        selection: Option<PurgeSelection>,
        creation_generation: Option<u64>,
        consent: Option<TrashPurgeConsent>,
    ) -> Result<std::result::Result<Self, Box<DeletionResult>>> {
        anyhow::ensure!(
            request.session_id == request.instance.id,
            "purge request identity does not match its selected row"
        );
        let store: &dyn SessionStore = &backend;
        let id = request.session_id.clone();
        let was_trashed = request.instance.is_trashed();
        let mut lifecycle_changed = false;
        let lifecycle_lock = store
            .storage()
            .acquire_instance_lifecycle_lock(&id)
            .context("failed to acquire instance purge lock")?;
        let now = Timestamp::now();
        let mut reserved = None;
        let mut rejected = None;
        let mut busy_holder = None;
        store.update(|instances, _groups| {
            if let Some(stored) = instances.iter().find(|instance| instance.id == id) {
                if let Some(consent) = &consent {
                    if !consent.matches(stored) {
                        rejected = Some((
                            DeletionDisposition::KeptRestored,
                            "Selected trash lifecycle changed before purge".into(),
                            Some(stored.clone()),
                        ));
                        return Ok(());
                    }
                    if consent.force_failed && stored.failed_purge_forced().is_some() {
                        request.force_delete = true;
                    }
                }
                if stored.is_structured() != request.instance.is_structured()
                    || selection.as_ref().is_some_and(|selection| {
                        !selection.matches_location(stored, store.storage().profile())
                            || selection.lifecycle_generation != stored.lifecycle_generation
                    })
                    || creation_generation
                        .is_some_and(|generation| !stored.creation_rollback_is_owned(generation))
                    || creation_generation.is_some_and(|_| {
                        stored.project_path != request.instance.project_path
                            || stored
                                .worktree_info
                                .as_ref()
                                .is_some_and(|stored_worktree| {
                                    request.instance.worktree_info.as_ref().is_none_or(|built| {
                                        stored_worktree.branch != built.branch
                                            || stored_worktree.main_repo_path
                                                != built.main_repo_path
                                    })
                                })
                            || stored.workspace_info.is_some()
                                != request.instance.workspace_info.is_some()
                            || stored.workspace_info.as_ref().is_some_and(|workspace| {
                                request
                                    .instance
                                    .workspace_info
                                    .as_ref()
                                    .is_none_or(|built| {
                                        workspace.workspace_dir != built.workspace_dir
                                            || workspace.repos.len() != built.repos.len()
                                            || workspace.repos.iter().zip(&built.repos).any(
                                                |(stored, built)| {
                                                    stored.worktree_path != built.worktree_path
                                                        || stored.main_repo_path
                                                            != built.main_repo_path
                                                        || stored.branch != built.branch
                                                },
                                            )
                                    })
                            })
                    })
                {
                    rejected = Some((
                        DeletionDisposition::Superseded,
                        "Session selection changed before purge".to_owned(),
                        Some(stored.clone()),
                    ));
                    return Ok(());
                }
            }
            if let Some(generation) = creation_generation {
                if let Some(stored) = instances.iter_mut().find(|instance| instance.id == id) {
                    stored.release_lifecycle_reservation_if_owned(
                        LifecycleOperation::Launch,
                        generation,
                    );
                }
            }
            let decision =
                crate::session::claim::decide_purge_claim(instances, &id, was_trashed, now)?;
            let generation = match decision {
                crate::session::claim::PurgeClaimDecision::Claimed(generation) => generation,
                crate::session::claim::PurgeClaimDecision::Restored => {
                    let retained = instances.iter().find(|instance| instance.id == id).cloned();
                    rejected = Some((
                        DeletionDisposition::KeptRestored,
                        "Session is being restored, so it was not purged".to_string(),
                        retained,
                    ));
                    return Ok(());
                }
                crate::session::claim::PurgeClaimDecision::Busy(holder) => {
                    busy_holder = Some(holder);
                    let retained = instances.iter().find(|instance| instance.id == id).cloned();
                    rejected = Some((
                        DeletionDisposition::Busy,
                        format!(
                            "Session {}",
                            super::instance::lifecycle_in_progress_reason(holder)
                        ),
                        retained,
                    ));
                    return Ok(());
                }
                crate::session::claim::PurgeClaimDecision::AlreadyGone => {
                    rejected = Some((
                        DeletionDisposition::AlreadyGone,
                        "Session was already removed by another process".to_string(),
                        None,
                    ));
                    return Ok(());
                }
            };
            let stored = instances
                .iter_mut()
                .find(|instance| instance.id == id)
                .expect("reserved purge row must still exist");
            lifecycle_changed = was_trashed && !stored.same_trash_lifecycle(&request.instance);
            stored.failed_purge = None;
            stored.status = crate::session::Status::Deleting;
            let mut snapshot = stored.clone();
            snapshot.source_profile = store.storage().profile().to_string();
            reserved = Some((generation, snapshot));
            Ok(())
        })?;

        if let Some((disposition, message, retained_instance)) = rejected {
            let mut result = DeletionResult::rejected(id, disposition, message, retained_instance);
            result.busy_holder = busy_holder;
            return Ok(Err(Box::new(result)));
        }
        let (generation, snapshot) =
            reserved.ok_or_else(|| anyhow::anyhow!("purge reservation produced no outcome"))?;
        if creation_generation.is_some() {
            request.instance.lifecycle_generation = snapshot.lifecycle_generation;
            request.instance.status = snapshot.status;
            request.instance.lifecycle_reservation = snapshot.lifecycle_reservation.clone();
            request.instance.source_profile = snapshot.source_profile;
        } else {
            request.instance = snapshot;
        }
        // Force consent belongs to the selected trash lifecycle.
        if lifecycle_changed {
            request.force_delete = false;
        }
        let mut transaction = Self {
            store: Some(backend),
            request: Some(request),
            selection,
            capture: None,
            generation,
            lifecycle_lock: Some(lifecycle_lock),
            active: true,
            additional_protection: None,
        };
        transaction.capture = Some(super::purge_owners::PurgeCapture::new(
            &transaction.request().instance,
        )?);
        Ok(Ok(transaction))
    }
    /// Resolve defaults after reservation from the complete authoritative snapshot.
    pub(crate) fn resolve_cleanup_defaults(mut self) -> Result<Self> {
        let config = self.effective_cleanup_config()?;
        let instance = &self.request().instance;
        let managed = instance.has_managed_worktree_or_workspace();
        let sandboxed = instance
            .sandbox_info
            .as_ref()
            .is_some_and(|sandbox| sandbox.enabled);
        let request = self.request.as_mut().expect("active purge request");
        request.delete_worktree = config.worktree.auto_cleanup && managed;
        request.delete_branch = request.delete_worktree && config.worktree.delete_branch_on_cleanup;
        request.delete_sandbox = config.sandbox.auto_cleanup && sandboxed;
        // force_delete and keep_scratch are explicit request policy, not config defaults.
        Ok(self)
    }

    /// Resolve cleanup from the reserved row's effective config, honoring the caller's explicit intent.
    pub(crate) fn resolve_cleanup_intent(mut self, intent: &CleanupIntent) -> Result<Self> {
        let config = self.effective_cleanup_config()?;
        let instance = &self.request().instance;
        let managed = instance.has_managed_worktree_or_workspace();
        let sandboxed = instance
            .sandbox_info
            .as_ref()
            .is_some_and(|sandbox| sandbox.enabled);
        let (delete_worktree, delete_branch, delete_sandbox) =
            resolve_cleanup(intent, &config, managed, sandboxed);
        let request = self.request.as_mut().expect("active purge request");
        request.delete_worktree = delete_worktree;
        request.delete_branch = delete_branch;
        request.delete_sandbox = delete_sandbox;
        Ok(self)
    }

    fn effective_cleanup_config(&self) -> Result<crate::session::config::Config> {
        let instance = &self.request().instance;
        let config = self.store().configuration(Some(&instance.source_profile))?;
        let mut config = match repo_config::load_repo_config(
            &repo_config::repo_config_source_path(instance.repo_config_path()),
        )? {
            Some(repo) => repo_config::merge_repo_config(config, &repo),
            None => config,
        };
        crate::session::config::profile_config::apply_cityhall_overrides(&mut config);
        Ok(config)
    }

    pub(crate) fn with_additional_protection(mut self, protection: CleanupProtection) -> Self {
        self.additional_protection = Some(protection);
        self
    }

    /// Run best-effort hooks without a lifecycle or storage flock held.
    pub fn run_hooks(self) -> Result<Self> {
        let config = self
            .store()
            .configuration(Some(self.store().storage().profile()))?;
        Ok(self.run_hooks_with(|instance, detach| run_destroy_hooks(instance, detach, &config)))
    }

    fn run_hooks_with<F>(mut self, run_hooks: F) -> Self
    where
        F: FnOnce(&Instance, bool),
    {
        self.lifecycle_lock = None;
        run_hooks(&self.request().instance, self.request().detach_hooks);
        self
    }

    fn reacquire_cleanup_locks(&mut self) -> Result<StorageFlock> {
        self.lifecycle_lock = None;
        let identity = super::acquire_session_identity_lock()?;
        self.lifecycle_lock = Some(
            self.store()
                .storage()
                .acquire_instance_lifecycle_lock(&self.request().session_id)
                .context("failed to reacquire instance purge lock")?,
        );
        Ok(identity)
    }

    fn release_reservation(&mut self, errors: &[String]) -> Result<Option<Instance>> {
        let id = self.request().session_id.clone();
        let generation = self.generation;
        let mut retained = None;
        let forced = self.request().force_delete;
        self.store().update(|instances, _groups| {
            if let Some(stored) = instances.iter_mut().find(|instance| instance.id == id) {
                if stored.finish_lifecycle_status(
                    LifecycleOperation::Purge,
                    generation,
                    super::Status::Error,
                ) {
                    stored.last_error.set(errors.join("; "));
                    if !errors.is_empty() && stored.same_trash_lifecycle(&self.request().instance) {
                        stored.record_failed_purge(forced);
                    }
                }
                retained = Some(stored.clone());
            }
            Ok(())
        })?;
        self.active = false;
        Ok(retained)
    }

    fn gate(&mut self) -> Result<(CompletionGate, Option<Instance>)> {
        let id = self.request().session_id.clone();
        let generation = self.generation;
        let mut outcome = None;
        self.store().update(|instances, _groups| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == id) else {
                outcome = Some((CompletionGate::AlreadyGone, None));
                return Ok(());
            };
            let gate = CompletionGate::for_row(
                stored,
                &self.request().instance,
                generation,
                self.selection.as_ref(),
                self.store().storage().profile(),
            );

            outcome = Some((gate, Some(stored.clone())));
            Ok(())
        })?;
        let outcome = outcome.ok_or_else(|| anyhow::anyhow!("purge gate produced no outcome"))?;
        if !matches!(outcome.0, CompletionGate::Proceed) {
            self.active = false;
        }
        Ok(outcome)
    }

    fn result_for_gate(
        &self,
        gate: CompletionGate,
        retained_instance: Option<Instance>,
    ) -> DeletionResult {
        let (disposition, message) = match gate {
            CompletionGate::AlreadyGone => (
                DeletionDisposition::AlreadyGone,
                "Session was already removed by another process",
            ),
            CompletionGate::KeptRestored => (
                DeletionDisposition::KeptRestored,
                "Session was restored before teardown, so it was not purged",
            ),
            CompletionGate::Superseded => (
                DeletionDisposition::Superseded,
                "Session changed while purge was pending, so it was retained",
            ),
            CompletionGate::Proceed => unreachable!("proceed is not a terminal result"),
        };
        DeletionResult::rejected(
            self.request().session_id.clone(),
            disposition,
            message,
            retained_instance,
        )
    }

    /// Persist ownership and remove the row before irreversible sidecar cleanup.
    pub fn begin_irreversible(
        mut self,
        retirement: Option<&crate::acp::supervisor::RetirementTarget>,
    ) -> std::result::Result<CommittedPurge<S>, Box<DeletionResult>> {
        let _identity = match self.reacquire_cleanup_locks() {
            Ok(identity) => identity,
            Err(error) => {
                return Err(Box::new(DeletionResult::rejected(
                    self.request().session_id.clone(),
                    DeletionDisposition::Failed,
                    format!("Failed to resume reserved session purge: {error}"),
                    None,
                )));
            }
        };
        let id = self.request().session_id.clone();
        let generation = self.generation;
        let mut commit = None;
        let mut owner = None;
        let mut capture = self.capture.take();
        let durable_request = self.request().clone();
        let durable_additional_protection = self.additional_protection.clone();
        let commit_result = self.store().update(|instances, _groups| {
            let Some(index) = instances.iter().position(|instance| instance.id == id) else {
                commit = Some((CompletionGate::AlreadyGone, None));
                return Ok(());
            };
            let gate = CompletionGate::for_row(
                &mut instances[index],
                &self.request().instance,
                generation,
                self.selection.as_ref(),
                self.store().storage().profile(),
            );
            if matches!(gate, CompletionGate::Proceed) {
                if let Some(retirement) = retirement {
                    capture
                        .as_mut()
                        .expect("reserved purge has captured ownership")
                        .bind_retirement(retirement)?;
                }
                owner = Some(super::purge_owners::PurgeOwner::record_plan(
                    self.store().storage(),
                    &instances[index],
                    generation,
                    Some(&durable_request),
                    durable_additional_protection.as_ref(),
                    capture
                        .take()
                        .expect("reserved purge has captured ownership"),
                )?);
                crate::session::forget_before_start_resolution(&instances[index].id);
                commit = Some((CompletionGate::Proceed, Some(instances.remove(index))));
            } else {
                commit = Some((gate, Some(instances[index].clone())));
            }
            Ok(())
        });
        if let Err(error) = commit_result {
            // Retain cleanup ownership unless disk proves the row survived.
            let row_still_present = match self.store().load() {
                Ok(rows) => rows.iter().any(|row| row.id == id),
                Err(read_error) => {
                    tracing::error!(
                        target: "session.deletion",
                        session = %id,
                        "could not read sessions.json after a failed purge commit: {read_error}"
                    );
                    false
                }
            };
            let mut message = format!("Failed to commit irreversible session purge: {error}");
            let retained = if row_still_present {
                if let Some(owner) = owner {
                    if let Err(release) = owner.release() {
                        tracing::error!(
                            target: "session.deletion",
                            session = %id,
                            "failed to release the purge owner for an uncommitted purge: {release}"
                        );
                    }
                }
                match self.release_reservation(std::slice::from_ref(&message)) {
                    Ok(retained) => retained,
                    Err(release) => {
                        message =
                            format!("{message}; Failed to release purge reservation: {release}");
                        None
                    }
                }
            } else {
                tracing::warn!(
                    target: "session.deletion",
                    session = %id,
                    "purge commit failed after row removal; retaining cleanup owner"
                );
                None
            };
            return Err(Box::new(DeletionResult::rejected(
                id,
                DeletionDisposition::Failed,
                message,
                retained,
            )));
        }

        let Some((gate, row)) = commit else {
            return Err(Box::new(DeletionResult::rejected(
                id,
                DeletionDisposition::Failed,
                "Irreversible purge commit produced no outcome",
                None,
            )));
        };
        self.active = false;
        if !matches!(gate, CompletionGate::Proceed) {
            return Err(Box::new(self.result_for_gate(gate, row)));
        }
        self.adopt_row(row.expect("committed purge owns the removed row"));
        drop(self.lifecycle_lock.take());
        drop(_identity);
        Ok(CommittedPurge {
            owner: owner.expect("committed purge has durable ownership"),
            store: self.store.take().expect("committed purge owns its backend"),
            request: self
                .request
                .take()
                .expect("committed purge owns its request"),
            additional_protection: self.additional_protection.take(),
            retirement_exclusion: None,
        })
    }

    /// Verify the token under identity and lifecycle exclusion through commit.
    fn complete_inner(
        mut self,
        after_teardown: impl FnOnce(&Instance, &dyn SessionStore) -> std::result::Result<(), String>,
    ) -> DeletionResult {
        let _identity = match self.reacquire_cleanup_locks() {
            Ok(identity) => identity,
            Err(error) => {
                return DeletionResult::rejected(
                    self.request().session_id.clone(),
                    DeletionDisposition::Failed,
                    format!("Failed to resume reserved session purge: {error}"),
                    None,
                );
            }
        };
        let id = self.request().session_id.clone();
        let (gate, retained) = match self.gate() {
            Ok(outcome) => outcome,
            Err(error) => {
                return DeletionResult::rejected(
                    id,
                    DeletionDisposition::Failed,
                    format!("Failed to verify purge reservation: {error}"),
                    None,
                );
            }
        };
        if !matches!(gate, CompletionGate::Proceed) {
            return self.result_for_gate(gate, retained);
        }
        self.adopt_row(retained.expect("accepted purge owns the validated row"));
        let capture = self
            .capture
            .as_ref()
            .expect("reserved purge has captured ownership");
        let retirement = if !self.request().instance.is_structured() {
            capture
                .retire_terminal_scopes()
                .and_then(|()| capture.ensure_captured_runner_stopped())
        } else {
            capture.ensure_captured_runner_stopped()
        };
        if let Err(error) = retirement {
            let error = error.to_string();
            let retained = self
                .release_reservation(std::slice::from_ref(&error))
                .ok()
                .flatten();
            return DeletionResult::rejected(id, DeletionDisposition::Failed, error, retained);
        }
        let mut result = perform_deletion_teardown_lifecycle_locked(
            self.request(),
            self.store(),
            None,
            self.additional_protection.as_ref(),
        );
        if !result.success {
            result.retained_instance = self.release_reservation(&result.errors).ok().flatten();
            result.disposition = DeletionDisposition::Failed;
            return result;
        }

        if let Err(error) = after_teardown(&self.request().instance, self.store()) {
            result.success = false;
            result.errors.push(error);
            result.retained_instance = self.release_reservation(&result.errors).ok().flatten();
            result.disposition = DeletionDisposition::Failed;
            return result;
        }

        let generation = self.generation;
        let mut commit = None;
        let commit_result = self.store().update(|instances, _groups| {
            let Some(index) = instances.iter().position(|instance| instance.id == id) else {
                commit = Some((CompletionGate::AlreadyGone, None));
                return Ok(());
            };
            let gate = CompletionGate::for_row(
                &mut instances[index],
                &self.request().instance,
                generation,
                self.selection.as_ref(),
                self.store().storage().profile(),
            );
            if matches!(gate, CompletionGate::Proceed) {
                crate::session::forget_before_start_resolution(&instances[index].id);
                instances.remove(index);
                commit = Some((CompletionGate::Proceed, None));
            } else {
                commit = Some((gate, Some(instances[index].clone())));
            }
            Ok(())
        });
        self.lifecycle_lock = None;
        match commit_result {
            Err(error) => {
                result.success = false;
                result.disposition = DeletionDisposition::Failed;
                result.errors.push(format!(
                    "Session teardown completed, but sessions.json could not be updated: {error}"
                ));
                result
            }
            Ok(()) => {
                self.active = false;
                match commit {
                    Some((CompletionGate::Proceed, _)) => {
                        result.disposition = DeletionDisposition::Removed;
                        result
                    }
                    Some((gate, retained)) => {
                        let mut gated = self.result_for_gate(gate, retained);
                        gated.teardown_started = true;
                        gated.messages = result.messages;
                        gated.errors.extend(result.errors);
                        gated
                    }
                    None => DeletionResult::rejected(
                        id,
                        DeletionDisposition::Failed,
                        "Purge commit produced no outcome",
                        None,
                    ),
                }
            }
        }
    }
    pub fn complete(self) -> DeletionResult {
        self.complete_inner(|_, _| Ok(()))
    }

    pub(crate) fn complete_creation_rollback<'a>(
        self,
        created: impl IntoIterator<Item = &'a super::builder::CreatedWorktree>,
    ) -> DeletionResult {
        let mut branches = created
            .into_iter()
            .filter(|worktree| !worktree.checkout_created && worktree.owned_branch.is_some())
            .peekable();
        if branches.peek().is_none() {
            return self.complete();
        }
        self.complete_inner(|instance, store| {
            (|| -> Result<()> {
                let live = store.storage().cleanup_protection(instance)?;
                let pending = super::purge_owners::protection(store.storage(), None)?;
                for worktree in branches {
                    super::builder::cleanup_unchecked_out_branch(
                        worktree,
                        std::iter::once(&live).chain(pending.iter()),
                    )?;
                }
                Ok(())
            })()
            .map_err(|error| format!("Creation branch rollback failed: {error:#}"))
        })
    }
}

impl<S: SessionStore> CommittedPurge<S> {
    /// The callback owns native bookkeeping cleanup only after physical exit and authority checks.
    pub(crate) fn finish(mut self, cleanup: impl FnOnce(&str, &S) -> Result<()>) -> DeletionResult {
        self.release_retirement_exclusion();
        let exclusion = (|| -> Result<_> {
            let identity = super::acquire_session_identity_lock()?;
            let lifecycle = self
                .store
                .storage()
                .acquire_instance_lifecycle_lock(&self.request.session_id)?;
            self.store.check_available()?;
            self.owner.ensure_current(&self.store)?;
            anyhow::ensure!(
                !self
                    .store
                    .load()?
                    .iter()
                    .any(|row| row.id == self.request.session_id),
                "session identity was reused after committed removal"
            );
            Ok((lifecycle, identity))
        })();
        let _exclusion = match exclusion {
            Ok(exclusion) => exclusion,
            Err(error) => {
                return DeletionResult::rejected(
                    self.request.session_id,
                    DeletionDisposition::Removed,
                    format!("Session removed, but cleanup authority is unavailable: {error}"),
                    None,
                );
            }
        };
        self.finish_with_exclusion(cleanup)
    }

    fn finish_with_exclusion(self, cleanup: impl FnOnce(&str, &S) -> Result<()>) -> DeletionResult {
        if let Err(error) = self.owner.ensure_captured_runner_stopped() {
            return DeletionResult::rejected(
                self.request.session_id,
                DeletionDisposition::Removed,
                error.to_string(),
                None,
            );
        }
        if let Err(error) = cleanup(&self.request.session_id, &self.store) {
            return DeletionResult::rejected(
                self.request.session_id,
                DeletionDisposition::Removed,
                format!("Session removed, but structured projection cleanup is unproven: {error}"),
                None,
            );
        }
        let mut result = perform_deletion_teardown_lifecycle_locked(
            &self.request,
            &self.store,
            Some(self.owner.token()),
            self.additional_protection.as_ref(),
        );
        result.disposition = DeletionDisposition::Removed;
        if result.success {
            if let Err(error) = self.owner.release() {
                result.success = false;
                result.errors.push(format!(
                    "Resources cleaned, but purge ownership release failed: {error}"
                ));
            }
        }
        result
    }

    /// Recovery retains its short preparation fence until the caller freezes its retirement target.
    pub(crate) fn release_retirement_exclusion(&mut self) {
        drop(self.retirement_exclusion.take());
    }

    /// Freeze recovery retirement while its absent-row and owner preparation fence still holds.
    pub(crate) fn capture_retirement_target(
        &mut self,
        capture: impl FnOnce(&str) -> Result<crate::acp::supervisor::RetirementTarget>,
    ) -> Result<crate::acp::supervisor::RetirementTarget> {
        let mut target = capture(&self.request.session_id)?;
        self.owner.ensure_retirement_target(&mut target)?;
        self.release_retirement_exclusion();
        Ok(target)
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.request.session_id
    }

    pub(crate) fn is_structured(&self) -> bool {
        self.request.instance.is_structured()
    }

    pub(crate) fn ensure_retirement_target(
        &self,
        target: &mut crate::acp::supervisor::RetirementTarget,
    ) -> Result<()> {
        self.owner.ensure_retirement_target(target)
    }

    pub(crate) fn complete_retirement(
        &mut self,
        target: &crate::acp::supervisor::RetirementTarget,
    ) -> Result<()> {
        self.owner.complete_retirement(target)
    }

    /// Durable journal token of the owner backing this purge, so a caller can
    /// record that it already attempted this owner during a recovery pass.
    pub(crate) fn owner_token(&self) -> &str {
        self.owner.token()
    }
}

/// Rebuild the first committed owner whose row is absent and token unattempted.
/// Hold identity and lifecycle exclusion only through synchronous retirement target capture.
/// Both are released before retirement awaits; cleanup reacquires and revalidates them.
pub(crate) fn recover_committed_purge(
    attempted: &mut HashSet<String>,
) -> Result<Option<CommittedPurge<Storage>>> {
    for plan in super::purge_owners::recovery_plans()? {
        if attempted.contains(&plan.token) {
            continue;
        }
        let owner_token = plan.token.clone();
        let profile_name = plan.profile.clone();
        let request_plan = plan.request.clone();
        let additional_protection = plan.additional_protection.clone();
        let attempt: Result<CommittedPurge<Storage>> = (|| {
            let request = request_plan
                .as_ref()
                .context("legacy pending purge owner has no executable cleanup plan")?;
            let store = Storage::open_unwatched(&profile_name)?;
            let identity = super::acquire_session_identity_lock()?;
            let lifecycle = store.acquire_instance_lifecycle_lock(&request.session_id)?;
            anyhow::ensure!(
                !store.load()?.iter().any(|row| row.id == request.session_id),
                "session identity was reused before pending purge recovery"
            );
            // A visible absent row may follow a rename whose directory sync failed.
            // Recovery cannot authorize teardown until this exact binding is durable.
            store.confirm_sessions_directory_durable()?;
            let owner = super::purge_owners::PurgeOwner::recover(&store, &owner_token)?;
            let profile = store.profile().to_owned();
            let mut request = request_plan
                .clone()
                .context("legacy pending purge owner has no executable cleanup plan")?;
            request.instance.source_profile = profile;
            Ok(CommittedPurge {
                store,
                request,
                owner,
                additional_protection,
                retirement_exclusion: Some((lifecycle, identity)),
            })
        })();
        match attempt {
            Ok(committed) => return Ok(Some(committed)),
            Err(error) => match super::purge_owners::release_uncommitted(&plan) {
                Ok(true) => {
                    tracing::info!(
                        target: "session.purge_recovery",
                        owner_token = %owner_token,
                        %error,
                        "dropping an uncommitted purge plan; its row never left the registry"
                    );
                }
                Ok(false) => {
                    attempted.insert(owner_token.clone());
                    tracing::warn!(
                        target: "session.purge_recovery",
                        owner_token = %owner_token,
                        %error,
                        "pending purge owner is not currently recoverable; trying the next owner"
                    );
                }
                Err(release_error) => {
                    attempted.insert(owner_token.clone());
                    tracing::warn!(
                        target: "session.purge_recovery",
                        owner_token = %owner_token,
                        %error,
                        %release_error,
                        "pending purge owner is not currently recoverable; trying the next owner"
                    );
                }
            },
        }
    }
    Ok(None)
}

impl<S: SessionStore + 'static> Drop for PurgeTransaction<S> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let (Some(store), Some(request)) = (self.store.take(), self.request.take()) {
            store.defer_lifecycle_release(
                request.session_id,
                LifecycleOperation::Purge,
                self.generation,
                self.lifecycle_lock.take(),
            );
        }
    }
}

pub fn execute_deletion(request: DeletionRequest) -> DeletionResult {
    let id = request.session_id.clone();
    let recent_entry = crate::session::recent_project_entry_for(&request.instance);
    let result =
        match PurgeTransaction::reserve_unwatched(request).and_then(|reservation| match reservation
        {
            Ok(transaction) => Ok(transaction.run_hooks()?.complete()),
            Err(result) => Ok(*result),
        }) {
            Ok(result) => result,
            Err(error) => DeletionResult::rejected(
                id,
                DeletionDisposition::Failed,
                format!("Could not prepare session deletion: {error}"),
                None,
            ),
        };
    if result.disposition == DeletionDisposition::Removed {
        if let Some(entry) = recent_entry {
            if let Err(error) = crate::session::record_recent_project(entry) {
                tracing::warn!(
                    target: "session.delete",
                    "recording recent project after delete failed: {error}"
                );
            }
        }
    }
    result
}

/// Whether `workspace_dir` has the workspace layout AoE creates and may
/// therefore be removed once empty.
///
/// The workspace stage ends in a non-recursive removal of a path read from the
/// session record. The shape check remains a defense against future writers
/// setting `workspace_dir` to a session's own checkout, but it does not claim
/// to prove ownership by itself.
///
/// There must be at least one repo, and every repo's worktree must be a strict
/// descendant of `workspace_dir`. A `workspace_dir` that is one of the
/// worktrees, or that holds none of them, was not laid out by the workspace
/// builder. The final `remove_dir` succeeds only after the managed worktrees
/// have been removed and the directory is empty, so a corrupt ancestor path
/// cannot recursively remove unrelated user data.
fn workspace_dir_is_aoe_owned(ws_info: &crate::session::WorkspaceInfo) -> bool {
    let ws_path = Path::new(&ws_info.workspace_dir);
    if ws_info.repos.is_empty() {
        return false;
    }
    ws_info.repos.iter().all(|repo| {
        let worktree = Path::new(&repo.worktree_path);
        worktree != ws_path && worktree.starts_with(ws_path)
    })
}

/// Whether `branch` is one of the branches git states is `main_repo`'s default,
/// so its worktree must be preserved (#3215).
///
/// A repo aoe cannot open is a repo git cannot remove a worktree from either,
/// so a failure here is not treated as protection: the removal stage surfaces
/// its own error exactly as it did before this guard existed.
fn is_protected_default_branch(main_repo: &Path, branch: &str) -> bool {
    GitWorktree::new(main_repo.to_path_buf())
        .and_then(|git| git.protected_default_branch_names())
        .is_ok_and(|names| names.contains(branch))
}

/// Finish runtime cleanup after the session row is durably absent.
pub(crate) fn cleanup_abandoned_session(instance: Instance) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        instance.kill_all_tmux_sessions_without_lifecycle_row()
    })) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(target: "session.delete", session_id = %instance.id, %error, "abandoned purge tmux teardown failed")
        }
        Err(panic) => {
            tracing::error!(target: "session.delete", session_id = %instance.id, ?panic, "abandoned purge tmux teardown panicked")
        }
    }
    if instance
        .sandbox_info
        .as_ref()
        .is_some_and(|sandbox| sandbox.enabled)
    {
        let container = DockerContainer::from_session_id(&instance.id);
        if let crate::containers::Teardown::Failed(error) = container.teardown(&instance.id) {
            tracing::warn!(target: "session.delete", session_id = %instance.id, %error,
                "abandoned purge container teardown failed");
        }
    }
}

/// Every path a session outside `except_ids` works in or will restore to.
fn other_sessions_paths(instances: &[Instance], except_ids: &[&str]) -> Vec<PathBuf> {
    instances
        .iter()
        .filter(|instance| !except_ids.contains(&instance.id.as_str()))
        .flat_map(|instance| {
            std::iter::once(instance.project_path.as_str())
                .chain(instance.pre_trash_project_path.as_deref())
                .chain(
                    instance
                        .all_repos()
                        .iter()
                        .map(|r| r.worktree_path.as_str()),
                )
                .map(PathBuf::from)
        })
        .collect()
}

/// The paths sessions outside a deletion use, across every profile.
pub(crate) enum PathsInUse {
    Known(Vec<PathBuf>),
    /// Some store could not be read, so every path must be assumed in use.
    Unknown(String),
}

impl PathsInUse {
    pub(crate) fn covers(&self, root: &Path) -> bool {
        match self {
            Self::Known(paths) => {
                let canonical_root = canonicalize_or_raw(root);
                paths.iter().any(|path| {
                    path.starts_with(root) || canonicalize_or_raw(path).starts_with(&canonical_root)
                })
            }
            Self::Unknown(_) => true,
        }
    }

    pub(crate) fn contains_exact_path(&self, target: &Path) -> bool {
        match self {
            Self::Known(paths) => paths.iter().any(|path| path == target),
            Self::Unknown(_) => true,
        }
    }

    fn reason(&self) -> String {
        match self {
            Self::Known(_) => "another session still uses it".to_string(),
            Self::Unknown(reason) => format!("other sessions could not be checked ({reason})"),
        }
    }
}

fn all_profile_storages() -> std::result::Result<(Vec<String>, Vec<Storage>), String> {
    let profiles =
        crate::session::list_profiles().map_err(|error| format!("listing profiles: {error}"))?;
    let storages = profiles
        .iter()
        .map(|profile| {
            Storage::open_unwatched(profile)
                .map_err(|error| format!("opening profile '{profile}': {error}"))
        })
        .collect::<std::result::Result<_, _>>()?;
    Ok((profiles, storages))
}

fn scan_paths_in_use(storages: &[Storage], except_ids: &[&str]) -> PathsInUse {
    let mut paths = Vec::new();
    for storage in storages {
        match storage.load_instances_complete() {
            Ok(instances) => paths.extend(other_sessions_paths(&instances, except_ids)),
            Err(error) => {
                return PathsInUse::Unknown(format!(
                    "reading profile '{}': {error}",
                    storage.profile()
                ))
            }
        }
    }
    PathsInUse::Known(paths)
}

/// Unlocked snapshot of [`PathsInUse`], for a preflight that the teardown re-checks under lock.
pub(crate) fn paths_in_use_except(except_ids: &[&str]) -> PathsInUse {
    match all_profile_storages() {
        Ok((_, storages)) => scan_paths_in_use(&storages, except_ids),
        Err(reason) => PathsInUse::Unknown(reason),
    }
}

#[cfg(test)]
thread_local! {
    static AFTER_PATHS_IN_USE_SCAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_DEFERRED_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_MOVE_ASIDE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static FAIL_HIDE_FOR_PURGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_MOVE_AFTER_MOVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with the paths other sessions use while every profile's storage lock is held, so no
/// session can adopt a path between the check and whatever `f` removes.
fn with_paths_in_use_locked<R>(except_id: &str, f: impl FnOnce(&PathsInUse) -> R) -> R {
    let (profiles, storages) = match all_profile_storages() {
        Ok(found) => found,
        Err(reason) => return f(&PathsInUse::Unknown(reason)),
    };
    let mut f = Some(f);
    let locked = crate::session::storage::with_storages_locked(&storages, || {
        let paths_in_use = match crate::session::list_profiles() {
            Ok(now)
                if now.len() == profiles.len()
                    && now.iter().all(|profile| profiles.contains(profile)) =>
            {
                scan_paths_in_use(&storages, &[except_id])
            }
            Ok(_) => {
                PathsInUse::Unknown("the profile catalog changed during the deletion".to_string())
            }
            Err(error) => PathsInUse::Unknown(format!("listing profiles: {error}")),
        };
        #[cfg(test)]
        if let Some(hook) = AFTER_PATHS_IN_USE_SCAN.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        f.take().expect("called once")(&paths_in_use)
    });
    match locked {
        Ok(result) => result,
        Err(error) => f.take().expect("called once")(&PathsInUse::Unknown(format!(
            "locking session stores: {error}"
        ))),
    }
}
#[cfg(test)]
pub fn perform_deletion(request: &DeletionRequest) -> DeletionResult {
    let config = crate::session::config::profile_config::resolve_config_or_warn(
        &request.instance.effective_profile(),
    );
    run_destroy_hooks(&request.instance, request.detach_hooks, &config);
    perform_deletion_core(
        request,
        false,
        |session_id| DockerContainer::from_session_id(session_id).teardown(session_id),
        &config,
        &[&CleanupProtection::default()],
    )
}

fn perform_deletion_teardown_lifecycle_locked(
    request: &DeletionRequest,
    store: &dyn SessionStore,
    except_owner: Option<&str>,
    additional_protection: Option<&CleanupProtection>,
) -> DeletionResult {
    let config = match store.configuration(Some(store.storage().profile())) {
        Ok(config) => config,
        Err(error) => {
            return DeletionResult::rejected(
                request.session_id.clone(),
                DeletionDisposition::Failed,
                format!("Purge configuration unavailable: {error}"),
                None,
            )
        }
    };
    let pending = match super::purge_owners::protection(store.storage(), except_owner) {
        Ok(pending) => pending,
        Err(error) => {
            return DeletionResult::rejected(
                request.session_id.clone(),
                DeletionDisposition::Failed,
                format!("Pending purge ownership unavailable: {error}"),
                None,
            )
        }
    };
    let live = match store.storage().cleanup_protection(&request.instance) {
        Ok(live) => live,
        Err(error) => {
            return DeletionResult::rejected(
                request.session_id.clone(),
                DeletionDisposition::Failed,
                format!("Resource ownership unavailable: {error}"),
                None,
            )
        }
    };
    let mut protections = Vec::with_capacity(pending.len() + 2);
    protections.push(&live);
    protections.extend(pending.iter());
    protections.extend(additional_protection);
    perform_deletion_core(
        request,
        true,
        |session_id| DockerContainer::from_session_id(session_id).teardown(session_id),
        &config,
        &protections,
    )
}

/// Core deletion routine, parameterized over how the sandbox container is torn
/// down so the container-removal contract can be exercised without a live
/// runtime.
///
/// NOTE: when the session is sandboxed and `delete_sandbox` is set, `teardown`
/// must be invoked unconditionally; it must not be gated behind a separate
/// existence probe, whose transient failure would skip removal and orphan a
/// live container.
#[cfg(test)]
fn perform_deletion_with(
    request: &DeletionRequest,
    teardown: impl FnOnce(&str) -> crate::containers::Teardown,
) -> DeletionResult {
    let config = crate::session::config::profile_config::resolve_config_or_warn(
        &request.instance.effective_profile(),
    );
    perform_deletion_core(
        request,
        false,
        teardown,
        &config,
        &[&CleanupProtection::default()],
    )
}

/// `lifecycle_locked` is the production path, which also keeps any worktree another session uses.
fn perform_deletion_core(
    request: &DeletionRequest,
    lifecycle_locked: bool,
    teardown: impl FnOnce(&str) -> crate::containers::Teardown,
    config: &crate::session::Config,
    protection: &[&CleanupProtection],
) -> DeletionResult {
    let mut errors = Vec::new();
    let mut messages = Vec::new();

    tracing::debug!(target: "session.delete",
        session_id = %request.session_id,
        title = %request.instance.title,
        delete_worktree = request.delete_worktree,
        delete_branch = request.delete_branch,
        delete_sandbox = request.delete_sandbox,
        force_delete = request.force_delete,
        worktree_branch = request.instance.worktree_info.as_ref().map(|w| w.branch.as_str()).unwrap_or("<none>"),
        worktree_managed = request.instance.worktree_info.as_ref().map(|w| w.managed_by_aoe).unwrap_or(false),
        worktree_main_repo = request.instance.worktree_info.as_ref().map(|w| w.main_repo_path.as_str()).unwrap_or("<none>"),
        workspace_repos = request.instance.workspace_info.as_ref().map(|w| w.repos.len()).unwrap_or(0),
        "perform_deletion: starting"
    );

    tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "tmux_kill", "perform_deletion: stage");
    let stopped = if lifecycle_locked {
        request.instance.kill_all_tmux_sessions_locked()
    } else {
        request
            .instance
            .kill_all_tmux_sessions_without_lifecycle_row()
    };
    if let Err(error) = stopped {
        return DeletionResult {
            session_id: request.session_id.clone(),
            success: false,
            messages,
            errors: vec![format!("Tmux teardown failed; resources retained: {error}")],
            disposition: DeletionDisposition::Failed,
            teardown_started: true,
            retained_instance: None,
            busy_holder: None,
        };
    }

    let is_sandboxed = request
        .instance
        .sandbox_info
        .as_ref()
        .is_some_and(|s| s.enabled);
    let repos: &[super::WorkspaceRepo] = if request
        .instance
        .workspace_info
        .as_ref()
        .is_some_and(|w| w.cleanup_on_delete)
    {
        request.instance.all_repos()
    } else {
        &[]
    };

    let removes_managed_worktree = request.delete_worktree
        && (request
            .instance
            .worktree_info
            .as_ref()
            .is_some_and(|wt| wt.managed_by_aoe)
            || request.instance.workspace_info.is_some());
    let stage = |paths_in_use: &PathsInUse| {
        stage_teardown_worktrees(
            request,
            repos,
            is_sandboxed,
            paths_in_use,
            protection,
            teardown,
            &mut errors,
            &mut messages,
        )
    };
    let (container_gone, deferred) = if lifecycle_locked && removes_managed_worktree {
        with_paths_in_use_locked(&request.session_id, stage)
    } else {
        stage(&PathsInUse::Known(Vec::new()))
    };
    if !container_gone
        && errors
            .iter()
            .any(|error| error.starts_with("Container:") || error.starts_with("Sandbox preclean:"))
    {
        return DeletionResult {
            session_id: request.session_id.clone(),
            success: false,
            teardown_started: true,
            messages,
            errors,
            disposition: DeletionDisposition::Failed,
            retained_instance: None,
            busy_holder: None,
        };
    }
    // The claim keeps cleanup off the moved checkout until its removal is decided.
    if let Some((moved, _claim)) = deferred {
        #[cfg(test)]
        if let Some(hook) = BEFORE_DEFERRED_REMOVAL.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        remove_moved_worktree(request, &moved, protection, &mut errors, &mut messages);
    }

    stage_cleanup_scratch(request, protection, &mut errors, &mut messages);
    if container_gone && errors.is_empty() {
        stage_remove_agent_stores(request, config, &mut messages);
    }
    crate::hooks::cleanup_hook_status_dir(&request.instance.id);

    DeletionResult {
        session_id: request.session_id.clone(),
        success: errors.is_empty(),
        teardown_started: true,
        messages,
        errors,
        disposition: DeletionDisposition::Failed,
        retained_instance: None,
        busy_holder: None,
    }
}

/// Container and worktree teardown, which destroys checkout contents and so must run inside the
/// same [`PathsInUse`] check that decides what to keep. Returns whether the container is gone and
/// any worktree moved aside for removal with its purge claim.
#[expect(
    clippy::too_many_arguments,
    reason = "teardown stages workspace paths, protection and runtime results under one lock"
)]
fn stage_teardown_worktrees(
    request: &DeletionRequest,
    repos: &[super::WorkspaceRepo],
    is_sandboxed: bool,
    paths_in_use: &PathsInUse,
    protection: &[&CleanupProtection],
    teardown: impl FnOnce(&str) -> crate::containers::Teardown,
    errors: &mut Vec<String>,
    messages: &mut Vec<String>,
) -> (bool, Option<(DeletionRequest, crate::git::PurgeClaim)>) {
    // A retry after an interrupted removal. A checkout another session adopted before it was
    // hidden is judged where it is; otherwise restore the path every guard below checks.
    let adopted = adopted_aside(request, paths_in_use);
    let request = match &adopted {
        Some(adopted) => adopted,
        None => {
            if let Err(error) = move_back_from_aside(request) {
                errors.push(format!(
                    "Worktree: could not recover moved-aside checkout: {error}"
                ));
                return (false, None);
            }
            request
        }
    };
    let preserved_worktree_paths = stage_collect_preserved_worktrees(
        request,
        repos,
        paths_in_use,
        protection,
        errors,
        messages,
    );
    let root_cleanup_allowed = preserved_worktree_paths.is_empty()
        && !protection
            .iter()
            .any(|owner| owner.references_path(Path::new(&request.instance.project_path)))
        && !request
            .instance
            .workspace_info
            .as_ref()
            .is_some_and(|workspace| {
                protection
                    .iter()
                    .any(|owner| owner.references_path(Path::new(&workspace.workspace_dir)))
            });

    let preclean = if request.delete_worktree
        && is_sandboxed
        && request.instance.has_managed_worktree_or_workspace()
        && root_cleanup_allowed
    {
        tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "sandbox_worktree_preclean", "perform_deletion: stage");
        Some(crate::git::cleanup::cleanup_sandbox_worktree(
            &request.instance,
        ))
    } else {
        None
    };
    let preclean_blocked = matches!(
        &preclean,
        Some(crate::git::cleanup::SandboxCleanup::Blocked(_))
    );
    let worktrees_removed_early = preclean_blocked && request.delete_sandbox;
    if worktrees_removed_early {
        // Keep the stopped container until host cleanup proves its worktree removable.
        stage_remove_worktrees_and_branches(
            request,
            repos,
            &preserved_worktree_paths,
            root_cleanup_allowed,
            protection,
            errors,
            messages,
        );
        if !errors.is_empty() {
            if let Some(crate::git::cleanup::SandboxCleanup::Blocked(reason)) = preclean {
                if !errors.contains(&reason) {
                    errors.push(reason);
                }
            }
            return (false, None);
        }
    }

    let mut container_gone = false;
    if request.delete_sandbox && is_sandboxed {
        tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "container_remove", "perform_deletion: stage");
        let outcome = teardown(&request.instance.id);
        let failed = matches!(&outcome, crate::containers::Teardown::Failed(_));
        container_gone = !failed;
        deletion_messages_for(outcome, messages, errors);
        if failed {
            return (false, None);
        }
    }

    if !worktrees_removed_early {
        if root_cleanup_allowed && !preclean_blocked {
            if let Some(moved) = move_worktree_aside(request, &preserved_worktree_paths) {
                return (container_gone, Some(moved));
            }
        }
        stage_remove_worktrees_and_branches(
            request,
            repos,
            &preserved_worktree_paths,
            root_cleanup_allowed,
            protection,
            errors,
            messages,
        );
        // A worktree marked before a failed move was removed where it was; unhide what survived.
        if let Some((from, _)) = aside_paths(request) {
            if from.exists() {
                unhide(request, &from);
            }
        }
    }
    if !errors.is_empty() {
        if let Some(crate::git::cleanup::SandboxCleanup::Blocked(reason)) = preclean {
            if !errors.contains(&reason) {
                errors.push(reason);
            }
        }
    }
    (container_gone, None)
}

/// The original and moved-aside paths of a single managed worktree.
fn aside_paths(request: &DeletionRequest) -> Option<(PathBuf, PathBuf)> {
    let wt_info = request.instance.worktree_info.as_ref()?;
    if !request.delete_worktree
        || !wt_info.managed_by_aoe
        || request.instance.workspace_info.is_some()
    {
        return None;
    }
    let from = PathBuf::from(&request.instance.project_path);
    let aside = from
        .parent()?
        .join(format!(".aoe-purge-{}", request.session_id));
    Some((from, aside))
}

fn main_repo_git(request: &DeletionRequest) -> crate::git::error::Result<GitWorktree> {
    let wt_info = request.instance.worktree_info.as_ref();
    GitWorktree::new(PathBuf::from(
        wt_info.map_or("", |wt| wt.main_repo_path.as_str()),
    ))
}

/// Moves the worktree out of reach so its slow removal can run after the store locks are released.
/// It is marked first, in the admin directory the move keeps, so the aside is never listed.
fn move_worktree_aside(
    request: &DeletionRequest,
    preserved_worktree_paths: &std::collections::HashSet<PathBuf>,
) -> Option<(DeletionRequest, crate::git::PurgeClaim)> {
    let (from, aside) = aside_paths(request)?;
    if preserved_worktree_paths.contains(&from) {
        return None;
    }
    let claim = mark_for_purge(request, &from)?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_MOVE_ASIDE.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    let moved = main_repo_git(request).and_then(|git| git.move_worktree(&from, &aside));
    #[cfg(test)]
    let moved =
        moved.and_then(
            |outcome| match FAIL_MOVE_AFTER_MOVING.with(|fail| fail.replace(false)) {
                true => Err(crate::git::error::GitError::WorktreeCommandFailed(
                    "injected".into(),
                )),
                false => Ok(outcome),
            },
        );
    if let Err(error) = moved {
        // A timed-out or partly failed move can still have moved the checkout.
        if from.exists() || !aside.exists() {
            tracing::warn!(target: "session.delete",
                session_id = %request.session_id,
                path = %from.display(),
                %error,
                "perform_deletion: could not move worktree aside; removing it under the store locks"
            );
            return None;
        }
    }
    let mut moved = request.clone();
    moved.instance.project_path = aside.to_string_lossy().into_owned();
    Some((moved, claim))
}

fn adopted_aside(request: &DeletionRequest, paths_in_use: &PathsInUse) -> Option<DeletionRequest> {
    let (from, aside) = aside_paths(request)?;
    if from.exists() || !aside.exists() || !paths_in_use.covers(&aside) {
        return None;
    }
    // A kept checkout must not stay hidden, or later purges and reaping would treat it as theirs.
    if let Err(error) = GitWorktree::unmark_purging(&aside) {
        tracing::warn!(target: "session.delete",
            session_id = %request.session_id,
            %error,
            "perform_deletion: could not unhide an adopted worktree"
        );
    }
    let mut adopted = request.clone();
    adopted.instance.project_path = aside.to_string_lossy().into_owned();
    Some(adopted)
}

/// Removes a moved-aside worktree, moving it back on failure since the retained row still records
/// the original path.
fn remove_moved_worktree(
    request: &DeletionRequest,
    moved: &DeletionRequest,
    protection: &[&CleanupProtection],
    errors: &mut Vec<String>,
    messages: &mut Vec<String>,
) {
    let errors_before = errors.len();
    stage_remove_worktrees_and_branches(
        moved,
        &[],
        &std::collections::HashSet::new(),
        true,
        protection,
        errors,
        messages,
    );
    if errors.len() > errors_before {
        if let Err(error) = move_back_from_aside(request) {
            errors.push(format!(
                "Worktree: could not move the checkout back after a failed removal: {error}"
            ));
        }
    }
}

fn unhide(request: &DeletionRequest, path: &Path) {
    if let Err(error) = GitWorktree::unmark_purging(path) {
        tracing::warn!(target: "session.delete",
            session_id = %request.session_id,
            path = %path.display(),
            %error,
            "perform_deletion: could not unhide the surviving worktree"
        );
    }
}

fn mark_for_purge(request: &DeletionRequest, path: &Path) -> Option<crate::git::PurgeClaim> {
    #[cfg(test)]
    if FAIL_HIDE_FOR_PURGE.with(|fail| fail.replace(false)) {
        return None;
    }
    let marked = GitWorktree::mark_purging(path);
    if let Err(error) = &marked {
        tracing::warn!(target: "session.delete",
            session_id = %request.session_id,
            %error,
            "perform_deletion: could not hide the worktree; removing it under the store locks"
        );
    }
    marked.ok()
}

fn move_back_from_aside(request: &DeletionRequest) -> crate::git::error::Result<()> {
    let Some((from, aside)) = aside_paths(request) else {
        return Ok(());
    };
    if !aside.exists() {
        // A restore that moved the checkout back but could not unhide it.
        if from.exists() {
            unhide(request, &from);
        }
        return Ok(());
    }
    if from.exists() {
        return Err(crate::git::error::GitError::WorktreeCommandFailed(format!(
            "{} is occupied; the checkout remains at {}",
            from.display(),
            aside.display()
        )));
    }
    let has_admin = crate::git::cleanup::read_linked_worktree_gitdir(&aside)
        .is_some_and(|admin| admin.is_dir());
    let branch = request
        .instance
        .worktree_info
        .as_ref()
        .map(|wt| wt.branch.as_str());
    // A partly removed checkout may have no readable branch; only another branch disowns it.
    let other_branch = GitWorktree::get_current_branch(&aside)
        .ok()
        .filter(|found| Some(found.as_str()) != branch);
    if let Some(other_branch) = other_branch {
        return Err(crate::git::error::GitError::WorktreeCommandFailed(format!(
            "{} is on {other_branch}, not this session's branch",
            aside.display()
        )));
    }
    let git = main_repo_git(request)?;
    if git.move_worktree(&aside, &from).is_ok() {
        return GitWorktree::unmark_purging(&from);
    }
    // A partial removal can leave no admin entry for git to move; without one, unlocking lets
    // prune reap the entry, and with one, repair points it at the new path.
    git.unlock_worktree(&aside);
    if let Err(error) = std::fs::rename(&aside, &from) {
        if let Err(lock_error) = git.lock_worktree(&aside) {
            tracing::warn!(target: "session.delete",
                session_id = %request.session_id,
                path = %aside.display(),
                error = %lock_error,
                "could not relock the purge aside after failing to move it back"
            );
        }
        return Err(error.into());
    }
    if has_admin {
        git.repair_worktree(&from)?;
        GitWorktree::unmark_purging(&from)?;
        git.lock_worktree(&from)?;
    }
    Ok(())
}

fn stage_collect_preserved_worktrees(
    request: &DeletionRequest,
    repos: &[super::WorkspaceRepo],
    paths_in_use: &PathsInUse,
    protection: &[&CleanupProtection],
    errors: &mut Vec<String>,
    messages: &mut Vec<String>,
) -> std::collections::HashSet<PathBuf> {
    let mut preserved_worktree_paths: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::new();
    let root_referenced = request.delete_worktree
        && request
            .instance
            .workspace_info
            .as_ref()
            .is_some_and(|workspace| {
                protection
                    .iter()
                    .any(|owner| owner.references_exact_path(Path::new(&workspace.workspace_dir)))
            });

    if request.delete_worktree {
        let primary = request
            .instance
            .worktree_info
            .as_ref()
            .filter(|worktree| worktree.managed_by_aoe)
            .map(|_| request.instance.project_path.as_str());
        for path in primary.into_iter().chain(
            repos
                .iter()
                .filter(|repo| repo.managed_by_aoe)
                .map(|repo| repo.worktree_path.as_str()),
        ) {
            if root_referenced
                || protection
                    .iter()
                    .any(|owner| owner.references_path(Path::new(path)))
            {
                preserved_worktree_paths.insert(PathBuf::from(path));
                messages.push(format!("Worktree kept; another session references {path}"));
            }
        }
    }

    // Default branches remain protected even for forced deletion.
    if request.delete_worktree {
        if let Some(wt_info) = &request.instance.worktree_info {
            if wt_info.managed_by_aoe
                && is_protected_default_branch(Path::new(&wt_info.main_repo_path), &wt_info.branch)
            {
                let path = PathBuf::from(&request.instance.project_path);
                tracing::warn!(target: "session.delete",
                    session_id = %request.session_id,
                    branch = %wt_info.branch,
                    path = %path.display(),
                    "perform_deletion: preserving the worktree of a default branch"
                );
                messages.push(format!(
                    "Worktree preserved; '{}' is a default branch of its repository",
                    wt_info.branch
                ));
                preserved_worktree_paths.insert(path);
            }
        }
        for repo in repos.iter().filter(|r| r.managed_by_aoe) {
            if is_protected_default_branch(Path::new(&repo.main_repo_path), &repo.branch) {
                tracing::warn!(target: "session.delete",
                    session_id = %request.session_id,
                    repo = %repo.name,
                    branch = %repo.branch,
                    path = %repo.worktree_path,
                    "perform_deletion: preserving the worktree of a default branch"
                );
                messages.push(format!(
                    "Workspace ({}) worktree preserved; '{}' is a default branch of its repository",
                    repo.name, repo.branch
                ));
                preserved_worktree_paths.insert(PathBuf::from(&repo.worktree_path));
            }
        }
    }

    // A worktree another session still works in, or may, is kept, and so its branch, whichever
    // sessions the caller named. Checked before the dirty gate so a kept worktree cannot fail the
    // deletion.
    if request.delete_worktree {
        let in_use = |root: &Path| paths_in_use.covers(root);
        let still_used = paths_in_use.reason();
        if let Some(wt_info) = &request.instance.worktree_info {
            let path = PathBuf::from(&request.instance.project_path);
            if wt_info.managed_by_aoe && !preserved_worktree_paths.contains(&path) && in_use(&path)
            {
                messages.push(format!("Worktree kept; {still_used}"));
                preserved_worktree_paths.insert(path);
            }
        }
        if let Some(ws_info) = &request.instance.workspace_info {
            let workspace_root = Path::new(&ws_info.workspace_dir);
            // A session attached to the workspace root uses every repo. A
            // session attached to one repo protects only that repo.
            let root_attached = paths_in_use.contains_exact_path(workspace_root);
            if in_use(workspace_root) {
                for repo in repos.iter().filter(|r| r.managed_by_aoe) {
                    if (root_attached || in_use(Path::new(&repo.worktree_path)))
                        && preserved_worktree_paths.insert(PathBuf::from(&repo.worktree_path))
                    {
                        messages.push(format!(
                            "Workspace ({}) worktree kept; {still_used}",
                            repo.name
                        ));
                    }
                }
            }
        }
    }
    if request.delete_worktree && !request.force_delete {
        if let Some(wt_info) = &request.instance.worktree_info {
            if wt_info.managed_by_aoe {
                let path = PathBuf::from(&request.instance.project_path);
                // A deliberately retained checkout cannot make the purge fail as dirty.
                if !preserved_worktree_paths.contains(&path) {
                    if let Some(msg) = crate::git::cleanup::dirty_worktree_message(&path) {
                        tracing::debug!(target: "session.delete",
                            session_id = %request.session_id,
                            path = %path.display(),
                            "perform_deletion: dirty worktree, skipping preclean + host remove"
                        );
                        errors.push(format!("Worktree: {}", msg));
                        preserved_worktree_paths.insert(path);
                    }
                }
            }
        }
        for repo in repos.iter().filter(|r| r.managed_by_aoe) {
            let path = PathBuf::from(&repo.worktree_path);
            if preserved_worktree_paths.contains(&path) {
                continue;
            }
            if let Some(msg) = crate::git::cleanup::dirty_worktree_message(&path) {
                tracing::debug!(target: "session.delete",
                    session_id = %request.session_id,
                    repo = %repo.name,
                    path = %path.display(),
                    "perform_deletion: dirty session repo, skipping preclean + host remove"
                );
                errors.push(format!("Workspace ({}): {}", repo.name, msg));
                preserved_worktree_paths.insert(path);
            }
        }
    }

    preserved_worktree_paths
}

fn stage_remove_worktrees_and_branches(
    request: &DeletionRequest,
    repos: &[super::WorkspaceRepo],
    preserved_worktree_paths: &std::collections::HashSet<PathBuf>,
    root_cleanup_allowed: bool,
    protection: &[&CleanupProtection],
    errors: &mut Vec<String>,
    messages: &mut Vec<String>,
) {
    // Worktree removal must precede deleting its checked-out branch.
    tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "worktree_remove", "perform_deletion: stage");
    let cleanup = WorktreeCleanupOptions {
        force: request.force_delete,
        allow_container_removal: request.delete_sandbox,
        allow_root_cleanup: root_cleanup_allowed,
    };
    let branch_to_delete = if request.delete_branch {
        request
            .instance
            .worktree_info
            .as_ref()
            .filter(|wt| wt.managed_by_aoe)
            .map(|wt| (wt.branch.clone(), PathBuf::from(&wt.main_repo_path)))
    } else {
        None
    };
    if let Some((b, r)) = branch_to_delete.as_ref() {
        tracing::debug!(target: "session.delete", branch = %b, main_repo = %r.display(), "perform_deletion: branch_to_delete resolved");
    }

    // A branch is eligible only after its own checkout was removed.
    let mut main_worktree_removed = false;
    // Keyed by worktree path, not repo name: two workspace repos can share a
    // name, and the path is what uniquely identifies the removed worktree.
    let mut removed_session_worktrees: std::collections::HashSet<PathBuf> =
        std::collections::HashSet::new();

    if request.delete_worktree {
        if let Some(wt_info) = &request.instance.worktree_info {
            if wt_info.managed_by_aoe {
                let worktree_path = PathBuf::from(&request.instance.project_path);
                if !preserved_worktree_paths.contains(&worktree_path) {
                    let main_repo = PathBuf::from(&wt_info.main_repo_path);

                    match GitWorktree::new(main_repo.clone()) {
                        Ok(git_wt) => {
                            if let Err(errs) = remove_managed_worktree(
                                &git_wt,
                                &worktree_path,
                                &main_repo,
                                &request.instance,
                                cleanup,
                                protection,
                            ) {
                                errors.extend(errs);
                            } else {
                                messages.push("Worktree removed".to_string());
                                main_worktree_removed = true;
                            }
                        }
                        Err(e) => {
                            errors.push(format!("Worktree: {}", e));
                        }
                    }
                }
            }
        }
    }

    // An unshared repo remains eligible when another repo must survive.
    if request.delete_worktree {
        for repo in repos {
            if !repo.managed_by_aoe {
                messages.push(format!(
                    "Workspace ({}) worktree preserved; aoe did not create it",
                    repo.name
                ));
                continue;
            }
            let worktree_path = PathBuf::from(&repo.worktree_path);
            if preserved_worktree_paths.contains(&worktree_path) {
                continue;
            }
            let main_repo = PathBuf::from(&repo.main_repo_path);
            match GitWorktree::new(main_repo.clone()) {
                Ok(git_wt) => {
                    match remove_managed_worktree(
                        &git_wt,
                        &worktree_path,
                        &main_repo,
                        &request.instance,
                        cleanup,
                        protection,
                    ) {
                        Ok(()) => {
                            messages.push(format!("Workspace ({}) worktree removed", repo.name));
                            removed_session_worktrees.insert(worktree_path.clone());
                        }
                        Err(errs) => {
                            errors.extend(
                                errs.into_iter()
                                    .map(|e| format!("Workspace ({}): {}", repo.name, e)),
                            );
                        }
                    }
                }
                Err(e) => {
                    errors.push(format!("Workspace ({}): {}", repo.name, e));
                }
            }
        }

        if let Some(ws_info) = &request.instance.workspace_info {
            if ws_info.cleanup_on_delete && root_cleanup_allowed {
                let ws_path = PathBuf::from(&ws_info.workspace_dir);
                // A record whose shape is not aoe-owned should never occur: it means workspace_dir
                // was mis-written (e.g. set to the user's own checkout).
                if !workspace_dir_is_aoe_owned(ws_info) {
                    tracing::warn!(target: "session.delete",
                        session_id = %request.session_id,
                        path = %ws_path.display(),
                        "perform_deletion: refusing to remove workspace dir, not aoe-owned"
                    );
                    errors.push(format!(
                        "Workspace dir: refusing to remove {}, it does not look like a \
                         directory aoe created",
                        ws_path.display()
                    ));
                } else if ws_path.exists() {
                    match std::fs::remove_dir(&ws_path) {
                        // Normally unreachable: prune_empty_parent_dirs, run after each worktree
                        // removal, already deletes the emptied workspace dir.
                        Ok(()) => messages.push("Workspace directory removed".to_string()),
                        // A non-empty dir still holds something that is not one of the managed
                        // worktrees: unrelated content under a mislaid record, or files written at
                        // the workspace root, which is the session's own cwd.
                        Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                            messages.push(format!(
                                "Workspace directory kept: {} is not empty, so it was not removed",
                                ws_path.display()
                            ));
                        }
                        Err(e) => errors.push(format!("Workspace dir: {}", e)),
                    }
                }
            }
        }
    }

    // Stage 5: branch cleanup (if user opted to delete it and worktree
    // was successfully removed).
    tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "branch_delete", "perform_deletion: stage");
    if let Some((branch, main_repo)) = branch_to_delete {
        tracing::debug!(target: "session.delete", branch = %branch, main_repo = %main_repo.display(), main_worktree_removed, "perform_deletion: attempting branch deletion");
        if protection
            .iter()
            .any(|owner| owner.references_branch(&main_repo, &branch))
        {
            messages.push(format!(
                "Branch '{branch}' kept; another session references it"
            ));
        } else if main_worktree_removed {
            match GitWorktree::new(main_repo.clone()) {
                Ok(git_wt) => {
                    if let Ok(Some(path)) = git_wt.live_checkout_for_branch(&branch) {
                        tracing::debug!(target: "session.delete", branch = %branch, path = %path.display(), "perform_deletion: branch held by a live worktree, keeping it");
                        messages.push(format!(
                            "Branch '{branch}' kept; checked out at {}",
                            path.display()
                        ));
                    } else if let Err(e) = git_wt.delete_branch(&branch) {
                        tracing::debug!(target: "session.delete", branch = %branch, error = %e, "perform_deletion: delete_branch returned error");
                        errors.push(format!("Branch: {}", e));
                    } else {
                        messages.push(format!("Branch '{}' deleted", branch));
                    }
                }
                Err(e) => {
                    tracing::debug!(target: "session.delete", main_repo = %main_repo.display(), error = %e, "perform_deletion: GitWorktree::new failed");
                    errors.push(format!("Branch: {}", e));
                }
            }
        } else {
            tracing::debug!(target: "session.delete",
                "perform_deletion: skipping branch deletion (worktree preserved or not removed)"
            );
            messages.push(format!(
                "Branch '{}' kept; its worktree was preserved",
                branch
            ));
        }
    }

    if request.delete_branch {
        for repo in repos {
            // Branch ownership is independent from checkout ownership.
            if repo.branch_preexisting {
                // Silent for an unmanaged workspace repo before the merge; now it says so, which
                // matches what the attached path already reported and is the same reason the
                // worktree stage reports a preserve.
                messages.push(format!(
                    "Branch '{}' ({}) kept; aoe did not create it",
                    repo.branch, repo.name
                ));
                continue;
            }
            // Per-repo gate: only delete a repo's branch when that repo's worktree was actually
            // removed.
            if !removed_session_worktrees.contains(&PathBuf::from(&repo.worktree_path)) {
                messages.push(format!(
                    "Branch '{}' ({}) kept; its worktree was preserved",
                    repo.branch, repo.name
                ));
                continue;
            }
            let main_repo = PathBuf::from(&repo.main_repo_path);
            if protection
                .iter()
                .any(|owner| owner.references_branch(&main_repo, &repo.branch))
            {
                messages.push(format!(
                    "Branch '{}' ({}) kept; another session references it",
                    repo.branch, repo.name
                ));
                continue;
            }
            if let Ok(git_wt) = GitWorktree::new(main_repo) {
                if let Ok(Some(path)) = git_wt.live_checkout_for_branch(&repo.branch) {
                    tracing::debug!(target: "session.delete", branch = %repo.branch, path = %path.display(), "perform_deletion: workspace branch held by a live worktree, keeping it");
                    messages.push(format!(
                        "Branch '{}' ({}) kept; checked out at {}",
                        repo.branch,
                        repo.name,
                        path.display()
                    ));
                } else if let Err(e) = git_wt.delete_branch(&repo.branch) {
                    errors.push(format!("Branch ({}): {}", repo.name, e));
                } else {
                    messages.push(format!("Branch '{}' ({}) deleted", repo.branch, repo.name));
                }
            }
        }
    }
}

fn stage_cleanup_scratch(
    request: &DeletionRequest,
    protection: &[&CleanupProtection],
    errors: &mut Vec<String>,
    messages: &mut Vec<String>,
) {
    // Scratch cleanup is independent from worktree flags, but still reference-protected.
    if request.instance.scratch {
        let path = PathBuf::from(&request.instance.project_path);
        if protection.iter().any(|owner| owner.references_path(&path)) {
            messages.push(format!(
                "Scratch directory kept; another session references {}",
                path.display()
            ));
            return;
        }
        // keep_scratch + tampered project_path used to surface
        // "Scratch directory kept at: /etc" which implied AoE was
        // intentionally leaving a path it never owned. Gate the
        // keep-scratch message on the same `is_scratch_path` guard
        // the remove branch uses so the message only fires for
        // paths AoE actually controls.
        let guard_ok = path.exists() && super::scratch::is_scratch_path(&path);
        if request.keep_scratch && guard_ok {
            tracing::info!(
                target: "session.delete",
                session_id = %request.session_id,
                path = %path.display(),
                "keep-scratch opted in; leaving scratch directory on disk"
            );
            messages.push(format!("Scratch directory kept at: {}", path.display()));
        } else if request.keep_scratch {
            // Tampered or missing path with keep_scratch on: still nothing
            // to remove, but we cannot claim ownership of the path either.
            tracing::warn!(
                target: "session.delete",
                session_id = %request.session_id,
                path = %path.display(),
                "keep-scratch requested but project_path failed the guard or is missing"
            );
        } else if !path.exists() {
            // Already gone (user removed it manually, FS hiccup, prior partial cleanup).
            tracing::debug!(
                target: "session.delete",
                session_id = %request.session_id,
                path = %path.display(),
                "scratch dir already gone before deletion ran"
            );
        } else if super::scratch::is_scratch_path(&path) {
            tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "scratch_remove", "perform_deletion: stage");
            match std::fs::remove_dir_all(&path) {
                Ok(()) => messages.push("Scratch directory removed".to_string()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::debug!(target: "session.delete",
                        session_id = %request.session_id,
                        path = %path.display(),
                        "perform_deletion: scratch dir already gone, treating as success"
                    );
                }
                Err(e) => {
                    errors.push(format!("Scratch directory: {}", e));
                }
            }
        } else {
            // Tampered `project_path` (e.g. JSON edited by hand to claim `scratch: true` while
            // pointing outside the scratch root) is the only path that reaches this branch in
            // normal use.
            tracing::warn!(
                target: "session.delete",
                session_id = %request.session_id,
                path = %path.display(),
                "scratch flag set but project_path failed the guard; refusing to remove"
            );
            errors.push(format!(
                "Scratch directory: refused to remove {} (path failed scratch guard)",
                path.display()
            ));
        }
    }
}

/// Final stage: the session's own agent stores. Each holds a copy of the
/// agent's credentials and is named by an instance id that stops resolving
/// with this purge, so leaving it behind strands a credential nothing will
/// ever open.
///
/// Runs with the container already removed, and only then: the store is bind
/// mounted into it, so a kept container keeps its store.
///
/// Reports rather than fails. An error here would roll the purge back and
/// keep the session, which is the outcome this stage exists to avoid; a store
/// left behind is the reclaim pass's job instead.
fn stage_remove_agent_stores(
    request: &DeletionRequest,
    config: &crate::session::Config,
    messages: &mut Vec<String>,
) {
    tracing::debug!(target: "session.delete", session_id = %request.session_id, stage = "agent_store_remove", "perform_deletion: stage");
    match crate::session::sandbox_store_reclaim::remove_stores_for(&request.instance, config) {
        Ok((removed, _)) if removed.is_empty() => {}
        Ok((_, freed)) => messages.push(format!(
            "Agent store removed ({})",
            crate::migrations::progress::format_bytes(freed)
        )),
        Err(error) => {
            tracing::warn!(target: "session.store",
                "leaving the agent store of {}: {error}", request.session_id);
            messages.push(format!(
                "Agent store kept ({error}); `aoe sandbox reclaim` removes it later"
            ));
        }
    }
}

/// Map a container [`Teardown`](crate::containers::Teardown) outcome onto a
/// deletion's user-facing messages and errors.
///
/// A `Failed` outcome is recorded as an error so the caller keeps the session
/// record rather than dropping it and orphaning a live container; `AlreadyGone`
/// is a silent no-op (there was nothing to remove).
fn deletion_messages_for(
    outcome: crate::containers::Teardown,
    messages: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    use crate::containers::Teardown;
    match outcome {
        Teardown::Removed => messages.push("Container removed".to_string()),
        Teardown::AlreadyGone => {}
        Teardown::Failed(e) => errors.push(format!("Container: {}", e)),
    }
}

/// Run `host_hooks.before_destroy`, then `on_destroy`, for an instance.
fn run_destroy_hooks(instance: &Instance, detach: bool, config: &crate::session::Config) {
    run_before_destroy_hooks(instance, detach, &config.host_hooks.before_destroy);
    run_on_destroy_hooks(instance, detach, &config.hooks.on_destroy);
}

const BEFORE_DESTROY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Client wait for a purge RPC: several `before_destroy` hooks plus teardown.
pub use aoe_daemon_client::deadlines::PURGE_DEADLINE;

/// Host-side on every session kind, so it never targets the container.
fn run_before_destroy_hooks(instance: &Instance, detach: bool, commands: &[String]) {
    if commands.is_empty() {
        return;
    }
    tracing::info!(target: "session.delete", "Running before_destroy host hooks for session {}", instance.id);
    let failures = repo_config::execute_host_hooks_best_effort(
        commands,
        Path::new(&instance.project_path),
        detach,
        &repo_config::lifecycle_env_vars(instance),
        BEFORE_DESTROY_TIMEOUT,
    );
    if failures > 0 {
        tracing::warn!(target: "session.delete",
            "before_destroy hooks had {} failure(s) for session {}",
            failures,
            instance.id
        );
    }
}

/// Hooks are best-effort; unapproved repository hooks never override host hooks.
fn run_on_destroy_hooks(instance: &Instance, detach: bool, configured_hooks: &[String]) {
    let mut resolved_on_destroy = std::borrow::Cow::Borrowed(configured_hooks);
    let mut from_repo = false;
    match repo_config::check_repo_trust(instance.repo_config_path()) {
        Ok(trust) if trust.hooks.needs_trust() => {
            tracing::warn!(target: "session.delete",
                "Repo hooks changed since last trust approval; skipping repo on_destroy hooks"
            );
        }
        Ok(trust) => {
            if let Some(hooks) = trust.hooks.trusted() {
                if !hooks.on_destroy.is_empty() {
                    resolved_on_destroy = std::borrow::Cow::Owned(hooks.on_destroy);
                    from_repo = true;
                }
            }
        }
        Err(error) => {
            tracing::warn!(target: "session.delete", session = %instance.id, %error,
                "could not check repo trust; skipping repo on_destroy hooks"
            );
        }
    }

    if resolved_on_destroy.is_empty() {
        return;
    }

    tracing::info!(target: "session.delete", "Running on_destroy hooks for session {}", instance.id);

    let is_sandboxed = instance.sandbox_info.as_ref().is_some_and(|s| s.enabled);
    let hook_env = repo_config::lifecycle_env_vars(instance);

    // The caller controls detachment: TUI/web pass detach=true to avoid corrupting the rendered UI
    // (see issue); CLI passes detach=false so interactive prompts work.
    let errors = if is_sandboxed {
        if let Some(ref sandbox) = instance.sandbox_info {
            let workdir = instance.hook_container_workdir(from_repo);
            repo_config::execute_hooks_in_container_best_effort(
                &resolved_on_destroy,
                &sandbox.container_name,
                &workdir,
                detach,
                &hook_env,
            )
        } else {
            vec![]
        }
    } else {
        repo_config::execute_hooks_best_effort(
            &resolved_on_destroy,
            instance.hook_workdir(from_repo),
            detach,
            &hook_env,
        )
    };

    if !errors.is_empty() {
        tracing::warn!(target: "session.delete",
            "on_destroy hooks had {} failure(s) for session {}",
            errors.len(),
            instance.id
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_intent_honors_repo_sandbox_retention_over_profile_default() {
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join(".agent-of-empires");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(
            repo_dir.join("config.toml"),
            "[sandbox]\nauto_cleanup = false\n",
        )
        .unwrap();

        let mut profile = crate::session::config::Config::default();
        profile.sandbox.auto_cleanup = true;
        profile.worktree.delete_branch_on_cleanup = true;
        let repo = repo_config::load_repo_config(&repo_config::repo_config_source_path(dir.path()))
            .unwrap()
            .unwrap();
        let effective = repo_config::merge_repo_config(profile.clone(), &repo);

        let intent = CleanupIntent::default();
        assert_eq!(
            resolve_cleanup(&intent, &profile, true, true),
            (false, false, true)
        );
        assert_eq!(
            resolve_cleanup(&intent, &effective, true, true),
            (false, false, false)
        );

        // --delete-worktree pulls the branch in via config; --keep-container wins over it.
        let intent = CleanupIntent {
            delete_worktree: true,
            keep_container: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_cleanup(&intent, &profile, true, true),
            (true, true, false)
        );
        // Nothing to delete without a managed worktree or an enabled sandbox.
        assert_eq!(
            resolve_cleanup(&intent, &profile, false, false),
            (false, false, false)
        );
    }

    fn create_test_instance() -> Instance {
        Instance::new("Test Session", "/tmp/test-project")
    }

    fn test_git_in(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn test_branch_exists(repo: &Path, branch: &str) -> bool {
        !test_git_in(repo, &["branch", "--list", branch]).is_empty()
    }

    fn test_worktree_info(branch: &str, main_repo: &Path) -> crate::session::WorktreeInfo {
        crate::session::WorktreeInfo {
            branch: branch.to_string(),
            main_repo_path: main_repo.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        }
    }

    fn test_worktree_fixture(branch: &str) -> (tempfile::TempDir, PathBuf, PathBuf, Instance) {
        let temp = tempfile::TempDir::new().unwrap();
        let main_repo = temp.path().join("main");
        let worktree = temp.path().join("worktree");
        std::fs::create_dir_all(&main_repo).unwrap();
        let repo = git2::Repository::init(&main_repo).unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        test_git_in(
            &main_repo,
            &["worktree", "add", "-b", branch, worktree.to_str().unwrap()],
        );
        let mut instance = Instance::new("Test", worktree.to_str().unwrap());
        instance.worktree_info = Some(test_worktree_info(branch, &main_repo));
        (temp, main_repo, worktree, instance)
    }

    #[test]
    #[serial_test::serial]
    fn cleanup_defaults_read_a_workspace_launch_repo_config() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let checkout = workspace.path().join("repo");
        std::fs::create_dir_all(checkout.join(".agent-of-empires")).unwrap();
        std::fs::write(
            checkout.join(".agent-of-empires/config.toml"),
            "[worktree]\nauto_cleanup = false\n",
        )
        .unwrap();
        let mut row = Instance::new("ws", workspace.path().to_str().unwrap());
        let checkout = checkout.to_string_lossy().into_owned();
        row.workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "feat".into(),
            workspace_dir: row.project_path.clone(),
            repos: vec![crate::session::WorkspaceRepo {
                name: "repo".into(),
                source_path: checkout.clone(),
                branch: "feat".into(),
                worktree_path: checkout.clone(),
                main_repo_path: checkout,
                managed_by_aoe: true,
                branch_preexisting: false,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();

        let transaction = PurgeTransaction::reserve(storage, test_request(row), None)
            .unwrap()
            .unwrap_or_else(|result| panic!("purge refused: {result:?}"))
            .resolve_cleanup_defaults()
            .unwrap();
        assert!(!transaction.request().delete_worktree);
    }

    fn test_request(instance: Instance) -> DeletionRequest {
        DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        }
    }
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn terminal_purge_excludes_only_its_resolved_registry_and_generation() {
        for (real_peer, file_alias) in [(false, false), (true, false), (false, true), (true, true)]
        {
            let _home = crate::session::test_support::isolate_app_dir();
            let root = crate::session::get_app_dir().unwrap();
            super::super::purge_owners::initialize(&root).unwrap();
            crate::tmux::tool_retirement::initialize(&root).unwrap();
            let (_temp, repo, worktree, mut row) = test_worktree_fixture("alias-owner");
            row.source_profile = "source".into();
            row.terminal_scopes = Some(vec![]);
            let storage = Storage::new_unwatched("source").unwrap();
            storage
                .update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            if file_alias {
                std::fs::create_dir(root.join("profiles/account")).unwrap();
                std::os::unix::fs::symlink(
                    storage.sessions_path(),
                    root.join("profiles/account/sessions.json"),
                )
                .unwrap();
            } else {
                std::os::unix::fs::symlink(
                    root.join("profiles/source"),
                    root.join("profiles/account"),
                )
                .unwrap();
            }
            let mut stale = row.clone();
            stale.lifecycle_generation = stale.lifecycle_generation.saturating_add(1);
            assert!(
                storage.cleanup_protection_excluding(&[stale]).is_err(),
                "a reused ID at another generation cannot match the cleanup exclusion"
            );
            assert!(worktree.exists());
            if real_peer {
                let peer = Storage::new_unwatched("peer").unwrap();
                peer.update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            }
            let mut request = test_request(row);
            request.delete_worktree = true;
            request.delete_branch = true;
            let transaction = PurgeTransaction::reserve(storage, request, None)
                .unwrap()
                .unwrap_or_else(|result| panic!("purge refused: {result:?}"));
            let result = transaction.complete();
            assert!(result.success, "{result:?}");
            assert_eq!(worktree.exists(), real_peer);
            assert_eq!(test_branch_exists(&repo, "alias-owner"), real_peer);
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn terminal_scope_refusal_retains_physical_scratch_and_the_durable_row() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let manager = bin.join("systemctl");
        std::fs::write(
            &manager,
            "#!/bin/sh\necho 'manager denies scope status' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&manager, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let alternate = tempfile::tempdir().unwrap();
        let _path = crate::session::test_support::EnvGuard::unset(&["DBUS_SESSION_BUS_ADDRESS"])
            .and_set("PATH", path.as_str())
            .and_set("XDG_RUNTIME_DIR", alternate.path());
        for (legacy_unknown, manager, known_unscoped, kernel_state) in [
            (false, true, false, "unused"),
            (true, true, false, "unused"),
            (true, false, false, "empty"),
            (false, true, true, "unused"),
            (true, false, false, "populated"),
            (true, false, false, "missing-events"),
        ] {
            #[cfg(target_os = "linux")]
            let canonical = tempfile::tempdir().unwrap();
            #[cfg(target_os = "linux")]
            let _canonical =
                crate::process::systemd::legacy_runtime_fixture::install(canonical.path());
            #[cfg(target_os = "linux")]
            let _listener = if manager {
                let runtime = canonical
                    .path()
                    .join("user")
                    .join(nix::unistd::geteuid().as_raw().to_string());
                std::fs::create_dir_all(runtime.join("systemd")).unwrap();
                Some(
                    std::os::unix::net::UnixListener::bind(runtime.join("systemd/private"))
                        .unwrap(),
                )
            } else {
                let runtime = canonical
                    .path()
                    .join("user")
                    .join(nix::unistd::geteuid().as_raw().to_string());
                std::fs::create_dir_all(runtime).unwrap();
                std::fs::create_dir(canonical.path().join("cgroups")).unwrap();
                std::fs::write(canonical.path().join("cgroups/cgroup.controllers"), "").unwrap();
                None
            };
            let profile = "terminal-scope-refusal";
            let storage = Storage::new_unwatched(profile).unwrap();
            let mut row = Instance::new("owned terminal", home.path().to_str().unwrap());
            #[cfg(target_os = "linux")]
            if matches!(kernel_state, "populated" | "missing-events") {
                let scope = canonical.path().join("cgroups/other.service").join(format!(
                    "aoe-session-{}-1700000000000.scope",
                    row.id.replace('-', "_2d")
                ));
                std::fs::create_dir_all(&scope).unwrap();
                if kernel_state == "populated" {
                    std::fs::write(scope.join("cgroup.events"), "populated 1\n").unwrap();
                }
            }
            row.source_profile = profile.into();
            row.scratch = true;
            let scratch = crate::session::scratch::provision_scratch_dir(&row.id).unwrap();
            row.project_path = scratch.to_string_lossy().into_owned();
            std::fs::write(scratch.join("payload"), b"owned checkout contents").unwrap();
            row.terminal_scopes = if legacy_unknown {
                None
            } else if known_unscoped {
                Some(vec![])
            } else {
                Some(vec![
                    crate::process::worker_registry::ScopeOwnership::Owned {
                        unit: format!("aoe-session-{}-denied.scope", row.id.replace('-', "_2d")),
                    },
                ])
            };
            storage
                .update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            let Ok(transaction) = PurgeTransaction::reserve(
                Storage::open_unwatched(profile).unwrap(),
                test_request(row.clone()),
                None,
            )
            .unwrap() else {
                panic!("the selected row must reserve before runtime scope proof");
            };
            let result = transaction.run_hooks().unwrap().complete();
            if known_unscoped
                || (legacy_unknown
                    && (!cfg!(target_os = "linux") || (!manager && kernel_state == "empty")))
            {
                assert!(result.success, "{:?}", result.errors);
                assert!(!scratch.exists());
                assert!(storage
                    .load()
                    .unwrap()
                    .iter()
                    .all(|candidate| candidate.id != row.id));
                continue;
            }
            assert!(
                !result.success,
                "a denied or unknown scope cannot release checkout resources"
            );
            assert_eq!(result.disposition, DeletionDisposition::Failed);
            assert!(
                result
                    .errors
                    .iter()
                    .any(|error| error.to_ascii_lowercase().contains("scope")),
                "{:?}",
                result.errors
            );
            assert_eq!(
                std::fs::read(scratch.join("payload")).unwrap(),
                b"owned checkout contents"
            );
            let retained = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.id == row.id)
                .unwrap();
            assert_eq!(retained.terminal_scopes, row.terminal_scopes);
            assert!(
                retained.lifecycle_reservation.is_none(),
                "ordinary refusal releases only its purge reservation"
            );
        }
    }

    #[test]
    fn test_deletion_result_success_when_no_worktree_or_sandbox() {
        let _app_guard = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let instance = create_test_instance();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };

        let result = perform_deletion(&request);

        assert!(result.success);
        assert!(result.errors.is_empty());
        assert_eq!(result.session_id, request.session_id);
    }

    #[test]
    #[serial_test::serial]
    fn purge_cleans_only_unshared_post_hook_scratch_paths() {
        for (structured, shared, replace) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, true, true),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let profile = "purge-post-hook-path";
            let storage = Storage::new_unwatched(profile).unwrap();
            let mut instance = create_test_instance();
            instance.source_profile = profile.into();
            instance.scratch = true;
            if structured {
                instance.view = crate::session::View::Structured;
            }
            let old = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
            let moved = old.with_file_name(format!("{}-moved", instance.id));
            instance.project_path = old.to_string_lossy().into_owned();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let transaction = match PurgeTransaction::reserve(
                Storage::open_unwatched(profile).unwrap(),
                request,
                None,
            )
            .unwrap()
            {
                Ok(transaction) => transaction,
                Err(_) => panic!("initial purge rejected"),
            };
            let transaction = transaction.run_hooks_with(|_, _| {
                std::fs::rename(&old, &moved).unwrap();
                std::fs::write(moved.join("payload"), b"retained scratch data").unwrap();
                std::fs::create_dir(&old).unwrap();
                std::fs::write(old.join("peer"), b"peer").unwrap();
                storage
                    .update(|rows, _| {
                        rows[0].project_path = moved.to_string_lossy().into_owned();
                        Ok(())
                    })
                    .unwrap();
            });
            let mut transaction = Some(transaction);
            let committed = structured.then(|| {
                transaction
                    .take()
                    .unwrap()
                    .begin_irreversible(None)
                    .unwrap()
            });
            let replacement = replace.then(|| {
                let mut row = committed.as_ref().unwrap().request.instance.clone();
                row.title = "replacement".into();
                row
            });
            let identity = shared.then(|| crate::session::acquire_session_identity_lock().unwrap());
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
            let (result_tx, result_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                let result = match committed {
                    Some(committed) => committed.finish(|_, _| Ok(())),
                    None => transaction.unwrap().complete(),
                };
                result_tx.send(result).unwrap();
            });
            ready_rx.recv().unwrap();
            let premature = shared
                .then(|| {
                    result_rx
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .ok()
                })
                .flatten();
            let peer_storage = if replace {
                Storage::open_unwatched(profile).unwrap()
            } else {
                Storage::new_unwatched("scratch-peer").unwrap()
            };
            if shared {
                let _lifecycle = replacement.as_ref().map(|row| {
                    peer_storage
                        .acquire_instance_lifecycle_lock(&row.id)
                        .unwrap()
                });
                peer_storage
                    .update(|rows, _| {
                        rows.push(
                            replacement
                                .unwrap_or_else(|| Instance::new("Peer", moved.to_str().unwrap())),
                        );
                        Ok(())
                    })
                    .unwrap();
            }
            drop(identity);
            let result = premature.unwrap_or_else(|| {
                result_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap()
            });
            worker.join().unwrap();
            assert_eq!(result.disposition, DeletionDisposition::Removed);
            assert_eq!(result.success, !replace, "{:?}", result.errors);
            assert_eq!(
                std::fs::read(old.join("peer")).expect("purge touched the replaced pre-hook path"),
                b"peer"
            );
            if shared {
                assert_eq!(
                    std::fs::read(moved.join("payload")).unwrap(),
                    b"retained scratch data"
                );
            } else {
                assert!(!moved.exists(), "current scratch path was not cleaned");
            }
            let rows = storage.load().unwrap();
            if replace {
                assert_eq!(rows[0].title, "replacement");
                assert!(!result.teardown_started);
            } else {
                assert!(rows.is_empty());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn purge_retains_resources_after_live_runner_record_disappears() {
        use std::os::unix::process::CommandExt;
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for irreversible in [true, false] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let storage = Storage::new_unwatched("purge-runner").unwrap();
            let mut instance = create_test_instance();
            instance.source_profile = "purge-runner".into();
            instance.view = crate::session::View::Structured;
            instance.scratch = true;
            let scratch = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
            instance.project_path = scratch.to_string_lossy().into_owned();
            std::fs::write(scratch.join("payload"), b"owned by runner").unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let child = ChildGuard(
                std::process::Command::new("sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let record = crate::process::worker_registry::WorkerRecord::new(
                instance.id.clone(),
                child.0.id(),
                crate::process::worker_registry::socket_path_for(&instance.id).unwrap(),
                "test".into(),
                "test".into(),
                scratch.clone(),
                None,
                vec![],
                vec![],
                None,
                Some("purge-runner".into()),
            )
            .with_generation(9);
            crate::process::worker_registry::save(&record).unwrap();
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let Ok(transaction) = PurgeTransaction::reserve(
                Storage::open_unwatched("purge-runner").unwrap(),
                request,
                None,
            )
            .unwrap() else {
                panic!("purge must be reserved")
            };
            let transaction = transaction.run_hooks_with(|_, _| {
                crate::process::worker_registry::delete(&record.session_id).unwrap();
            });
            let result = if irreversible {
                transaction
                    .begin_irreversible(None)
                    .unwrap()
                    .finish(|_, _| Ok(()))
            } else {
                transaction.complete()
            };
            assert!(
                !result.success,
                "registry disappearance does not prove runner exit"
            );
            assert_eq!(
                std::fs::read(scratch.join("payload")).unwrap(),
                b"owned by runner"
            );
            if irreversible {
                assert!(super::super::purge_owners::protection(&storage, None)
                    .unwrap()
                    .iter()
                    .any(|owner| owner.references_path(&scratch)));
            } else {
                assert!(storage
                    .load()
                    .unwrap()
                    .iter()
                    .any(|row| row.id == record.session_id));
            }
        }
    }
    #[test]
    #[serial_test::serial]
    fn unresolved_runner_capture_preserves_row_before_irreversible_commit() {
        let _home = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let storage = Storage::new_unwatched("unresolved-capture").unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = "unresolved-capture".into();
        instance.view = crate::session::View::Structured;
        instance.scratch = true;
        let scratch = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
        instance.project_path = scratch.to_string_lossy().into_owned();
        std::fs::write(scratch.join("payload"), b"retained").unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let registry = crate::process::worker_registry::record_path(&instance.id).unwrap();
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        std::fs::write(&registry, b"{").unwrap();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let Ok(transaction) = PurgeTransaction::reserve(
            Storage::open_unwatched("unresolved-capture").unwrap(),
            request,
            None,
        )
        .unwrap() else {
            panic!("purge must be reserved")
        };
        let result = match transaction.begin_irreversible(None) {
            Ok(_) => panic!("unresolved ownership allowed an irreversible commit"),
            Err(result) => result,
        };
        assert!(!result.success);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let row = loop {
            let row = storage.load().unwrap().pop().unwrap();
            if row.lifecycle_reservation.is_none() {
                break row;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "refused purge reservation was not released"
            );
            std::thread::yield_now();
        };
        assert_eq!(row.id, result.session_id);
        assert_eq!(std::fs::read(scratch.join("payload")).unwrap(), b"retained");
        assert!(super::super::purge_owners::recovery_plans()
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn unresolvable_owner_path_prevents_scratch_cleanup() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "purge-unresolvable-owner";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        instance.scratch = true;
        let scratch = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
        instance.project_path = scratch.to_string_lossy().into_owned();
        std::fs::write(scratch.join("payload"), b"keep").unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let alias = root.join("unresolvable");
        std::os::unix::fs::symlink(&alias, &alias).unwrap();
        Storage::new_unwatched("unresolvable-peer")
            .unwrap()
            .update(|rows, _| {
                rows.push(Instance::new(
                    "peer",
                    alias.join("nested").to_str().unwrap(),
                ));
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let transaction = match PurgeTransaction::reserve(storage, request, None).unwrap() {
            Ok(transaction) => transaction,
            Err(_) => panic!("initial purge rejected"),
        };
        let result = transaction.complete();
        assert_eq!(
            std::fs::read(scratch.join("payload"))
                .expect("unresolvable ownership authorized filesystem cleanup"),
            b"keep"
        );
        assert_eq!(result.disposition, DeletionDisposition::Failed);
        assert!(!result.success);
        assert_eq!(
            Storage::open_unwatched(profile).unwrap().load().unwrap()[0].id,
            result.session_id
        );
    }

    #[test]
    #[serial_test::serial]
    fn group_purge_rejects_changed_selection_without_following_it() {
        for change in [
            "group before claim",
            "generation before claim",
            "wrong profile",
            "group during hooks",
            "group after teardown",
            "unchanged",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let profile = "group-purge-selection";
            let storage = Storage::new_unwatched(profile).unwrap();
            let mut instance = create_test_instance();
            instance.source_profile = profile.into();
            let selection = PurgeSelection {
                profile: if change == "wrong profile" {
                    "another-profile"
                } else {
                    profile
                }
                .into(),
                group_path: instance.group_path.clone(),
                lifecycle_generation: instance.lifecycle_generation,
            };
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            storage
                .update(|rows, _| {
                    if change == "group before claim" {
                        rows[0].group_path = "peer-group".into();
                    }
                    if change == "generation before claim" {
                        rows[0].lifecycle_generation += 1;
                    }
                    Ok(())
                })
                .unwrap();
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = match PurgeTransaction::reserve(
                Storage::open_unwatched(profile).unwrap(),
                request,
                Some(selection),
            )
            .unwrap()
            {
                Err(result) => *result,
                Ok(transaction) => {
                    let transaction = transaction.run_hooks_with(|_, _| {
                        if change == "group during hooks" {
                            storage
                                .update(|rows, _| {
                                    rows[0].group_path = "peer-group".into();
                                    Ok(())
                                })
                                .unwrap();
                        }
                    });
                    if change == "group after teardown" {
                        transaction.complete_inner(|_, _| {
                            storage
                                .update(|rows, _| {
                                    rows[0].group_path = "peer-group".into();
                                    Ok(())
                                })
                                .map_err(|error| error.to_string())
                        })
                    } else {
                        match transaction.begin_irreversible(None) {
                            Err(result) => *result,
                            Ok(committed) => {
                                assert_eq!(
                                    change, "unchanged",
                                    "purge followed a changed selection"
                                );
                                assert_eq!(
                                    committed.finish(|_, _| Ok(())).disposition,
                                    DeletionDisposition::Removed
                                );
                                assert!(storage.load().unwrap().is_empty());
                                continue;
                            }
                        }
                    }
                }
            };
            assert_ne!(
                change, "unchanged",
                "valid selected generation was rejected after claiming"
            );
            assert_eq!(result.disposition, DeletionDisposition::Superseded);
            assert_eq!(result.teardown_started, change == "group after teardown");
            let retained = storage.load().unwrap();
            assert_eq!(retained.len(), 1);
            assert!(!retained[0].has_fresh_lifecycle_reservation(Timestamp::now()));
            if change.starts_with("group ") {
                assert_eq!(retained[0].group_path, "peer-group");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn purge_rejects_execution_mode_changes_after_hooks() {
        let _home = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "purge-mode-after-hooks";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request,
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("initial purge rejected"),
        };
        let transaction = transaction.run_hooks_with(|_, _| {
            storage
                .update(|rows, _| {
                    rows[0].view = crate::session::View::Structured;
                    rows[0].status = crate::session::Status::Idle;
                    Ok(())
                })
                .unwrap();
        });
        let result = match transaction.begin_irreversible(None) {
            Err(result) => result,
            Ok(_) => panic!("purge removed a row whose execution mode changed during hooks"),
        };
        assert_eq!(result.disposition, DeletionDisposition::Superseded);
        assert!(!result.teardown_started);
        let retained = storage.load().unwrap();
        assert_eq!(retained.len(), 1);
        assert!(retained[0].is_structured());
        assert_eq!(retained[0].status, crate::session::Status::Idle);
        assert!(!retained[0].has_fresh_lifecycle_reservation(Timestamp::now()));
    }

    #[test]
    #[serial_test::serial]
    fn purge_reports_the_holding_operation_as_busy_until_it_is_released() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "purge-busy-holder";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let generation = storage
            .update(|rows, _| {
                Ok(rows[0]
                    .try_acquire_lifecycle_reservation(
                        LifecycleOperation::Restore,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        Timestamp::now(),
                    )
                    .unwrap())
            })
            .unwrap();
        let request = || DeletionRequest {
            session_id: instance.id.clone(),
            instance: instance.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };

        let busy = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request(),
            None,
        )
        .unwrap()
        {
            Err(result) => result,
            Ok(_) => panic!("purge reserved a session another operation holds"),
        };
        assert_eq!(busy.disposition, DeletionDisposition::Busy);
        assert_eq!(
            busy.conflict(),
            Some(LifecycleReservationError::Busy(LifecycleOperation::Restore))
        );
        assert!(!busy.teardown_started);
        assert_eq!(storage.load().unwrap().len(), 1);

        storage
            .update(|rows, _| {
                rows[0].release_lifecycle_reservation_if_owned(
                    LifecycleOperation::Restore,
                    generation,
                );
                Ok(())
            })
            .unwrap();
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request(),
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("purge stayed refused after the holder released"),
        };
        assert_eq!(
            transaction.complete().disposition,
            DeletionDisposition::Removed
        );
    }

    #[test]
    #[serial_test::serial]
    fn purge_keeps_the_typed_holder_of_a_retained_handoff_without_a_reservation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "purge-busy-handoff";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        instance.terminal_handoff = Some(Box::new(
            crate::session::test_support::launch_owed_handoff(&instance),
        ));
        assert!(instance.lifecycle_reservation.is_none());
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();

        let busy = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            },
            None,
        )
        .unwrap()
        {
            Err(result) => result,
            Ok(_) => panic!("purge reserved a session with a retained terminal handoff"),
        };
        assert_eq!(busy.disposition, DeletionDisposition::Busy);
        assert_eq!(
            busy.conflict(),
            Some(LifecycleReservationError::Busy(LifecycleOperation::Launch))
        );
        assert!(!busy.teardown_started);
        assert_eq!(storage.load().unwrap().len(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn a_failed_commit_releases_the_purge_owner_it_recorded() {
        // The purge plan is written to the sidecar journal inside the storage
        // mutation, before sessions.json is rewritten. If that rewrite fails
        // the row is still there, so a surviving owner is a ghost: recovery
        // would later tear down a live session's worktree. It must be released.
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "purge-failed-commit-owner";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request,
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("initial purge rejected"),
        };
        // Arm the write failure only now: the reservation itself must commit.
        // The guard disarms on drop, so the injection cannot outlive this test.
        let _failing_writes = storage.fail_writes_for_test();
        let result = match transaction.begin_irreversible(None) {
            Err(result) => result,
            Ok(_) => panic!("a failed sessions.json write must not report a committed purge"),
        };
        assert_eq!(result.disposition, DeletionDisposition::Failed);
        let retained = storage.load().unwrap();
        assert_eq!(retained.len(), 1, "the row must survive a failed commit");
        assert!(
            super::super::purge_owners::protection(&storage, None)
                .unwrap()
                .is_empty(),
            "the uncommitted purge must not leave a ghost owner behind"
        );
    }

    /// The switch a test arms to make one commit report failure after it
    /// landed, shared with the store the transaction takes ownership of.
    type FailNextCommit = std::sync::Arc<std::sync::atomic::AtomicBool>;

    /// A store that reports its commit as failed *after* the mutation has been
    /// written, the way `update_under_lock` does when the post-write binding
    /// check fails: the row has already left `sessions.json` by the time the
    /// caller sees the error. `Storage::fail_writes_for_test` cannot reach this
    /// state because it bails before the write, so this double supplies it.
    struct CommitFailsAfterWriteStore {
        storage: Storage,
        fail_next_commit: FailNextCommit,
    }

    impl CommitFailsAfterWriteStore {
        /// Returns the store and the switch the test arms once the reservation
        /// it must not break has committed.
        fn new(storage: Storage) -> (Self, FailNextCommit) {
            let fail_next_commit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            (
                Self {
                    storage,
                    fail_next_commit: std::sync::Arc::clone(&fail_next_commit),
                },
                fail_next_commit,
            )
        }
    }

    impl SessionStore for CommitFailsAfterWriteStore {
        fn storage(&self) -> &Storage {
            &self.storage
        }

        fn load(&self) -> Result<Vec<Instance>> {
            self.storage.load()
        }

        fn check_available(&self) -> Result<()> {
            self.storage.check_available()
        }

        fn configuration(&self, profile: Option<&str>) -> Result<crate::session::config::Config> {
            self.storage.configuration(profile)
        }

        fn commit(&self, mutation: &mut crate::session::SessionMutation<'_>) -> Result<()> {
            self.storage.commit(mutation)?;
            if self
                .fail_next_commit
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("injected failure after sessions.json was replaced");
            }
            Ok(())
        }

        fn managed_capture_store_is_exclusive(
            &self,
            current: &Instance,
            backend: crate::agents::SessionCaptureBackend,
            current_store: &Path,
        ) -> Result<bool> {
            self.storage
                .managed_capture_store_is_exclusive(current, backend, current_store)
        }

        fn commit_sandbox_checkpoint(
            &self,
            checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<'_>,
        ) -> Result<()> {
            self.storage.commit_sandbox_checkpoint(checkpoint)
        }

        fn migrate_sandbox_store(
            &self,
            id: &str,
            runtime: &crate::containers::ContainerRuntime,
        ) -> Result<()> {
            self.storage.migrate_sandbox_store(id, runtime)
        }
    }

    /// The other half of a failed purge commit: the error can land *after*
    /// `sessions.json` dropped the row, and the plan journaled just before the
    /// removal is then the only record that the teardown still has to happen.
    /// Releasing it would strand a row whose runtime resources are never torn
    /// down, so a later recovery has to still find it.
    #[test]
    #[serial_test::serial]
    fn a_commit_that_fails_after_the_row_left_keeps_the_purge_owner() {
        struct ResetSyncFault;
        impl Drop for ResetSyncFault {
            fn drop(&mut self) {
                super::super::anchored_fs::FAIL_SYNC_ONCE.set(None);
            }
        }
        let _reset_sync_fault = ResetSyncFault;
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "purge-lost-commit-owner";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        let id = instance.id.clone();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let (store, fail_next_commit) =
            CommitFailsAfterWriteStore::new(Storage::open_unwatched(profile).unwrap());
        let transaction = match PurgeTransaction::reserve(store, request, None).unwrap() {
            Ok(transaction) => transaction,
            Err(_) => panic!("initial purge rejected"),
        };
        // Arm the failure only now: the reservation itself must commit.
        fail_next_commit.store(true, std::sync::atomic::Ordering::SeqCst);

        let result = match transaction.begin_irreversible(None) {
            Err(result) => result,
            Ok(_) => panic!("a failed commit must not report a committed purge"),
        };

        assert_eq!(result.disposition, DeletionDisposition::Failed);
        assert!(
            storage.load().unwrap().iter().all(|row| row.id != id),
            "the fixture must reach the case the fix is about: the row is gone \
             from sessions.json even though the commit reported an error"
        );
        assert!(
            super::super::purge_owners::recovery_plans()
                .unwrap()
                .iter()
                .any(|plan| plan.session_id == id),
            "the recorded plan is the only remaining proof the teardown is owed, \
             so it must survive a failure that landed after the row left"
        );
        crate::session::create_profile("keep").unwrap();
        let before = std::fs::read(root.join(super::super::purge_owners::FILE_NAME)).unwrap();
        let rename = crate::session::rename_profile(profile, "renamed-purge-owner").unwrap_err();
        assert!(rename.is::<super::super::purge_owners::ProfileHasPendingPurges>());
        let delete = crate::session::delete_profile(profile).unwrap_err();
        assert!(delete.is::<super::super::purge_owners::ProfileHasPendingPurges>());
        assert!(root.join("profiles").join(profile).is_dir());
        assert!(!root.join("profiles/renamed-purge-owner").exists());
        assert_eq!(
            std::fs::read(root.join(super::super::purge_owners::FILE_NAME)).unwrap(),
            before
        );
        super::super::anchored_fs::FAIL_SYNC_ONCE.set(Some(root.join("profiles").join(profile)));
        assert!(recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .is_none());
        assert_eq!(
            std::fs::read(root.join(super::super::purge_owners::FILE_NAME)).unwrap(),
            before,
            "a failed recovery durability barrier must retain the owner before cleanup"
        );

        // And it is still actionable: a later recovery pass finishes the work.
        let committed = recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .expect("the owner kept by a lost commit must be recoverable");
        assert_eq!(committed.session_id(), id.as_str());
        let recovered = committed.finish(|_, _| Ok(()));
        assert!(recovered.success, "recovery must finish: {recovered:?}");
        assert!(recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .is_none());
        crate::session::rename_profile(profile, "renamed-purge-owner").unwrap();
        crate::session::delete_profile("renamed-purge-owner").unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn recovery_skips_an_impossible_owner_and_finishes_the_next_one() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "recovery-head-of-line";
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|instances, _| {
                *instances = Vec::new();
                Ok(())
            })
            .unwrap();

        let mut blocked = create_test_instance();
        blocked.title = "blocked owner".into();
        blocked.project_path = "/tmp/blocked-owner".into();
        let _blocked_owner = super::super::purge_owners::PurgeOwner::record(
            &storage,
            &blocked,
            super::super::purge_owners::PurgeCapture::new(&blocked).unwrap(),
        )
        .unwrap();

        let mut recoverable = create_test_instance();
        recoverable.title = "recoverable owner".into();
        recoverable.project_path = "/tmp/recoverable-owner".into();
        let request = DeletionRequest {
            session_id: recoverable.id.clone(),
            instance: recoverable.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        };
        let recoverable_id = recoverable.id.clone();
        let _recoverable_owner = super::super::purge_owners::PurgeOwner::record_plan(
            &storage,
            &recoverable,
            recoverable.lifecycle_generation,
            Some(&request),
            None,
            super::super::purge_owners::PurgeCapture::new(&recoverable).unwrap(),
        )
        .unwrap();

        let committed = recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .expect("the owner after the impossible legacy plan must be recovered");
        assert_eq!(committed.session_id(), recoverable_id);
        let result = committed.finish(|_, _| Ok(()));
        assert!(
            result.success,
            "the recoverable owner must finish: {result:?}"
        );
        assert!(recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .is_none());
        assert_eq!(
            super::super::purge_owners::recovery_plans().unwrap().len(),
            1
        );
    }
    #[test]
    #[serial_test::serial]
    fn a_failed_owner_is_never_reselected_within_one_recovery_pass() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let profile = "recovery-single-attempt-per-pass";
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|instances, _| {
                *instances = Vec::new();
                Ok(())
            })
            .unwrap();

        let mut blocked = create_test_instance();
        blocked.title = "blocked owner".into();
        blocked.project_path = "/tmp/blocked-single-attempt".into();
        let _blocked_owner = super::super::purge_owners::PurgeOwner::record(
            &storage,
            &blocked,
            super::super::purge_owners::PurgeCapture::new(&blocked).unwrap(),
        )
        .unwrap();

        let mut pending = create_test_instance();
        pending.title = "pending owner".into();
        pending.project_path = "/tmp/pending-single-attempt".into();
        let request = DeletionRequest {
            session_id: pending.id.clone(),
            instance: pending.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        };
        let _pending_owner = super::super::purge_owners::PurgeOwner::record_plan(
            &storage,
            &pending,
            pending.lifecycle_generation,
            Some(&request),
            None,
            super::super::purge_owners::PurgeCapture::new(&pending).unwrap(),
        )
        .unwrap();

        let mut attempted = HashSet::new();
        let committed = recover_committed_purge(&mut attempted)
            .unwrap()
            .expect("the recoverable owner is selected on the first pass");
        assert_eq!(committed.session_id(), request.session_id);
        let pending_token = committed.owner_token().to_owned();
        // Release the identity and lifecycle locks this selection took, so a
        // later pass can take them again.
        drop(committed);
        // A caller whose cleanup stage fails records the attempt, exactly as the
        // server recovery pass does, so the same owner is never reselected.
        attempted.insert(pending_token.clone());
        assert!(
            recover_committed_purge(&mut attempted).unwrap().is_none(),
            "an attempted owner must not be handed out again inside the same pass"
        );
        assert_eq!(
            attempted.len(),
            2,
            "both durable owners were attempted exactly once"
        );
        assert_eq!(
            super::super::purge_owners::recovery_plans().unwrap().len(),
            2,
            "a failed recovery attempt retains its durable owner"
        );
        // A later pass starts from a fresh attempt set and retries the owner.
        let retried = recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .expect("a later pass retries the retained owner");
        assert_eq!(retried.owner_token(), pending_token);
    }
    #[test]
    #[serial_test::serial]
    fn irreversible_purge_retains_references_removed_by_destroy_hook() {
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        super::super::purge_owners::initialize(&root).unwrap();
        crate::tmux::tool_retirement::initialize(&root).unwrap();
        let real = root.join("real-repository");
        let alias = root.join("repository-alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let profile = "purge-hook-alias-loss";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        instance.project_path = alias.join("checkout").to_string_lossy().into_owned();
        instance.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "retained-branch".into(),
            main_repo_path: alias.to_string_lossy().into_owned(),
            managed_by_aoe: false,
            created_at: Timestamp::now(),
            base_branch: None,
        });
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let session_id = instance.id.clone();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: false,
            keep_scratch: false,
        };
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request,
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("initial purge rejected"),
        };
        let transaction = transaction.run_hooks_with(|_, _| {
            std::fs::remove_file(&alias).unwrap();
        });
        let committed = match transaction.begin_irreversible(None) {
            Ok(committed) => committed,
            Err(_) => panic!("irreversible purge rejected"),
        };
        drop(committed);
        assert!(storage.load().unwrap().is_empty());
        let protection = super::super::purge_owners::protection(&storage, None).unwrap();
        assert!(
            protection
                .iter()
                .any(|owner| owner.references_path(&real.join("checkout"))),
            "an interrupted purge lost its checkout ownership when the hook removed its alias"
        );
        assert!(
            protection
                .iter()
                .any(|owner| owner.references_branch(&real, "retained-branch")),
            "an interrupted purge lost its branch ownership when the hook removed its alias"
        );

        let mut reused = create_test_instance();
        reused.id = session_id;
        reused.source_profile = profile.into();
        storage
            .update(|rows, _| {
                rows.push(reused.clone());
                Ok(())
            })
            .unwrap();
        assert!(recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .is_none());
        assert!(!super::super::purge_owners::protection(&storage, None)
            .unwrap()
            .is_empty());
        storage
            .update(|rows, _| {
                rows.retain(|row| row.id != reused.id);
                Ok(())
            })
            .unwrap();

        let recovered = recover_committed_purge(&mut HashSet::new())
            .unwrap()
            .expect("durable purge retry");
        let result = recovered.finish(|_, _| Ok(()));
        assert!(result.success);
        assert!(super::super::purge_owners::protection(&storage, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn an_uncommitted_purge_plan_is_reaped_instead_of_retaining_the_row() {
        // A purge plan is journalled before its row is removed, so a crash in
        // that window (or a failed release) leaves the plan behind with the
        // row still registered. Recovery used to refuse such a plan forever,
        // and the phantom then froze the references of the very session it
        // was recorded for, keeping that session's worktree and branch on disk
        // for good. The registered row already claims those references, so
        // the plan has nothing left to hold and must be released.
        let _home = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let (_temp, main_repo, worktree, mut instance) = test_worktree_fixture("reaped-branch");
        let profile = "purge-reap-uncommitted";
        let storage = Storage::new_unwatched(profile).unwrap();
        instance.source_profile = profile.into();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance: instance.clone(),
            delete_worktree: true,
            delete_branch: true,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        // Exactly what `begin_irreversible` records, with the row left in
        // place: the state a crash before the commit leaves behind.
        let _plan = super::super::purge_owners::PurgeOwner::record_plan(
            &storage,
            &instance,
            instance.lifecycle_generation,
            Some(&request),
            None,
            super::super::purge_owners::PurgeCapture::new(&instance).unwrap(),
        )
        .unwrap();

        assert!(
            recover_committed_purge(&mut HashSet::new())
                .unwrap()
                .is_none(),
            "a plan with no committed purge has nothing to recover"
        );
        assert!(
            super::super::purge_owners::recovery_plans()
                .unwrap()
                .is_empty(),
            "the uncommitted plan must not survive the recovery pass"
        );

        let result = match PurgeTransaction::reserve(storage, request, None).unwrap() {
            Ok(transaction) => transaction.complete(),
            Err(result) => {
                panic!("purge rejected: {:?}", result.errors)
            }
        };
        assert!(
            result
                .messages
                .iter()
                .all(|message| !message.contains("another session references")),
            "the reaped plan still retained the session's own worktree: {:?}",
            result.messages
        );
        assert!(
            !worktree.exists(),
            "the worktree must be gone: {:?}",
            result.errors
        );
        assert!(!test_branch_exists(&main_repo, "reaped-branch"));
    }

    #[test]
    #[serial_test::serial]
    fn creation_rollback_keeps_post_provision_cleanup_flags() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "creation-provisioned-authority";
        let storage = Storage::new_unwatched(profile).unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let workspace = temp.path().join("workspace");
        let checkout = workspace.join("repo");
        let mut stored = Instance::new("creation provisioned", workspace.to_str().unwrap());
        stored.source_profile = profile.into();
        stored.status = crate::session::Status::Starting;
        stored.workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "work".into(),
            workspace_dir: workspace.to_string_lossy().into_owned(),
            created_at: Timestamp::now(),
            cleanup_on_delete: false,
            repos: vec![crate::session::WorkspaceRepo {
                source_path: repo.to_string_lossy().into_owned(),
                name: "repo".into(),
                worktree_path: checkout.to_string_lossy().into_owned(),
                main_repo_path: repo.to_string_lossy().into_owned(),
                branch: "work".into(),
                managed_by_aoe: false,
                branch_preexisting: true,
                base_branch: None,
                base_branch_override: None,
                diff_base_generation: 0,
            }],
        });
        let generation = stored
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )
            .unwrap();
        storage
            .update(|rows, _| {
                rows.push(stored.clone());
                Ok(())
            })
            .unwrap();
        let mut built = stored;
        built.workspace_info.as_mut().unwrap().cleanup_on_delete = true;
        built.workspace_info.as_mut().unwrap().repos[0].managed_by_aoe = true;
        built.workspace_info.as_mut().unwrap().repos[0].branch_preexisting = false;
        let request = DeletionRequest {
            session_id: built.id.clone(),
            instance: built,
            delete_worktree: true,
            delete_branch: true,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: true,
        };

        let transaction = match PurgeTransaction::reserve_failed_creation(
            Storage::open_unwatched(profile).unwrap(),
            request,
            generation,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(result) => panic!("rollback rejected: {:?}", result.errors),
        };
        let workspace = transaction.instance().workspace_info.as_ref().unwrap();
        assert!(workspace.cleanup_on_delete);
        assert!(workspace.repos[0].managed_by_aoe);
        assert!(!workspace.repos[0].branch_preexisting);
    }

    #[test]
    #[serial_test::serial]
    fn creation_rollback_preserves_a_different_launch_owner() {
        let _guard = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "creation-rollback";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        let scratch = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
        instance.project_path = scratch.to_string_lossy().into_owned();
        instance.scratch = true;
        instance.status = crate::session::Status::Starting;
        let generation = instance
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )
            .unwrap();
        let marker = scratch.join("owned");
        std::fs::write(&marker, "creation resource").unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = || DeletionRequest {
            session_id: instance.id.clone(),
            instance: instance.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: true,
            detach_hooks: true,
            keep_scratch: false,
        };
        let rejected = PurgeTransaction::reserve_failed_creation(
            Storage::open_unwatched(profile).unwrap(),
            request(),
            generation + 1,
        )
        .unwrap();
        match rejected {
            Err(result) => {
                assert_eq!(result.disposition, DeletionDisposition::Superseded)
            }
            Ok(_) => panic!("foreign creation acquired rollback ownership"),
        }
        assert!(marker.exists());
        assert!(storage.load().unwrap()[0]
            .lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation));
        let owned = PurgeTransaction::reserve_failed_creation(
            Storage::open_unwatched(profile).unwrap(),
            request(),
            generation,
        )
        .unwrap();
        let result = match owned {
            Ok(transaction) => transaction.complete(),
            Err(_) => {
                panic!("creation could not roll back its own resources")
            }
        };
        assert_eq!(result.disposition, DeletionDisposition::Removed);
        assert!(storage.load().unwrap().is_empty());
        assert!(!scratch.exists());
    }

    /// A post-launch failure releases the launch reservation before the
    /// rollback runs, so requiring reservation ownership would reject the
    /// rollback of the very row the creation published and strand every
    /// resource it provisioned.
    #[test]
    #[serial_test::serial]
    fn creation_rollback_survives_the_released_launch_reservation() {
        let _guard = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "creation-rollback-post-launch";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        let scratch = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
        instance.project_path = scratch.to_string_lossy().into_owned();
        instance.scratch = true;
        instance.status = crate::session::Status::Starting;
        let generation = instance
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )
            .unwrap();
        let marker = scratch.join("owned");
        std::fs::write(&marker, "creation resource").unwrap();
        let mut published = instance.clone();
        assert!(published
            .release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation));
        storage
            .update(|rows, _| {
                rows.push(published.clone());
                Ok(())
            })
            .unwrap();
        let result = match PurgeTransaction::reserve_failed_creation(
            Storage::open_unwatched(profile).unwrap(),
            DeletionRequest {
                session_id: published.id.clone(),
                instance: published,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: true,
                detach_hooks: true,
                keep_scratch: false,
            },
            generation,
        )
        .unwrap()
        {
            Ok(transaction) => transaction.complete(),
            Err(result) => panic!(
                "a released launch reservation must not block the rollback: {:?}",
                result.errors
            ),
        };
        assert_eq!(result.disposition, DeletionDisposition::Removed);
        assert!(storage.load().unwrap().is_empty());
        assert!(
            !scratch.exists(),
            "the failed creation left no scratch behind"
        );
    }

    /// The weaker proof must stay fail-closed: once another owner has taken
    /// the row under a newer generation, the failing creation owns nothing
    /// and its rollback is refused.
    #[test]
    #[serial_test::serial]
    fn creation_rollback_refuses_a_row_a_later_owner_took() {
        let _guard = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "creation-rollback-later-owner";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.into();
        let scratch = crate::session::scratch::provision_scratch_dir(&instance.id).unwrap();
        instance.project_path = scratch.to_string_lossy().into_owned();
        instance.scratch = true;
        instance.status = crate::session::Status::Starting;
        let generation = instance
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )
            .unwrap();
        let marker = scratch.join("owned");
        std::fs::write(&marker, "creation resource").unwrap();
        let mut taken = instance.clone();
        taken.release_lifecycle_reservation_if_owned(LifecycleOperation::Launch, generation);
        let foreign = taken
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )
            .unwrap();
        storage
            .update(|rows, _| {
                rows.push(taken.clone());
                Ok(())
            })
            .unwrap();
        let rejected = PurgeTransaction::reserve_failed_creation(
            Storage::open_unwatched(profile).unwrap(),
            DeletionRequest {
                session_id: taken.id.clone(),
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: true,
                instance,
                detach_hooks: true,
                keep_scratch: false,
            },
            generation,
        )
        .unwrap();
        match rejected {
            Err(result) => {
                assert_eq!(result.disposition, DeletionDisposition::Superseded)
            }
            Ok(_) => {
                panic!("a superseded creation took rollback ownership from generation {foreign}")
            }
        }
        assert!(marker.exists());
        assert!(storage.load().unwrap()[0]
            .lifecycle_reservation_is_owned(LifecycleOperation::Stop, foreign));
    }

    #[test]
    #[serial_test::serial]
    fn purge_claim_drops_force_from_a_stale_trash_lifecycle() {
        let _guard = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let earlier = Timestamp::now() - crate::time::Duration::minutes(5);
        for (profile, same_lifecycle, same_timestamp) in [
            ("purge-stale-force", false, false),
            ("purge-same-clock-force", false, true),
            ("purge-same-force", true, true),
        ] {
            let storage = Storage::new_unwatched(profile).unwrap();
            let mut requested = create_test_instance();
            requested.source_profile = profile.to_string();
            requested.trash();
            let trashed_at = Timestamp::now();
            requested.trashed_at = Some(if same_timestamp { trashed_at } else { earlier });
            storage
                .update(|instances, _| {
                    let mut stored = requested.clone();
                    if !same_lifecycle {
                        stored.untrash();
                        stored.trash();
                    }
                    stored.trashed_at = Some(trashed_at);
                    instances.push(stored);
                    Ok(())
                })
                .unwrap();
            let transaction = match PurgeTransaction::reserve(
                storage,
                DeletionRequest {
                    session_id: requested.id.clone(),
                    instance: requested,
                    delete_worktree: false,
                    delete_branch: false,
                    delete_sandbox: false,
                    force_delete: true,
                    detach_hooks: true,
                    keep_scratch: false,
                },
                None,
            )
            .unwrap()
            {
                Ok(transaction) => transaction,
                Err(_) => panic!("purge reservation was refused"),
            };
            assert_eq!(
                transaction.request().force_delete,
                same_lifecycle,
                "{profile}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn purge_transaction_generation_gate_and_durable_commit() {
        let _guard = crate::session::test_support::isolate_app_dir();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "purge-generation-gate";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = create_test_instance();
        instance.source_profile = profile.to_string();
        let id = instance.id.clone();
        storage
            .update(|instances, _groups| {
                instances.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request,
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("initial reservation was refused"),
        };
        storage
            .update(|instances, _groups| {
                instances[0].lifecycle_generation += 1;
                Ok(())
            })
            .unwrap();

        let result = match transaction.begin_irreversible(None) {
            Ok(_) => panic!("superseded purge crossed the irreversible boundary"),
            Err(result) => *result,
        };
        assert_eq!(result.disposition, DeletionDisposition::Superseded);
        assert!(!result.teardown_started);
        let retained = storage.load().unwrap();
        assert_eq!(retained.len(), 1);
        assert!(!retained[0].has_fresh_lifecycle_reservation(Timestamp::now()));

        let mut retry = retained.into_iter().next().unwrap();
        retry.source_profile = profile.to_string();
        let retry_request = DeletionRequest {
            session_id: id,
            instance: retry,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let retry = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            retry_request,
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("retry reservation was refused"),
        };
        let committed = match retry.begin_irreversible(None) {
            Ok(committed) => committed,
            Err(_) => panic!("current purge reservation was rejected"),
        };
        assert!(
            storage.load().unwrap().is_empty(),
            "durable row must be gone before irreversible cleanup starts"
        );
        let result = committed.finish(|_, _| Ok(()));
        assert_eq!(result.disposition, DeletionDisposition::Removed);
    }

    #[test]
    #[serial_test::serial]
    fn same_timestamp_retrash_blocks_reserved_purge_before_irreversible_cleanup() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "purge-same-clock-gate";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut selected = create_test_instance();
        selected.source_profile = profile.into();
        selected.trash();
        storage
            .update(|rows, _| {
                rows.push(selected.clone());
                Ok(())
            })
            .unwrap();
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            test_request(selected.clone()),
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("selected trash must reserve"),
        };
        let generation = transaction.generation;
        storage
            .update(|rows, _| {
                rows[0].untrash();
                rows[0].trash();
                rows[0].trashed_at = selected.trashed_at;
                assert_eq!(rows[0].lifecycle_generation, generation);
                Ok(())
            })
            .unwrap();
        let result = match transaction.begin_irreversible(None) {
            Ok(_) => panic!("a superseded trash lifecycle crossed the irreversible boundary"),
            Err(result) => result,
        };
        assert_eq!(result.disposition, DeletionDisposition::Superseded);
        assert!(!result.teardown_started);
        let retained = storage.load().unwrap().remove(0);
        assert!(!retained.same_trash_lifecycle(&selected));
        assert!(!retained.has_fresh_lifecycle_reservation(Timestamp::now()));
        assert_eq!(retained.failed_purge_forced(), None);
    }

    #[test]
    #[serial_test::serial]
    fn on_destroy_hooks_run_without_the_instance_lifecycle_flock() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        super::super::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "purge-unlocked-hooks";
        let ready = temp.path().join("ready");
        let release = temp.path().join("release");

        let storage = Storage::new_unwatched(profile).unwrap();
        let mut instance = Instance::new("purge unlocked hooks", temp.path().to_str().unwrap());
        instance.source_profile = profile.to_string();
        let id = instance.id.clone();
        storage
            .update(|instances, _groups| {
                instances.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let request = DeletionRequest {
            session_id: id.clone(),
            instance,
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };
        let transaction = match PurgeTransaction::reserve(
            Storage::open_unwatched(profile).unwrap(),
            request,
            None,
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("purge reservation was refused"),
        };

        let (purge_tx, purge_rx) = std::sync::mpsc::channel();
        let ready_for_hook = ready.clone();
        let release_for_hook = release.clone();
        let purge = std::thread::spawn(move || {
            let after_hooks = transaction.run_hooks_with(|_, _| {
                std::fs::write(&ready_for_hook, b"ready").unwrap();
                while !release_for_hook.exists() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            });
            purge_tx.send(after_hooks.complete()).unwrap();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ready.exists(), "on_destroy hook did not start");

        let lock_storage = Storage::open_unwatched(profile).unwrap();
        let release_for_lock = release.clone();
        let (lock_tx, lock_rx) = std::sync::mpsc::channel();
        let lock = std::thread::spawn(move || {
            let identity = crate::session::acquire_session_identity_lock().unwrap();
            let guard = lock_storage.acquire_instance_lifecycle_lock(&id).unwrap();
            drop(guard);
            drop(identity);
            std::fs::write(release_for_lock, b"release").unwrap();
            lock_tx.send(()).unwrap();
        });
        let acquired = lock_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok();
        if !acquired {
            std::fs::write(&release, b"release").unwrap();
        }

        let result = purge_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        purge.join().unwrap();
        lock.join().unwrap();
        assert!(acquired, "on_destroy hook held the lifecycle flock");
        assert_eq!(result.disposition, DeletionDisposition::Removed);
        assert!(storage.load().unwrap().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn before_destroy_runs_on_host_for_sandboxed_session_and_survives_failures() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let marker = temp.path().join("marker");
        let marker = crate::session::environment::shell_escape(&marker.to_string_lossy());
        crate::session::config::update_config(|global| {
            global.host_hooks.before_destroy = vec![
                "exit 1".to_string(),
                format!("printf %s \"$AOE_SESSION_ID\" > {marker}"),
            ];
        })
        .unwrap();
        let mut instance = Instance::new("purge", temp.path().to_str().unwrap());
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "alpine".to_string(),
            container_name: "aoe-sandbox-hook".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });

        let config = crate::session::Config::load().unwrap();
        crate::session::config::update_config(|global| {
            global.host_hooks.before_destroy.clear();
        })
        .unwrap();
        run_destroy_hooks(&instance, true, &config);

        let written = std::fs::read_to_string(temp.path().join("marker")).unwrap();
        assert_eq!(written, instance.id);
    }

    #[test]
    #[serial_test::serial]
    fn purge_removes_the_worktree_without_holding_store_locks() {
        use std::os::unix::fs::PermissionsExt;
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Case {
            Clean,
            Resumed,
            MoveErrorAfterMoving,
            AdoptedBeforeHide,
            AdoptedAfterHide,
            UnreadableProfileAfterHide,
            RemovalFails,
            DirtiedAfterCheck,
            StatusUnreadable,
            OriginalReoccupied,
            HideFails,
        }
        let read_only = |dir: &Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for case in [
            Case::Clean,
            Case::Resumed,
            Case::MoveErrorAfterMoving,
            Case::AdoptedBeforeHide,
            Case::AdoptedAfterHide,
            Case::UnreadableProfileAfterHide,
            Case::RemovalFails,
            Case::DirtiedAfterCheck,
            Case::StatusUnreadable,
            Case::OriginalReoccupied,
            Case::HideFails,
        ] {
            let kept_aside = matches!(
                case,
                Case::AdoptedBeforeHide | Case::AdoptedAfterHide | Case::UnreadableProfileAfterHide
            );
            let after_hide = matches!(
                case,
                Case::AdoptedAfterHide | Case::UnreadableProfileAfterHide
            );
            let (tmp, main_repo, worktree, mut owner) = test_worktree_fixture("feature/slow");
            let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let profile = "slow-purge";
            let storage = Storage::new_unwatched(profile).unwrap();
            owner.source_profile = profile.to_string();
            let aside = worktree
                .parent()
                .unwrap()
                .join(format!(".aoe-purge-{}", owner.id));
            let mut rows = vec![owner.clone()];
            if case == Case::Resumed || kept_aside {
                let (from, to) = (worktree.to_str().unwrap(), aside.to_str().unwrap());
                test_git_in(&main_repo, &["worktree", "move", from, to]);
            }
            if after_hide {
                drop(GitWorktree::mark_purging(&aside).unwrap());
            }
            if case == Case::UnreadableProfileAfterHide {
                let other = Storage::new_unwatched("other").unwrap();
                std::fs::write(other.sessions_path(), "not json").unwrap();
            }
            if matches!(case, Case::AdoptedBeforeHide | Case::AdoptedAfterHide) {
                let mut adopter = Instance::new("Adopter", aside.to_str().unwrap());
                adopter.source_profile = profile.to_string();
                rows.push(adopter);
            }
            storage
                .update(|instances, _groups| {
                    instances.extend(rows);
                    Ok(())
                })
                .unwrap();
            if case == Case::HideFails {
                std::fs::create_dir(worktree.join("stuck")).unwrap();
                std::fs::write(worktree.join("stuck/file"), "").unwrap();
                read_only(&worktree.join("stuck"), 0o555);
                FAIL_HIDE_FOR_PURGE.with(|fail| fail.set(true));
            }
            if case == Case::MoveErrorAfterMoving {
                FAIL_MOVE_AFTER_MOVING.with(|fail| fail.set(true));
            }

            let (before_move_tx, before_move_rx) = std::sync::mpsc::channel();
            let repo_before_move = main_repo.clone();
            BEFORE_MOVE_ASIDE.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    let listed = GitWorktree::new(repo_before_move)
                        .unwrap()
                        .list_worktrees()
                        .unwrap()
                        .iter()
                        .any(|entry| entry.branch.as_deref() == Some("feature/slow"));
                    before_move_tx.send(listed).unwrap();
                }));
            });
            let (seen_tx, seen_rx) = std::sync::mpsc::channel();
            let probe = Storage::open_unwatched(profile).unwrap();
            let (worktree_probe, aside_probe, repo_probe) =
                (worktree.clone(), aside.clone(), main_repo.clone());
            BEFORE_DEFERRED_REMOVAL.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    let listed = GitWorktree::new(repo_probe.clone())
                        .unwrap()
                        .list_worktrees()
                        .unwrap()
                        .iter()
                        .any(|entry| entry.branch.as_deref() == Some("feature/slow"));
                    let placed = (worktree_probe.exists(), aside_probe.exists());
                    // A purge paused here is live: cleanup must not take its row or checkout.
                    let rows = Storage::open_unwatched(profile).unwrap().load().unwrap();
                    let git = GitWorktree::new(repo_probe.clone()).unwrap();
                    let (orphans, _) =
                        crate::cli::worktree::find_orphaned_worktrees(&rows, &git).unwrap();
                    let cleanup_sees = !crate::cli::worktree::find_orphaned_sessions(&rows)
                        .is_empty()
                        || orphans
                            .iter()
                            .any(|entry| entry.branch.as_deref() == Some("feature/slow"))
                        || GitWorktree::claim_abandoned_purge(&aside_probe).is_some();
                    assert!(!cleanup_sees, "{case:?}: cleanup could take a live purge");
                    match case {
                        Case::RemovalFails | Case::OriginalReoccupied => {
                            if case == Case::OriginalReoccupied {
                                std::fs::create_dir(&worktree_probe).unwrap();
                            }
                            std::fs::create_dir(aside_probe.join("stuck")).unwrap();
                            std::fs::write(aside_probe.join("stuck/file"), "").unwrap();
                            read_only(&aside_probe.join("stuck"), 0o555);
                        }
                        Case::DirtiedAfterCheck => {
                            std::fs::write(aside_probe.join("late-edit"), "").unwrap();
                        }
                        Case::StatusUnreadable => {
                            let admin =
                                crate::git::cleanup::read_linked_worktree_gitdir(&aside_probe)
                                    .unwrap();
                            std::fs::write(admin.join("index"), "not an index").unwrap();
                        }
                        _ => {}
                    }
                    seen_tx
                        .send((
                            probe.save_locks_are_free_for_test(),
                            placed.0,
                            placed.1,
                            listed,
                        ))
                        .unwrap();
                }));
            });

            let transaction = match PurgeTransaction::reserve(
                storage,
                DeletionRequest {
                    delete_worktree: true,
                    delete_branch: true,
                    force_delete: matches!(
                        case,
                        Case::RemovalFails | Case::OriginalReoccupied | Case::HideFails
                    ),
                    ..test_request(owner)
                },
                None,
            )
            .unwrap()
            {
                Ok(transaction) => transaction,
                Err(_) => panic!("purge reservation was refused"),
            };
            let result = transaction.complete();
            BEFORE_DEFERRED_REMOVAL.with(|slot| slot.borrow_mut().take());
            BEFORE_MOVE_ASIDE.with(|slot| slot.borrow_mut().take());

            let deferred = seen_rx.try_recv().ok();
            let label = format!("{case:?}: {:?}", result.errors);
            if kept_aside || case == Case::HideFails {
                assert!(deferred.is_none(), "{label}: removal was deferred");
            } else {
                let (locks_free, original_present, aside_present, listed) =
                    deferred.expect("the removal was not deferred");
                assert!(locks_free, "{label}: store locks held during removal");
                assert!(
                    !original_present && aside_present,
                    "{label}: not moved aside"
                );
                assert!(!listed, "{label}: a session could adopt the moved worktree");
                assert_eq!(
                    before_move_rx.try_recv(),
                    Ok(false),
                    "{label}: the worktree was listed when it moved"
                );
            }

            let rows = Storage::open_unwatched(profile).unwrap().load().unwrap();
            let listed = || {
                GitWorktree::new(main_repo.clone())
                    .unwrap()
                    .list_worktrees()
                    .unwrap()
                    .iter()
                    .any(|entry| entry.branch.as_deref() == Some("feature/slow"))
            };
            match case {
                Case::Clean | Case::Resumed | Case::MoveErrorAfterMoving => {
                    assert_eq!(result.disposition, DeletionDisposition::Removed, "{label}");
                    assert!(!aside.exists() && !worktree.exists(), "{label}");
                    assert!(!test_branch_exists(&main_repo, "feature/slow"), "{label}");
                }
                Case::AdoptedBeforeHide | Case::AdoptedAfterHide => {
                    assert_eq!(result.disposition, DeletionDisposition::Removed, "{label}");
                    assert!(aside.exists(), "{label}: kept checkout was removed");
                    assert!(test_branch_exists(&main_repo, "feature/slow"), "{label}");
                    assert!(listed(), "{label}: kept checkout is still hidden");
                    assert_eq!(rows.len(), 1, "{label}");
                    assert_eq!(rows[0].project_path, aside.to_str().unwrap(), "{label}");
                }
                // Unreadable owners refuse the purge before teardown; the row retries it.
                Case::UnreadableProfileAfterHide => {
                    assert_ne!(result.disposition, DeletionDisposition::Removed, "{label}");
                    assert!(aside.exists(), "{label}: kept checkout was removed");
                    assert!(test_branch_exists(&main_repo, "feature/slow"), "{label}");
                    assert_eq!(rows[0].project_path, worktree.to_str().unwrap(), "{label}");
                }
                Case::RemovalFails
                | Case::DirtiedAfterCheck
                | Case::StatusUnreadable
                | Case::HideFails => {
                    match case {
                        Case::DirtiedAfterCheck => {
                            assert!(worktree.join("late-edit").exists(), "{label}: edit lost");
                        }
                        Case::StatusUnreadable => {}
                        _ => read_only(&worktree.join("stuck"), 0o755),
                    }
                    assert_ne!(result.disposition, DeletionDisposition::Removed, "{label}");
                    assert!(
                        worktree.exists() && !aside.exists(),
                        "{label}: not moved back"
                    );
                    assert!(test_branch_exists(&main_repo, "feature/slow"), "{label}");
                    // A forced removal that failed partway has already dropped the admin entry.
                    if matches!(case, Case::DirtiedAfterCheck | Case::StatusUnreadable) {
                        assert!(listed(), "{label}: restored checkout is still hidden");
                    }
                    assert_eq!(rows[0].project_path, worktree.to_str().unwrap(), "{label}");
                }
                Case::OriginalReoccupied => {
                    read_only(&aside.join("stuck"), 0o755);
                    assert_ne!(result.disposition, DeletionDisposition::Removed, "{label}");
                    assert!(aside.exists(), "{label}: kept checkout was removed");
                    let aside_named = aside.to_string_lossy();
                    assert!(
                        result.errors.iter().any(|e| e.contains(&*aside_named)),
                        "{label}: no error names the kept checkout"
                    );
                    assert_eq!(rows[0].project_path, worktree.to_str().unwrap(), "{label}");
                }
            }
        }
    }

    /// #4107: a purge keeps a shared worktree when another profile cannot be read, and a session
    /// adopting the worktree after the ownership scan cannot see it removed.
    #[test]
    #[serial_test::serial]
    fn purge_keeps_a_worktree_it_cannot_prove_unused() {
        for adopt_after_scan in [false, true] {
            let (tmp, main_repo, worktree, mut owner) = test_worktree_fixture("feature/shared");
            let _home = crate::session::test_support::isolate_app_dir_at(&tmp.path().join("home"));
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let storage = Storage::new_unwatched("owner").unwrap();
            owner.source_profile = "owner".to_string();
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            storage
                .update(|instances, _groups| {
                    instances.push(owner.clone());
                    Ok(())
                })
                .unwrap();
            let other = Storage::new_unwatched("other").unwrap();
            other.update(|_, _| Ok(())).unwrap();
            let adopter = Instance::new("adopter", worktree.to_str().unwrap());

            let writer = if adopt_after_scan {
                let (event_tx, event_rx) = std::sync::mpsc::channel();
                let (writer_tx, writer_rx) = std::sync::mpsc::channel();
                let worktree = worktree.clone();
                AFTER_PATHS_IN_USE_SCAN.with(|slot| {
                    *slot.borrow_mut() = Some(Box::new(move || {
                        writer_tx
                            .send(std::thread::spawn(move || {
                                let _observer =
                                    crate::session::storage::observe_lock_contention_for_test(
                                        event_tx.clone(),
                                    );
                                let mut present = false;
                                other
                                    .update(|instances, _groups| {
                                        present = worktree.exists();
                                        instances.push(adopter);
                                        Ok(())
                                    })
                                    .unwrap();
                                let _ = event_tx.send(PathBuf::new());
                                present
                            }))
                            .unwrap();
                        // Resume once the adoption either committed or is blocked on its lock.
                        event_rx.recv().unwrap();
                    }));
                });
                Some(writer_rx)
            } else {
                other
                    .update(|instances, _groups| {
                        instances.push(adopter);
                        Ok(())
                    })
                    .unwrap();
                std::fs::write(other.sessions_path(), "not json").unwrap();
                None
            };

            let transaction = match PurgeTransaction::reserve(
                storage,
                DeletionRequest {
                    delete_worktree: true,
                    delete_branch: true,
                    ..test_request(owner)
                },
                None,
            )
            .unwrap()
            {
                Ok(transaction) => transaction,
                Err(_) => panic!("purge reservation was refused"),
            };
            let result = transaction.complete();
            if adopt_after_scan {
                assert_eq!(
                    result.disposition,
                    DeletionDisposition::Removed,
                    "{:?}",
                    result.errors
                );
                let writer = writer.expect("adoption race installs a writer");
                let adopted_while_present = writer.recv().unwrap().join().unwrap();
                assert!(
                    !adopted_while_present || worktree.exists(),
                    "a worktree adopted after the scan was removed"
                );
            } else {
                assert_eq!(result.disposition, DeletionDisposition::Failed);
                assert!(!result.success, "{:?}", result.errors);
                assert!(
                    worktree.exists(),
                    "worktree removed despite unreadable profile"
                );
                assert!(test_branch_exists(&main_repo, "feature/shared"));
            }
        }
    }

    #[test]
    fn test_deletion_result_success_even_with_delete_worktree_flag_when_no_worktree() {
        let _app_guard = crate::session::test_support::isolate_app_dir();
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let instance = create_test_instance();
        let request = DeletionRequest {
            session_id: instance.id.clone(),
            instance,
            delete_worktree: true,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: false,
        };

        let result = perform_deletion(&request);

        assert!(result.success);
        assert!(result.errors.is_empty());
    }

    fn workspace_info(
        workspace_dir: &str,
        worktree_paths: &[&str],
    ) -> crate::session::WorkspaceInfo {
        crate::session::WorkspaceInfo {
            branch: "feature/abc".to_string(),
            workspace_dir: workspace_dir.to_string(),
            repos: worktree_paths
                .iter()
                .enumerate()
                .map(|(i, wt)| crate::session::WorkspaceRepo {
                    name: format!("repo-{i}"),
                    source_path: format!("/src/repo-{i}"),
                    branch: "feature/abc".to_string(),
                    worktree_path: wt.to_string(),
                    main_repo_path: format!("/src/repo-{i}"),
                    managed_by_aoe: true,
                    branch_preexisting: false,
                    base_branch: None,
                    base_branch_override: None,
                    diff_base_generation: 0,
                })
                .collect(),
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        }
    }

    /// The layout `create_workspace` produces: every repo in a subdirectory of
    /// the workspace dir. Only this shape is eligible for removal.
    #[test]
    fn workspace_dir_owned_when_repos_sit_underneath_it() {
        assert!(workspace_dir_is_aoe_owned(&workspace_info(
            "/tmp/ws",
            &["/tmp/ws/backend", "/tmp/ws/frontend"]
        )));
    }

    /// The shape a synthesized `WorkspaceInfo` would have had for a session
    /// whose `project_path` is the user's own checkout: `workspace_dir` IS the
    /// repo worktree rather than a directory above it. Treating it as an
    /// aoe-owned workspace would target the user's checkout, so the guard has
    /// to refuse.
    #[test]
    fn workspace_dir_not_owned_when_it_is_itself_a_worktree() {
        assert!(!workspace_dir_is_aoe_owned(&workspace_info(
            "/home/u/backend",
            &["/home/u/backend"]
        )));
    }

    /// A workspace dir that does not actually contain one of its repos was not
    /// laid out by the builder, so its provenance is unknown.
    #[test]
    fn workspace_dir_not_owned_when_a_repo_lives_outside_it() {
        assert!(!workspace_dir_is_aoe_owned(&workspace_info(
            "/tmp/ws",
            &["/tmp/ws/backend", "/elsewhere/frontend"]
        )));
        // No repos at all proves nothing about the directory.
        assert!(!workspace_dir_is_aoe_owned(&workspace_info("/tmp/ws", &[])));
    }

    mod container_removal {
        use super::*;
        use crate::containers::error::DockerError;
        use crate::containers::Teardown;

        fn sandboxed_request() -> DeletionRequest {
            use crate::session::SandboxInfo;
            let mut instance = create_test_instance();
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "alpine".to_string(),
                container_name: "aoe-sandbox-calltest".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: true,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            }
        }

        #[test]
        #[serial_test::serial]
        fn call_site_surfaces_teardown_failure() {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            // A failed container teardown must surface as an error so the
            // caller keeps the session record, not silently succeed. Pins the
            // `perform_deletion` call site, not just the mapping helper.
            let request = sandboxed_request();
            let result = perform_deletion_with(&request, |_id| {
                Teardown::Failed(DockerError::RemoveFailed("daemon busy".into()))
            });
            assert!(!result.success, "a teardown failure must fail the deletion");
            assert!(result.errors.iter().any(|e| e.contains("Container")));
        }

        #[test]
        #[serial_test::serial]
        fn call_site_invokes_teardown_unconditionally() {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            // Guards against re-introducing an existence-probe gate around the
            // teardown: it must run whenever the session is sandboxed and
            // delete_sandbox is set.
            use std::cell::Cell;
            let request = sandboxed_request();
            let called = Cell::new(false);
            let result = perform_deletion_with(&request, |_id| {
                called.set(true);
                Teardown::Removed
            });
            assert!(
                called.get(),
                "teardown must be invoked unconditionally, never gated behind a probe"
            );
            assert!(result.success);
        }
        #[test]
        #[serial_test::serial]
        fn agent_store_removal() {
            #[derive(Clone, Copy, Debug, PartialEq)]
            enum Case {
                Removed,
                PreTransition,
                FailedTeardown,
                FailsAfterTeardown,
            }
            for case in [
                Case::Removed,
                Case::PreTransition,
                Case::FailedTeardown,
                Case::FailsAfterTeardown,
            ] {
                let temp = tempfile::TempDir::new().unwrap();
                let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
                crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                    .unwrap();
                let mut request = sandboxed_request();
                if case == Case::PreTransition {
                    request.instance.sandbox_store_generation = 0;
                }
                if case == Case::FailsAfterTeardown {
                    request.delete_worktree = true;
                    request.instance.worktree_info = Some(test_worktree_info(
                        "feature/x",
                        &temp.path().join("not-a-repo"),
                    ));
                }
                let store = temp
                    .path()
                    .join(".claude/sandbox-v2")
                    .join(&request.instance.id);
                std::fs::create_dir_all(&store).unwrap();
                std::fs::write(store.join(".credentials.json"), b"token").unwrap();
                if case != Case::PreTransition {
                    crate::migrations::v033_isolate_sandbox_content::certify_owned_test_root(
                        &crate::session::get_app_dir().unwrap(),
                        &request.instance.id,
                        &store,
                    )
                    .unwrap();
                }

                let result = perform_deletion_with(&request, |_id| match case {
                    Case::FailedTeardown => Teardown::Failed(DockerError::DaemonNotRunning),
                    _ => Teardown::Removed,
                });

                if case == Case::Removed {
                    assert!(!store.exists(), "purge left the session's agent store");
                    assert!(result.success, "{:?}", result.errors);
                    assert!(result.messages.iter().any(|m| m.contains("Agent store")));
                } else {
                    assert!(store.exists(), "{case:?}: {:?}", result.errors);
                    assert!(case == Case::PreTransition || !result.success, "{case:?}");
                }
            }
        }

        /// The store holds the agent's credentials and is named by an id that
        /// stops resolving with the purge, so nothing would ever open it
        /// again and nothing else will find it.
        #[test]
        #[serial_test::serial]
        fn call_site_removes_the_session_agent_store() {
            let temp = tempfile::TempDir::new().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let request = sandboxed_request();
            let store = temp
                .path()
                .join(".claude")
                .join("sandbox-v2")
                .join(&request.instance.id);
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(store.join(".credentials.json"), b"token").unwrap();
            crate::migrations::v033_isolate_sandbox_content::certify_owned_test_root(
                &crate::session::get_app_dir().unwrap(),
                &request.instance.id,
                &store,
            )
            .unwrap();

            let result = perform_deletion_with(&request, |_id| Teardown::Removed);

            assert!(!store.exists(), "purge left the session's agent store");
            assert!(result.success, "{:?}", result.errors);
            assert!(result.messages.iter().any(|m| m.contains("Agent store")));
        }

        /// A session still on the shared legacy store owns no per-instance
        /// directory, and v027 may be publishing the one it will own.
        #[test]
        #[serial_test::serial]
        fn a_pre_transition_session_leaves_its_store_to_the_migration() {
            let temp = tempfile::TempDir::new().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let mut request = sandboxed_request();
            request.instance.sandbox_store_generation = 0;
            let store = temp
                .path()
                .join(".claude")
                .join("sandbox-v2")
                .join(&request.instance.id);
            std::fs::create_dir_all(&store).unwrap();

            perform_deletion_with(&request, |_id| Teardown::Removed);

            assert!(store.exists());
        }

        /// A teardown that failed leaves the container, and the purge is
        /// rolled back, so the session keeps running on the store it still
        /// has mounted.
        #[test]
        #[serial_test::serial]
        fn a_failed_teardown_leaves_the_store_for_the_reclaim_pass() {
            let temp = tempfile::TempDir::new().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let mut request = sandboxed_request();
            let scratch = crate::session::get_app_dir()
                .unwrap()
                .join("scratch")
                .join(&request.instance.id);
            std::fs::create_dir_all(&scratch).unwrap();
            std::fs::write(scratch.join("payload"), b"retained").unwrap();
            request.instance.project_path = scratch.to_string_lossy().into_owned();
            request.instance.scratch = true;
            let store = temp
                .path()
                .join(".claude")
                .join("sandbox-v2")
                .join(&request.instance.id);
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(store.join(".credentials.json"), b"token").unwrap();

            let result = perform_deletion_with(&request, |_id| {
                Teardown::Failed(crate::containers::error::DockerError::DaemonNotRunning)
            });

            assert!(store.exists(), "a failed teardown took the store with it");
            assert_eq!(
                std::fs::read(scratch.join("payload")).unwrap(),
                b"retained",
                "a failed container teardown must retain its mounted scratch files"
            );
            assert!(!result.success);
        }

        /// A purge that fails after the container came down is rolled back by
        /// `PurgeTransaction::complete_inner`, so the session survives. Its
        /// store must survive with it, or the session is left logged out with
        /// its history gone.
        #[test]
        #[serial_test::serial]
        fn a_purge_that_fails_after_teardown_leaves_the_store() {
            let temp = tempfile::TempDir::new().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let mut request = sandboxed_request();
            request.delete_worktree = true;
            request.instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature/x".to_string(),
                main_repo_path: temp.path().join("not-a-repo").display().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            let store = temp
                .path()
                .join(".claude")
                .join("sandbox-v2")
                .join(&request.instance.id);
            std::fs::create_dir_all(&store).unwrap();
            std::fs::write(store.join(".credentials.json"), b"token").unwrap();

            let result = perform_deletion_with(&request, |_id| Teardown::Removed);

            assert!(!result.success, "{:?}", result.messages);
            assert!(
                store.exists(),
                "a purge that will be rolled back took the store with it: {:?}",
                result.errors
            );
        }
    }

    mod ordering {
        use super::*;
        use crate::session::SandboxInfo;
        use std::sync::{Arc, Mutex};
        use tracing::field::{Field, Visit};
        use tracing::subscriber::with_default;
        use tracing::Subscriber;
        use tracing_subscriber::layer::{Context, SubscriberExt};
        use tracing_subscriber::registry::LookupSpan;
        use tracing_subscriber::Layer;

        /// tracing Layer that captures the `stage` field value of every
        /// `perform_deletion: stage` event in order of emission.
        struct StageRecorder {
            stages: Arc<Mutex<Vec<String>>>,
        }

        impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for StageRecorder {
            fn register_callsite(
                &self,
                _meta: &'static tracing::Metadata<'static>,
            ) -> tracing::subscriber::Interest {
                tracing::subscriber::Interest::always()
            }

            fn enabled(&self, _meta: &tracing::Metadata<'_>, _ctx: Context<'_, S>) -> bool {
                true
            }

            fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
                Some(tracing::level_filters::LevelFilter::TRACE)
            }

            fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
                struct V {
                    msg: Option<String>,
                    stage: Option<String>,
                }
                impl Visit for V {
                    fn record_str(&mut self, field: &Field, value: &str) {
                        match field.name() {
                            "stage" => self.stage = Some(value.to_string()),
                            "message" => self.msg = Some(value.to_string()),
                            _ => {}
                        }
                    }
                    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                        let rendered = format!("{:?}", value);
                        let unquoted = rendered.trim_matches('"').to_string();
                        match field.name() {
                            "stage" => self.stage = Some(unquoted),
                            "message" => self.msg = Some(unquoted),
                            _ => {}
                        }
                    }
                }
                let mut v = V {
                    msg: None,
                    stage: None,
                };
                event.record(&mut v);
                if v.msg.as_deref() == Some("perform_deletion: stage") {
                    if let Some(stage) = v.stage {
                        self.stages.lock().unwrap().push(stage);
                    }
                }
            }
        }

        fn run_with_capture<F: Fn()>(f: F) -> Vec<String> {
            let stages = Arc::new(Mutex::new(Vec::new()));
            let layer = StageRecorder {
                stages: Arc::clone(&stages),
            };
            let subscriber = tracing_subscriber::registry().with(layer);
            with_default(subscriber, || {
                // Tracing's per-callsite `Interest` is cached globally on first
                // hit. `rebuild_interest_cache()` only re-evaluates callsites
                // that are *already* registered, so any stage callsite not yet
                // hit at this point can still lose a registration race to a
                // parallel test running `perform_deletion` without a subscriber
                // (the sibling tests at lines 335/354/372 do exactly this).
                // If they win, the callsite is cached as `Interest::never()`
                // and our subscriber never sees that one event, while the
                // other stages still come through. The fix is a two-pass run:
                //   1. Warmup pass: invoke f() once while we're the default,
                //      forcing the callsites to register under our subscriber
                //      (or be re-evaluated to Always if already registered).
                //   2. Clear captured stages, rebuild interest cache to fix up
                //      anything that lost a race during warmup, then run f()
                //      again as the measured pass.
                f();
                stages.lock().unwrap().clear();
                tracing::callsite::rebuild_interest_cache();
                f();
            });
            let g = stages.lock().unwrap();
            g.clone()
        }

        /// Index of the first occurrence of `needle` in `stages`. Panics
        /// with a descriptive message if absent so test failures point
        /// at the missing stage instead of an inscrutable `unwrap`.
        fn idx(stages: &[String], needle: &str) -> usize {
            stages
                .iter()
                .position(|s| s == needle)
                .unwrap_or_else(|| panic!("stage {:?} missing from {:?}", needle, stages))
        }

        /// Regression: sandboxed + worktree deletion must drop the
        /// container BEFORE touching the worktree directory. The old
        /// order (worktree first) raced the still-running in-container
        /// agent and produced flaky permission errors and dirty-tree
        /// failures.
        #[test]
        #[serial_test::serial]
        fn sandboxed_with_worktree_kills_tmux_and_container_before_worktree() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            // The preclean probes the container runtime before the stages
            // below run, and a host with no usable runtime answers that probe
            // with a failure rather than with absence. A failure reads as
            // "in-container cleanup blocked" and deliberately moves the
            // host-side worktree removal ahead of the container, so the
            // ordering this test pins would only hold on hosts that happen to
            // have Docker. Stub the runtime so the probe always reports an
            // absent container.
            let stub = tempfile::TempDir::new().unwrap();
            let _docker = crate::session::test_support::install_login_shell_path_command(
                stub.path(),
                "docker",
                "#!/bin/sh\necho 'Error: No such container' >&2\nexit 1\n",
            );
            // Exercise sandbox + worktree stage ordering with an explicitly
            // absent container. A nonexistent name alone is insufficient:
            // an unavailable runtime fails teardown and correctly prevents
            // worktree cleanup.
            let (_tmp, _main_repo, _worktree_path, instance) =
                build_sandboxed_worktree("feature/ordering");
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: false,
                delete_sandbox: true,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            let stages = run_with_capture(|| {
                let result =
                    perform_deletion_with(&request, |_id| crate::containers::Teardown::AlreadyGone);
                assert!(result.success, "{:?}", result.errors);
            });

            // tmux_kill must precede container_remove must precede
            // worktree_remove must precede branch_delete.
            let i_tmux = idx(&stages, "tmux_kill");
            let i_container = idx(&stages, "container_remove");
            let i_worktree = idx(&stages, "worktree_remove");
            let i_branch = idx(&stages, "branch_delete");

            assert!(
                i_tmux < i_container,
                "tmux must be killed before container removal: stages={:?}",
                stages
            );
            assert!(
                i_container < i_worktree,
                "container must be removed before worktree cleanup: stages={:?}",
                stages
            );
            assert!(
                i_worktree < i_branch,
                "worktree must be cleaned before branch delete: stages={:?}",
                stages
            );

            // Sandboxed + delete_worktree: we should also see the
            // in-container preclean stage between tmux_kill and
            // container_remove.
            let i_preclean = idx(&stages, "sandbox_worktree_preclean");
            assert!(
                i_tmux < i_preclean && i_preclean < i_container,
                "preclean must run after tmux kill and before container remove: stages={:?}",
                stages
            );
        }

        /// A real worktree and its branch are gone from disk, and a second
        /// pass over the same row stays green: teardown that half-ran must
        /// not turn the retry into an error.
        #[test]
        fn real_worktree_and_branch_are_removed_idempotently() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (_tmp, main_repo, worktree_path, instance) =
                test_worktree_fixture("feature/delete-me");
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            for _ in 0..2 {
                let result = perform_deletion(&request);
                assert!(
                    result.success,
                    "perform_deletion failed: {:?}",
                    result.errors
                );
                assert!(!worktree_path.exists());
                assert!(!main_repo.join(".git/worktrees/worktree").exists());
                assert!(!branch_exists(&main_repo, "feature/delete-me"));
            }
        }

        /// A live worktree the session did not create may hold its branch;
        /// the purge keeps the branch and succeeds instead of retrying forever.
        #[test]
        fn branch_held_by_foreign_live_worktree_is_kept() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (tmp, main_repo, worktree_path, instance) =
                test_worktree_fixture("feature/held-elsewhere");
            let foreign = tmp.path().join("foreign");
            test_git_in(
                &main_repo,
                &[
                    "worktree",
                    "add",
                    "--force",
                    foreign.to_str().unwrap(),
                    "feature/held-elsewhere",
                ],
            );
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&request);
            assert!(
                result.success,
                "perform_deletion failed: {:?}",
                result.errors
            );
            assert!(!worktree_path.exists());
            assert!(foreign.exists());
            assert!(branch_exists(&main_repo, "feature/held-elsewhere"));
            assert!(
                result
                    .messages
                    .iter()
                    .any(|m| m.contains("kept; checked out at")),
                "messages: {:?}",
                result.messages
            );
        }

        /// The journaled purge of #6093: a foreign live worktree holds the
        /// branch, recovery finishes and drops the owner, and no pass retries it.
        #[test]
        #[serial_test::serial]
        fn recovery_keeps_branch_held_by_foreign_worktree_and_does_not_retry() {
            use crate::session::purge_owners::recovery_plans;
            use std::collections::HashSet;

            let _app_guard = crate::session::test_support::isolate_app_dir();
            let root = crate::session::get_app_dir().unwrap();
            crate::session::purge_owners::initialize(&root).unwrap();
            crate::tmux::tool_retirement::initialize(&root).unwrap();
            let (tmp, main_repo, worktree_path, instance) =
                test_worktree_fixture("feature/held-elsewhere");
            let foreign = tmp.path().join("foreign");
            test_git_in(
                &main_repo,
                &[
                    "worktree",
                    "add",
                    "--force",
                    foreign.to_str().unwrap(),
                    "feature/held-elsewhere",
                ],
            );
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance: instance.clone(),
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let profile = instance.source_profile.clone();
            let storage = Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            // Commit the purge, then drop it before cleanup: the owner stays
            // persisted, as after a crash.
            let transaction = match PurgeTransaction::reserve(
                Storage::open_unwatched(&profile).unwrap(),
                request,
                None,
            )
            .unwrap()
            {
                Ok(transaction) => transaction.run_hooks_with(|_, _| {}),
                Err(_) => panic!("purge rejected"),
            };
            match transaction.begin_irreversible(None) {
                Ok(committed) => drop(committed),
                Err(_) => panic!("irreversible purge rejected"),
            }
            assert_eq!(recovery_plans().unwrap().len(), 1);

            let committed = recover_committed_purge(&mut HashSet::new())
                .unwrap()
                .expect("the persisted owner is recovered");
            let result = committed.finish(|_, _| Ok(()));
            assert!(result.success, "recovery must finish: {result:?}");

            assert!(!worktree_path.exists());
            assert!(foreign.exists());
            assert!(branch_exists(&main_repo, "feature/held-elsewhere"));
            assert!(recovery_plans().unwrap().is_empty(), "owner not removed");
            assert!(
                recover_committed_purge(&mut HashSet::new())
                    .unwrap()
                    .is_none(),
                "a second pass must have nothing to retry"
            );
        }

        /// `git branch --list` answers on stdout; the module's `git_in`
        /// helper asserts success and drops the output, so this check runs
        /// its own invocation.
        fn branch_exists(repo: &std::path::Path, branch: &str) -> bool {
            let out = std::process::Command::new("git")
                .args(["branch", "--list", branch])
                .current_dir(repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "git branch --list failed");
            !String::from_utf8_lossy(&out.stdout).trim().is_empty()
        }

        /// End-to-end-on-disk: build a real git repo + worktree on the
        /// filesystem (no docker, no tmux session), call
        /// `perform_deletion(delete_worktree=true)`, and verify the
        /// worktree directory and `.git/worktrees/<name>` admin entry
        /// are gone afterwards. This is the closest we can get to an
        /// e2e test for the worktree-delete path without a real
        /// container runtime.
        #[test]
        fn e2e_real_worktree_is_removed_on_disk() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let main_repo = tmp.path().join("main");
            let worktree_path = tmp.path().join("worktree");
            std::fs::create_dir(&main_repo).unwrap();

            // init main repo with one commit so branches can be created
            let repo = git2::Repository::init(&main_repo).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = {
                let mut index = repo.index().unwrap();
                index.write_tree().unwrap()
            };
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();

            // create the worktree on a new branch via real `git` so the
            // admin files match what aoe creates in production
            let status = std::process::Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-b",
                    "feature/delete-me",
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git worktree add failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
            assert!(worktree_path.exists());
            assert!(
                main_repo.join(".git/worktrees/worktree").exists(),
                "worktree admin dir should exist before deletion"
            );

            // construct an Instance matching what builder would produce
            let mut instance = Instance::new("Test", worktree_path.to_str().unwrap());
            instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature/delete-me".to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            let result = perform_deletion(&request);
            assert!(
                result.success,
                "perform_deletion failed: {:?}",
                result.errors
            );

            // worktree directory and its admin entry must be gone
            assert!(
                !worktree_path.exists(),
                "worktree dir should be removed after delete"
            );
            assert!(
                !main_repo.join(".git/worktrees/worktree").exists(),
                "worktree admin dir should be pruned after delete"
            );

            // branch should be deleted
            let branches_out = std::process::Command::new("git")
                .args(["branch", "--list", "feature/delete-me"])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                String::from_utf8_lossy(&branches_out.stdout)
                    .trim()
                    .is_empty(),
                "branch should be deleted: stdout={}",
                String::from_utf8_lossy(&branches_out.stdout)
            );
        }

        /// Regression for #3215, in the shape that loses the most: the
        /// bare-repo layout, where the repo's default branch is checked out as
        /// a linked worktree that sibling tooling expects to stay put. Deleting
        /// the session used to remove that checkout and then delete the branch,
        /// leaving the bare repo's HEAD pointing at a ref that no longer
        /// existed. `force_delete` is set because that is what trash
        /// auto-purge and `empty-trash` pass, and it used to bypass every
        /// existing protection.
        #[test]
        fn default_branch_worktree_survives_a_forced_delete() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let bare = tmp.path().join("project/.bare");
            let worktree_path = tmp.path().join("project/main");
            std::fs::create_dir_all(&bare).unwrap();

            let repo = git2::Repository::init_bare(&bare).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = {
                let blob = repo.blob(b"hello").unwrap();
                let mut tb = repo.treebuilder(None).unwrap();
                tb.insert("file.txt", blob, 0o100644).unwrap();
                tb.write().unwrap()
            };
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("refs/heads/main"), &sig, &sig, "init", &tree, &[])
                .unwrap();
            repo.set_head("refs/heads/main").unwrap();

            let out = std::process::Command::new("git")
                .args(["worktree", "add", worktree_path.to_str().unwrap(), "main"])
                .current_dir(&bare)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(worktree_path.exists());

            let mut instance = Instance::new("Infra", worktree_path.to_str().unwrap());
            instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "main".to_string(),
                main_repo_path: bare.to_string_lossy().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });

            let result = perform_deletion(&DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: true,
                detach_hooks: true,
                keep_scratch: false,
            });

            // Success matters as much as the preservation: a failure would keep
            // the row, and auto-purge would retry the same refusal every hour.
            assert!(
                result.success,
                "deletion must still succeed: {:?}",
                result.errors
            );
            assert!(
                result
                    .messages
                    .iter()
                    .any(|m| m.contains("default branch of its repository")),
                "preservation must be reported: {:?}",
                result.messages
            );
            assert!(
                worktree_path.exists(),
                "the default branch's checkout must survive"
            );

            let branches = std::process::Command::new("git")
                .args(["branch", "--list", "main"])
                .current_dir(&bare)
                .output()
                .unwrap();
            assert!(
                !String::from_utf8_lossy(&branches.stdout).trim().is_empty(),
                "the default branch itself must survive"
            );

            let head = std::process::Command::new("git")
                .args(["symbolic-ref", "HEAD"])
                .current_dir(&bare)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&head.stdout).trim(),
                "refs/heads/main",
                "the bare repo's HEAD must still resolve"
            );
        }

        /// Init a repo with one commit so branches and worktrees can be made.
        fn init_repo(path: &std::path::Path) {
            std::fs::create_dir_all(path).unwrap();
            let repo = git2::Repository::init(path).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = {
                let mut index = repo.index().unwrap();
                index.write_tree().unwrap()
            };
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();
        }

        fn git_in(dir: &std::path::Path, args: &[&str]) {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[test]
        #[serial_test::serial]
        fn purge_preserves_workspace_repos_referenced_by_surviving_sessions() {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            for reference in ["checkout", "branch", "workspace root"] {
                let tmp = tempfile::TempDir::new().unwrap();
                let workspace = tmp.path().join("workspace");
                std::fs::create_dir(&workspace).unwrap();
                let mut repos = Vec::new();
                for name in ["shared", "independent"] {
                    let main = tmp.path().join(format!("main-{name}"));
                    let worktree = workspace.join(name);
                    init_repo(&main);
                    git_in(
                        &main,
                        &["worktree", "add", "-b", "work", worktree.to_str().unwrap()],
                    );
                    repos.push(crate::session::WorkspaceRepo {
                        name: name.into(),
                        source_path: main.to_string_lossy().into_owned(),
                        branch: "work".into(),
                        worktree_path: worktree.to_string_lossy().into_owned(),
                        main_repo_path: main.to_string_lossy().into_owned(),
                        managed_by_aoe: true,
                        branch_preexisting: false,
                        base_branch: None,
                        base_branch_override: None,
                        diff_base_generation: 0,
                    });
                }
                let mut owner = Instance::new("owner", workspace.to_str().unwrap());
                owner.source_profile = "cleanup-owner".into();
                owner.workspace_info = Some(crate::session::WorkspaceInfo {
                    branch: "work".into(),
                    workspace_dir: workspace.to_string_lossy().into_owned(),
                    repos: repos.clone(),
                    created_at: Timestamp::now(),
                    cleanup_on_delete: true,
                });
                let mut peer = Instance::new(
                    "peer",
                    if reference == "checkout" {
                        &repos[0].worktree_path
                    } else {
                        workspace.to_str().unwrap()
                    },
                );
                if reference == "checkout" {
                    std::fs::write(
                        Path::new(&repos[0].worktree_path).join("peer-data"),
                        b"keep",
                    )
                    .unwrap();
                } else if reference == "branch" {
                    peer.project_path = tmp
                        .path()
                        .join("missing-peer-checkout")
                        .to_string_lossy()
                        .into_owned();
                    peer.worktree_info = Some(crate::session::WorktreeInfo {
                        branch: "work".into(),
                        main_repo_path: repos[0].main_repo_path.clone(),
                        managed_by_aoe: false,
                        created_at: Timestamp::now(),
                        base_branch: None,
                    });
                }
                let source = Storage::new_unwatched("cleanup-owner").unwrap();
                source
                    .update(|rows, _| {
                        rows.push(owner.clone());
                        Ok(())
                    })
                    .unwrap();
                let peer_store = Storage::new_unwatched("cleanup-peer").unwrap();
                peer_store
                    .update(|rows, _| {
                        rows.clear();
                        rows.push(peer);
                        Ok(())
                    })
                    .unwrap();
                let request = DeletionRequest {
                    session_id: owner.id.clone(),
                    instance: owner,
                    delete_worktree: true,
                    delete_branch: true,
                    delete_sandbox: false,
                    force_delete: false,
                    detach_hooks: true,
                    keep_scratch: false,
                };
                let transaction = match PurgeTransaction::reserve(source, request, None).unwrap() {
                    Ok(transaction) => transaction,
                    Err(_) => panic!("initial purge rejected"),
                };
                let result = transaction.complete();
                assert_eq!(
                    result.disposition,
                    DeletionDisposition::Removed,
                    "{reference}: {:?}",
                    result.errors
                );
                assert_eq!(
                    Path::new(&repos[1].worktree_path).exists(),
                    reference == "workspace root",
                    "reference={reference} errors={:?}",
                    result.errors
                );
                let second_branch = git2::Repository::open(&repos[1].main_repo_path)
                    .unwrap()
                    .find_branch("work", git2::BranchType::Local)
                    .is_ok();
                assert_eq!(second_branch, reference == "workspace root");
                if reference == "checkout" {
                    assert_eq!(
                        std::fs::read(Path::new(&repos[0].worktree_path).join("peer-data"))
                            .unwrap(),
                        b"keep"
                    );
                }
                assert_eq!(
                    Path::new(&repos[0].worktree_path).exists(),
                    reference != "branch"
                );
                assert!(git2::Repository::open(&repos[0].main_repo_path)
                    .unwrap()
                    .find_branch("work", git2::BranchType::Local)
                    .is_ok());
                if reference != "branch" {
                    assert!(workspace.is_dir());
                }
                assert!(Storage::open_unwatched("cleanup-owner")
                    .unwrap()
                    .load()
                    .unwrap()
                    .is_empty());
            }
        }

        #[test]
        #[serial_test::serial]
        fn two_sessions_sharing_a_workspace_clean_it_up_only_when_the_last_is_deleted() {
            let _home = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            for parent_first in [true, false] {
                let tmp = tempfile::TempDir::new().unwrap();
                let workspace = tmp.path().join("workspace");
                std::fs::create_dir(&workspace).unwrap();
                let mut repos = Vec::new();
                for name in ["api", "web"] {
                    let main = tmp.path().join(format!("main-{name}"));
                    let worktree = workspace.join(name);
                    init_repo(&main);
                    git_in(
                        &main,
                        &["worktree", "add", "-b", "work", worktree.to_str().unwrap()],
                    );
                    repos.push(crate::session::WorkspaceRepo {
                        name: name.into(),
                        source_path: main.to_string_lossy().into_owned(),
                        branch: "work".into(),
                        worktree_path: worktree.to_string_lossy().into_owned(),
                        main_repo_path: main.to_string_lossy().into_owned(),
                        managed_by_aoe: true,
                        branch_preexisting: false,
                        base_branch: None,
                        base_branch_override: None,
                        diff_base_generation: 0,
                    });
                }
                let row = |title: &str, profile: &str| {
                    let mut row = Instance::new(title, workspace.to_str().unwrap());
                    row.source_profile = profile.into();
                    row.workspace_info = Some(crate::session::WorkspaceInfo {
                        branch: "work".into(),
                        workspace_dir: workspace.to_string_lossy().into_owned(),
                        repos: repos.clone(),
                        created_at: Timestamp::now(),
                        cleanup_on_delete: true,
                    });
                    row
                };
                let parent = row("parent", "workspace-parent");
                let fork = row("fork", "workspace-fork");
                for (profile, instance) in
                    [("workspace-parent", &parent), ("workspace-fork", &fork)]
                {
                    let store = Storage::new_unwatched(profile).unwrap();
                    store
                        .update(|rows, _| {
                            rows.clear();
                            rows.push(instance.clone());
                            Ok(())
                        })
                        .unwrap();
                }
                let (first, second) = if parent_first {
                    (("workspace-parent", parent), ("workspace-fork", fork))
                } else {
                    (("workspace-fork", fork), ("workspace-parent", parent))
                };
                let delete = |(profile, instance): (&str, Instance)| {
                    let request = DeletionRequest {
                        session_id: instance.id.clone(),
                        instance,
                        delete_worktree: true,
                        delete_branch: true,
                        delete_sandbox: false,
                        force_delete: false,
                        detach_hooks: true,
                        keep_scratch: false,
                    };
                    let source = Storage::new_unwatched(profile).unwrap();
                    let transaction =
                        match PurgeTransaction::reserve(source, request, None).unwrap() {
                            Ok(transaction) => transaction,
                            Err(_) => panic!("purge rejected"),
                        };
                    let result = transaction.complete();
                    assert_eq!(
                        result.disposition,
                        DeletionDisposition::Removed,
                        "parent_first={parent_first}: {:?}",
                        result.errors
                    );
                };
                let branch_exists = |repo: &crate::session::WorkspaceRepo| {
                    git2::Repository::open(&repo.main_repo_path)
                        .unwrap()
                        .find_branch("work", git2::BranchType::Local)
                        .is_ok()
                };

                delete(first);
                for repo in &repos {
                    assert!(
                        Path::new(&repo.worktree_path).is_dir(),
                        "parent_first={parent_first}: {} worktree kept",
                        repo.name
                    );
                    assert!(
                        branch_exists(repo),
                        "parent_first={parent_first}: {} branch kept",
                        repo.name
                    );
                }
                assert!(workspace.is_dir(), "parent_first={parent_first}");

                delete(second);
                for repo in &repos {
                    assert!(
                        !Path::new(&repo.worktree_path).exists(),
                        "parent_first={parent_first}: {} worktree removed",
                        repo.name
                    );
                    assert!(
                        !branch_exists(repo),
                        "parent_first={parent_first}: {} branch removed",
                        repo.name
                    );
                }
                assert!(!workspace.exists(), "parent_first={parent_first}");
            }
        }

        /// Proves the ownership guard is actually consulted at the call site,
        /// not merely written: a `workspace_dir` pointing at a real checkout
        /// that is itself the repo worktree must survive, with the refusal
        /// surfaced as an error rather than silently skipped.
        #[test]
        fn e2e_workspace_dir_that_is_not_aoe_owned_is_refused() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let user_checkout = tmp.path().join("backend");
            init_repo(&user_checkout);
            let precious = user_checkout.join("uncommitted.txt");
            std::fs::write(&precious, "do not delete me").unwrap();

            let mut instance = Instance::new("Bad", user_checkout.to_str().unwrap());
            instance.workspace_info = Some(crate::session::WorkspaceInfo {
                branch: "feature/abc".to_string(),
                // The shape the guard exists to catch: the workspace dir IS the
                // repo worktree, so treating it as aoe-owned would target the
                // checkout.
                workspace_dir: user_checkout.to_string_lossy().to_string(),
                repos: vec![crate::session::WorkspaceRepo {
                    name: "backend".to_string(),
                    source_path: user_checkout.to_string_lossy().to_string(),
                    branch: "feature/abc".to_string(),
                    worktree_path: user_checkout.to_string_lossy().to_string(),
                    main_repo_path: user_checkout.to_string_lossy().to_string(),
                    // Not aoe-managed, so the dirty check never fires and the
                    // ownership guard is the only gate left.
                    managed_by_aoe: false,
                    branch_preexisting: false,
                    base_branch: None,
                    base_branch_override: None,
                    diff_base_generation: 0,
                }],
                created_at: crate::time::Timestamp::now(),
                cleanup_on_delete: true,
            });

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&request);

            assert!(
                user_checkout.exists(),
                "a workspace dir aoe did not create must not be removed"
            );
            assert_eq!(
                std::fs::read_to_string(&precious).unwrap(),
                "do not delete me"
            );
            assert!(
                result
                    .errors
                    .iter()
                    .any(|e| e.contains("does not look like a directory aoe created")),
                "the refusal should be surfaced, not silent: {:?}",
                result.errors
            );
        }

        /// A strict-descendant layout alone does not prove ownership. A corrupt
        /// record naming a populated ancestor must never be wiped: the removal
        /// is non-recursive, so the ancestor is left in place and reported as a
        /// message rather than a hard error, and the trash row still clears.
        #[test]
        fn e2e_workspace_ancestor_with_unrelated_content_is_not_recursively_removed() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let user_checkout = tmp.path().join("backend");
            init_repo(&user_checkout);
            let precious = tmp.path().join("unrelated.txt");
            std::fs::write(&precious, "do not delete me").unwrap();

            let mut instance = Instance::new("Bad ancestor", user_checkout.to_str().unwrap());
            instance.workspace_info = Some(workspace_info(
                tmp.path().to_str().unwrap(),
                &[user_checkout.to_str().unwrap()],
            ));
            if let Some(repo) = instance
                .workspace_info
                .as_mut()
                .and_then(|workspace| workspace.repos.first_mut())
            {
                repo.source_path = user_checkout.to_string_lossy().into_owned();
                repo.main_repo_path = user_checkout.to_string_lossy().into_owned();
                repo.managed_by_aoe = false;
            }

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&request);

            assert!(precious.exists(), "unrelated ancestor content must survive");
            assert_eq!(
                std::fs::read_to_string(&precious).unwrap(),
                "do not delete me"
            );
            assert!(
                user_checkout.exists(),
                "the user's checkout under a corrupt ancestor must survive"
            );
            assert!(
                tmp.path().exists(),
                "the populated ancestor dir must be left in place, not wiped"
            );
            // A non-empty dir aoe cannot own is a safe refusal reported as a
            // message, not a hard error, so the purge still clears the row and
            // does not retry the same non-convergent refusal forever (#3215).
            assert!(
                result.success,
                "safe refusal must not fail the purge: {:?}",
                result.errors
            );
            assert!(
                result
                    .messages
                    .iter()
                    .any(|m| m.starts_with("Workspace directory kept:")),
                "expected a 'kept' message: {:?}",
                result.messages
            );
        }

        // Checkout ownership does not imply branch ownership.
        #[test]
        fn e2e_workspace_repo_keeps_a_branch_aoe_did_not_create() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let workspace = tmp.path().join("ws");
            let main_repo = tmp.path().join("frontend");
            let worktree = workspace.join("frontend");
            init_repo(&main_repo);
            git_in(&main_repo, &["branch", "mine"]);
            let built = crate::session::builder::create_workspace(
                &crate::session::builder::WorkspaceRepoSpec {
                    path: main_repo.clone(),
                    base_branch: None,
                },
                &[],
                "mine",
                false,
                workspace.to_str().unwrap(),
                false,
            )
            .unwrap();
            let mut instance = Instance::new("Converted", workspace.to_str().unwrap());
            instance.workspace_info = Some(built.workspace_info);

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&request);
            assert!(
                result.success,
                "perform_deletion failed: {:?}",
                result.errors
            );

            assert!(!worktree.exists(), "worktree should be removed");
            let branches = std::process::Command::new("git")
                .args(["branch", "--list", "mine"])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                String::from_utf8_lossy(&branches.stdout).contains("mine"),
                "a branch aoe did not create must survive: stdout={}",
                String::from_utf8_lossy(&branches.stdout)
            );
        }

        // #2541: `concurrent_purge_reacquires_own_claim` relies on
        // `perform_deletion` being idempotent, because two purges of the same
        // row both (re)acquire the Purge claim and each runs the teardown. This
        // confirms the assumption rather than supposing it: a second
        // `perform_deletion` over an already-torn-down worktree still succeeds.
        #[test]
        fn perform_deletion_is_idempotent_on_worktree() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let main_repo = tmp.path().join("main");
            let worktree_path = tmp.path().join("worktree");
            std::fs::create_dir(&main_repo).unwrap();

            let repo = git2::Repository::init(&main_repo).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = {
                let mut index = repo.index().unwrap();
                index.write_tree().unwrap()
            };
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();

            let status = std::process::Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-b",
                    "feature/delete-me",
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(status.status.success());

            let mut instance = Instance::new("Test", worktree_path.to_str().unwrap());
            instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature/delete-me".to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            let first = perform_deletion(&request);
            assert!(first.success, "first purge failed: {:?}", first.errors);
            assert!(!worktree_path.exists());

            // Second purge over the already-gone artifacts must still succeed,
            // so a re-entrant purge (reacquired Purge claim) is safe.
            let second = perform_deletion(&request);
            assert!(
                second.success,
                "second purge over already-gone artifacts must succeed: {:?}",
                second.errors
            );
        }

        /// #2532 repro: requesting branch deletion while preserving the
        /// worktree (`delete_worktree=false, delete_branch=true`) must NOT
        /// attempt `git branch -d/-D` on the branch the preserved worktree
        /// still has checked out. Pre-fix this pushed a `Branch:` error and
        /// failed the deletion; post-fix the branch is kept with a message
        /// and the worktree + branch survive intact.
        #[test]
        fn e2e_preserved_worktree_keeps_its_branch() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let main_repo = tmp.path().join("main");
            let worktree_path = tmp.path().join("worktree");
            std::fs::create_dir(&main_repo).unwrap();

            let repo = git2::Repository::init(&main_repo).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();

            let status = std::process::Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-b",
                    "feature/keep-me",
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git worktree add failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );

            let mut instance = Instance::new("Test", worktree_path.to_str().unwrap());
            instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature/keep-me".to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            let result = perform_deletion(&request);
            assert!(
                result.success,
                "preserving the worktree must not fail deletion: {:?}",
                result.errors
            );
            assert!(
                !result.errors.iter().any(|e| e.starts_with("Branch:")),
                "no branch-cleanup error expected: {:?}",
                result.errors
            );
            assert!(
                result.messages.iter().any(|m| m.contains("kept")),
                "a kept-branch message is expected: {:?}",
                result.messages
            );

            // Worktree directory and admin entry must survive.
            assert!(
                worktree_path.exists(),
                "preserved worktree dir must still exist"
            );
            assert!(
                main_repo.join(".git/worktrees/worktree").exists(),
                "preserved worktree admin dir must still exist"
            );

            // Branch must still be present.
            let branches_out = std::process::Command::new("git")
                .args(["branch", "--list", "feature/keep-me"])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                !String::from_utf8_lossy(&branches_out.stdout)
                    .trim()
                    .is_empty(),
                "branch should be preserved: stdout={}",
                String::from_utf8_lossy(&branches_out.stdout)
            );
        }

        /// Race-condition repro: the agent left untracked files in the
        /// worktree (this is what triggered the original
        /// "fatal: '<path>' contains modified or untracked files"
        /// failures). With `force_delete=true` the worktree must be
        /// removed cleanly even with untracked content, which is the
        /// fallback path the TUI takes when the user picks "force
        /// delete" after a normal delete failed.
        #[test]
        fn e2e_real_worktree_with_untracked_files_force_removed() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let main_repo = tmp.path().join("main");
            let worktree_path = tmp.path().join("worktree");
            std::fs::create_dir(&main_repo).unwrap();

            let repo = git2::Repository::init(&main_repo).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();

            let status = std::process::Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-b",
                    "feature/race-repro",
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(status.status.success());

            // simulate what the in-container agent leaves behind: an
            // untracked log file, plus a modified-but-not-committed
            // file. Without force_delete, `git worktree remove` refuses
            // to delete a dirty tree.
            std::fs::write(worktree_path.join("agent.log"), "scratch").unwrap();
            std::fs::write(worktree_path.join("debug.json"), "{\"k\":1}").unwrap();

            let mut instance = Instance::new("Test", worktree_path.to_str().unwrap());
            instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "feature/race-repro".to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });

            // First: without force, deletion must fail and leave the
            // worktree intact so the user can decide.
            let req_no_force = DeletionRequest {
                session_id: instance.id.clone(),
                instance: instance.clone(),
                delete_worktree: true,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&req_no_force);
            assert!(
                !result.success,
                "dirty worktree must NOT be deleted without --force"
            );
            assert!(
                worktree_path.exists(),
                "dirty worktree must still exist after failed delete"
            );

            // Now retry with force: must succeed and clean everything.
            let req_force = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: true,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&req_force);
            assert!(
                result.success,
                "force delete should succeed: {:?}",
                result.errors
            );
            assert!(!worktree_path.exists());
            assert!(!main_repo.join(".git/worktrees/worktree").exists());
        }

        /// Builds a real on-disk worktree on a fresh branch, then
        /// returns a tuple of `(_tmp, main_repo, worktree_path, instance)`
        /// where the instance has `worktree_info` + `sandbox_info`
        /// pointing at a non-existent container (so container ops are
        /// no-ops in the test). The caller can drop untracked files
        /// into `worktree_path` before invoking `perform_deletion`.
        fn build_sandboxed_worktree(
            branch: &str,
        ) -> (
            tempfile::TempDir,
            std::path::PathBuf,
            std::path::PathBuf,
            Instance,
        ) {
            let tmp = tempfile::TempDir::new().unwrap();
            let main_repo = tmp.path().join("main");
            let worktree_path = tmp.path().join("worktree");
            std::fs::create_dir(&main_repo).unwrap();

            let repo = git2::Repository::init(&main_repo).unwrap();
            let sig = git2::Signature::now("Test", "test@example.com").unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
                .unwrap();

            let status = std::process::Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-b",
                    branch,
                    worktree_path.to_str().unwrap(),
                ])
                .current_dir(&main_repo)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "git worktree add failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );

            let mut instance = Instance::new("Test", worktree_path.to_str().unwrap());
            instance.worktree_info = Some(crate::session::WorktreeInfo {
                branch: branch.to_string(),
                main_repo_path: main_repo.to_string_lossy().to_string(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "alpine".to_string(),
                container_name: "aoe-dirty-test-doesnotexist".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });

            (tmp, main_repo, worktree_path, instance)
        }

        /// Regression for the silent-data-destruction bug introduced by
        /// the preclean stage (#1023): if the user has uncommitted
        /// changes in a sandboxed worktree and asks for a normal (non-
        /// force) delete, the in-container `find . -delete` would
        /// previously wipe those changes before any dirty check ever
        /// ran. With the host-side dirty check, preclean must be
        /// skipped, the worktree must survive, and the error must
        /// describe what's dirty so the user can choose to force.
        #[test]
        fn sandboxed_with_dirty_worktree_skips_preclean_and_preserves_changes() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (_tmp, main_repo, worktree_path, instance) =
                build_sandboxed_worktree("feature/dirty-no-force");

            std::fs::write(worktree_path.join("uncommitted.txt"), "important").unwrap();
            assert!(crate::git::cleanup::dirty_worktree_message(&worktree_path).is_some());

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: true,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            // Stage assertions: preclean must not run when dirty.
            let stages = run_with_capture(|| {
                let _ = perform_deletion(&request);
            });
            assert!(
                !stages.iter().any(|s| s == "sandbox_worktree_preclean"),
                "preclean must be skipped when worktree is dirty: stages={:?}",
                stages
            );

            // After run_with_capture, deletion must have left the
            // worktree intact on both passes. Run once more to capture
            // the result + error message.
            let result = perform_deletion(&request);
            assert!(
                !result.success,
                "dirty worktree must not be deleted without --force"
            );
            assert!(
                !result.errors.is_empty(),
                "dirty deletion should surface errors"
            );
            let err = result.errors.join("; ");
            assert!(
                err.contains("modified or untracked"),
                "error should describe dirty state: {}",
                err
            );
            assert!(
                err.contains("uncommitted.txt"),
                "error should list the dirty path: {}",
                err
            );
            assert!(
                worktree_path.exists(),
                "worktree dir must survive a refused dirty delete"
            );
            assert!(
                worktree_path.join("uncommitted.txt").exists(),
                "uncommitted user data must survive a refused dirty delete"
            );
            assert!(
                main_repo.join(".git/worktrees/worktree").exists(),
                "worktree admin entry must still be present"
            );
        }

        /// Counterpart: with `force_delete=true` the user has explicitly
        /// opted into losing uncommitted changes, so preclean runs and
        /// the worktree is removed. Preclean is a docker no-op in this
        /// test (container does not exist), so the host-side path uses
        /// `git worktree remove --force` which correctly handles the
        /// untracked file.
        #[test]
        fn sandboxed_with_dirty_worktree_force_runs_preclean_and_removes() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (_tmp, main_repo, worktree_path, instance) =
                build_sandboxed_worktree("feature/dirty-force");

            std::fs::write(worktree_path.join("uncommitted.log"), "scratch").unwrap();

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: true,
                detach_hooks: true,
                keep_scratch: false,
            };

            let stages = run_with_capture(|| {
                let _ = perform_deletion(&request);
            });
            assert!(
                stages.iter().any(|s| s == "sandbox_worktree_preclean"),
                "preclean must run when force_delete=true: stages={:?}",
                stages
            );

            // run_with_capture invokes perform_deletion twice; the
            // first pass already removed the worktree, so the second
            // pass is a no-op. Both succeed.
            assert!(
                !worktree_path.exists(),
                "force delete must remove the worktree dir"
            );
            assert!(
                !main_repo.join(".git/worktrees/worktree").exists(),
                "force delete must prune the admin entry"
            );
        }

        /// Non-sandboxed deletion: no preclean stage is emitted, but
        /// tmux still gets killed before worktree work.
        #[test]
        fn unsandboxed_kills_tmux_before_worktree() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let instance = Instance::new("Test", "/tmp/aoe-deletion-test-nonexistent");
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            let stages = run_with_capture(|| {
                let _ = perform_deletion(&request);
            });

            assert!(
                idx(&stages, "tmux_kill") < idx(&stages, "worktree_remove"),
                "tmux must be killed before worktree cleanup: stages={:?}",
                stages
            );
            assert!(
                !stages.iter().any(|s| s == "sandbox_worktree_preclean"),
                "unsandboxed deletion must not emit sandbox preclean stage: stages={:?}",
                stages
            );
        }

        /// A sandboxed session without a managed worktree must never get the
        /// in-container `find -delete`: its workdir is the user's project dir
        /// (#5023), whatever `delete_worktree` says.
        #[test]
        fn sandboxed_without_managed_worktree_skips_preclean() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (_tmp, _main_repo, worktree_path, mut instance) =
                build_sandboxed_worktree("feature/plain-sandbox");
            instance.worktree_info = None;
            std::fs::write(worktree_path.join("sentinel"), "keep").unwrap();

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: true,
                detach_hooks: true,
                keep_scratch: false,
            };

            let stages = run_with_capture(|| {
                let result = perform_deletion(&request);
                assert!(result.success, "{:?}", result.errors);
            });
            assert!(
                !stages.iter().any(|s| s == "sandbox_worktree_preclean"),
                "preclean must not run without a managed worktree: stages={:?}",
                stages
            );
            assert!(worktree_path.join("sentinel").exists());
        }

        /// A stray file under an otherwise aoe-owned workspace keeps the dir
        /// non-empty after the managed worktree is gone. The non-recursive
        /// removal must leave that file and report a kept-message rather than a
        /// failure, so the purge still clears the row instead of looping on a
        /// refusal that never converges (#3215).
        #[test]
        fn e2e_workspace_dir_with_stray_file_is_kept_not_failed() {
            let _app_guard = crate::session::test_support::isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let tmp = tempfile::TempDir::new().unwrap();
            let workspace = tmp.path().join("ws");
            let main_repo = tmp.path().join("frontend");
            let worktree = workspace.join("frontend");
            init_repo(&main_repo);
            std::fs::create_dir_all(&workspace).unwrap();
            git_in(
                &main_repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "feature/ws-del",
                    worktree.to_str().unwrap(),
                    "HEAD",
                ],
            );
            let stray = workspace.join("stray.txt");
            std::fs::write(&stray, "keep me").unwrap();

            let mut instance = Instance::new("Workspace", workspace.to_str().unwrap());
            instance.workspace_info = Some(crate::session::WorkspaceInfo {
                branch: "feature/ws-del".to_string(),
                workspace_dir: workspace.to_string_lossy().to_string(),
                repos: vec![crate::session::WorkspaceRepo {
                    name: "frontend".to_string(),
                    source_path: main_repo.to_string_lossy().to_string(),
                    branch: "feature/ws-del".to_string(),
                    worktree_path: worktree.to_string_lossy().to_string(),
                    main_repo_path: main_repo.to_string_lossy().to_string(),
                    managed_by_aoe: true,
                    branch_preexisting: false,
                    base_branch: None,
                    base_branch_override: None,
                    diff_base_generation: 0,
                }],
                created_at: crate::time::Timestamp::now(),
                cleanup_on_delete: true,
            });
            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: true,
                delete_branch: true,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };

            let result = perform_deletion(&request);
            assert!(
                result.success,
                "a stray file must not wedge the purge: {:?}",
                result.errors
            );
            assert!(
                result
                    .messages
                    .iter()
                    .any(|m| m.starts_with("Workspace directory kept:")),
                "expected a 'kept' message: {:?}",
                result.messages
            );
            assert!(!worktree.exists(), "managed worktree must be removed");
            assert!(stray.exists(), "the stray file must survive");
            assert!(workspace.exists(), "the kept workspace dir must remain");
        }
    }

    mod scratch_cleanup {
        use super::*;
        use crate::session::test_support::isolate_app_dir;
        use serial_test::serial;
        use std::fs;

        fn scratch_instance() -> (Instance, PathBuf) {
            let id = format!("delete-test-{}", uuid::Uuid::new_v4());
            let dir = crate::session::scratch::provision_scratch_dir(&id)
                .expect("provision scratch dir for test");
            let mut instance = Instance::new("Scratch", dir.to_str().unwrap());
            instance.scratch = true;
            (instance, dir)
        }

        #[test]
        #[serial]
        fn scratch_session_is_kept_on_request_then_removed_and_tolerates_missing_dir() {
            let _tmp = isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (instance, dir) = scratch_instance();
            let result = perform_deletion(&DeletionRequest {
                session_id: instance.id.clone(),
                instance: instance.clone(),
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: true,
            });
            assert!(result.success, "{:?}", result.errors);
            assert!(dir.exists());
            assert!(
                result.messages.iter().any(|m| {
                    m.contains("Scratch directory kept at:") && m.contains(dir.to_str().unwrap())
                }),
                "expected kept-path message, got {:?}",
                result.messages
            );

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&request);
            assert!(result.success, "deletion errors: {:?}", result.errors);
            assert!(
                !dir.exists(),
                "scratch directory must be gone after perform_deletion"
            );
            assert!(
                result
                    .messages
                    .iter()
                    .any(|m| m.contains("Scratch directory removed")),
                "expected scratch-removed message, got {:?}",
                result.messages
            );
        }

        #[test]
        #[serial]
        fn scratch_session_with_missing_dir_still_succeeds() {
            let _tmp = isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let (instance, dir) = scratch_instance();
            // Simulate the "directory already gone" race (user deleted
            // manually, FS hiccup, etc.). Deletion must not fail.
            fs::remove_dir_all(&dir).unwrap();

            let request = DeletionRequest {
                session_id: instance.id.clone(),
                instance,
                delete_worktree: false,
                delete_branch: false,
                delete_sandbox: false,
                force_delete: false,
                detach_hooks: true,
                keep_scratch: false,
            };
            let result = perform_deletion(&request);
            assert!(
                result.success,
                "missing scratch dir must not fail deletion: {:?}",
                result.errors
            );
        }

        /// The scratch guard refuses a scratch row pointing outside the scratch root, and a
        /// non-scratch row under the app dir is never treated as scratch.
        #[test]
        #[serial]
        fn scratch_cleanup_leaves_paths_outside_its_root_alone() {
            let _tmp = isolate_app_dir();
            crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap())
                .unwrap();
            let app_dir = crate::session::get_app_dir().unwrap();
            for (scratch, parent) in [(true, std::env::temp_dir()), (false, app_dir)] {
                let dir = parent.join(format!("aoe-scratch-guard-{}", uuid::Uuid::new_v4()));
                fs::create_dir(&dir).unwrap();
                fs::write(dir.join("file.txt"), b"keep me").unwrap();

                let mut instance = Instance::new("Guarded", dir.to_str().unwrap());
                instance.scratch = scratch;
                let request = DeletionRequest {
                    session_id: instance.id.clone(),
                    instance,
                    delete_worktree: false,
                    delete_branch: false,
                    delete_sandbox: false,
                    force_delete: false,
                    detach_hooks: true,
                    keep_scratch: false,
                };
                let result = perform_deletion(&request);

                let survived = dir.join("file.txt").exists();
                let _ = fs::remove_dir_all(&dir);
                assert!(survived, "scratch={scratch}: {dir:?} must survive");
                assert_eq!(
                    result.errors.iter().any(|e| e.contains("scratch guard")),
                    scratch,
                    "scratch={scratch}: {:?}",
                    result.errors
                );
            }
        }
    }
    #[test]
    #[serial_test::serial]
    fn selected_trash_escalation_is_durable_and_generation_bound() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::purge_owners::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let profile = "selected-trash-escalation";
        let storage = Storage::new_unwatched(profile).unwrap();
        let mut row = Instance::new("failed purge", "/tmp/selected-trash");
        row.source_profile = profile.into();
        row.trash();
        row.lifecycle_generation = 7;
        row.record_failed_purge(false);
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let consent = |generation| TrashPurgeConsent {
            trashed_at: row.trashed_at.unwrap(),
            trash_lifecycle_id: row.trash_lifecycle_id.clone().unwrap(),
            lifecycle_generation: generation,
            force_failed: true,
        };
        assert!(drop_failed_purge(&storage, &row.id, &consent(7))
            .unwrap()
            .is_none());
        let request = DeletionRequest {
            session_id: row.id.clone(),
            instance: row.clone(),
            delete_worktree: false,
            delete_branch: false,
            delete_sandbox: false,
            force_delete: false,
            detach_hooks: true,
            keep_scratch: true,
        };
        for (generation, stamp, identity) in [
            (
                6,
                row.trashed_at.unwrap(),
                row.trash_lifecycle_id.clone().unwrap(),
            ),
            (
                7,
                row.trashed_at.unwrap() - crate::time::Duration::seconds(1),
                row.trash_lifecycle_id.clone().unwrap(),
            ),
            (7, row.trashed_at.unwrap(), uuid::Uuid::new_v4().to_string()),
        ] {
            let rejected = PurgeTransaction::reserve_selected_trash(
                Storage::open_unwatched(profile).unwrap(),
                request.clone(),
                None,
                TrashPurgeConsent {
                    trashed_at: stamp,
                    trash_lifecycle_id: identity,
                    lifecycle_generation: generation,
                    force_failed: true,
                },
            )
            .unwrap();
            let Err(result) = rejected else {
                panic!("a restored trash lifecycle must refuse purge");
            };
            assert_eq!(result.disposition, DeletionDisposition::KeptRestored);
            assert_eq!(storage.load().unwrap()[0].lifecycle_generation, 7);
        }
        let mut transaction = match PurgeTransaction::reserve_selected_trash(
            Storage::open_unwatched(profile).unwrap(),
            request,
            None,
            consent(7),
        )
        .unwrap()
        {
            Ok(transaction) => transaction,
            Err(_) => panic!("matching failed purge is retriable"),
        };
        assert!(transaction.request().force_delete);
        let retained = transaction
            .release_reservation(&["forced cleanup failed".into()])
            .unwrap()
            .unwrap();
        drop(transaction);
        assert_eq!(retained.failed_purge_forced(), Some(true));
        let loaded = storage.load().unwrap().remove(0);
        assert_eq!(loaded.failed_purge_forced(), Some(true));
        assert!(drop_failed_purge(&storage, &row.id, &consent(7)).is_err());
        let current = TrashPurgeConsent {
            trashed_at: loaded.trashed_at.unwrap(),
            trash_lifecycle_id: loaded.trash_lifecycle_id.clone().unwrap(),
            lifecycle_generation: loaded.lifecycle_generation,
            force_failed: false,
        };
        let removed = drop_failed_purge(&storage, &row.id, &current)
            .unwrap()
            .unwrap();
        assert_eq!(removed.id, row.id);
        assert!(storage.load().unwrap().is_empty());
        row.untrash();
        assert_eq!(row.failed_purge_forced(), None);
    }
}
