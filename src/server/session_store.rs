use std::sync::Arc;

use anyhow::{Context, Result};

use crate::session::{Instance, NativeStoreUnavailable, SessionMutation, SessionStore, Storage};

use super::state::AppState;
#[cfg(test)]
thread_local! {
    static BEFORE_ADOPTION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn before_next_adoption_for_test(hook: impl FnOnce() + 'static) {
    BEFORE_ADOPTION.set(Some(Box::new(hook)));
}

#[cfg(test)]
fn before_adoption_for_test() {
    BEFORE_ADOPTION.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(test)]
type FailedCommitCallback = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static AFTER_FAILED_COMMIT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(u64, u64), FailedCommitCallback>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
pub(crate) struct FailedCommitObserver((u64, u64));

#[cfg(test)]
impl FailedCommitObserver {
    pub(crate) fn install(storage: &Storage, callback: impl FnOnce() + Send + 'static) -> Self {
        let profile = storage
            .bound_profile_identity()
            .expect("real bound profile");
        assert!(AFTER_FAILED_COMMIT
            .lock()
            .unwrap()
            .insert(profile, Box::new(callback))
            .is_none());
        Self(profile)
    }
}

#[cfg(test)]
impl Drop for FailedCommitObserver {
    fn drop(&mut self) {
        AFTER_FAILED_COMMIT.lock().unwrap().remove(&self.0);
    }
}

#[cfg(test)]
fn after_failed_commit_for_test(storage: &Storage) {
    let profile = storage
        .bound_profile_identity()
        .expect("the failed write kept its bound profile");
    let callback = AFTER_FAILED_COMMIT.lock().unwrap().remove(&profile);
    if let Some(callback) = callback {
        callback();
    }
}

async fn settle_deferred_release<F>(
    retry: bool,
    shutdown: &tokio_util::sync::CancellationToken,
    mut attempt: impl FnMut() -> F,
) where
    F: std::future::Future<Output = Result<Result<()>, tokio::task::JoinError>>,
{
    let mut delay = std::time::Duration::from_secs(1);
    let mut reported = None;
    loop {
        let error = match attempt().await {
            Ok(Ok(())) => break,
            Ok(Err(error)) => error,
            Err(error) => {
                anyhow::Error::new(error).context("native reservation release task failed")
            }
        };
        let detail = format!("{error:#}");
        if reported.as_ref() != Some(&detail) {
            tracing::warn!(target: "session.lifecycle", error = %detail, "native reservation release failed");
            reported = Some(detail);
        }
        if !retry {
            break;
        }
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(std::time::Duration::from_secs(60));
    }
}

// The caller retains namespace and operation exclusion on a blocking worker.
pub(crate) struct NativeSessionStore {
    storage: Storage,
    state: Arc<AppState>,
    runtime: tokio::runtime::Handle,
    status_id: Option<String>,
    launch_identity: Option<(String, String, u64, Option<String>)>,
}

#[derive(Debug, thiserror::Error)]
#[error("session history advanced before the stop committed")]
pub(crate) struct StopHistoryAdvanced;

impl NativeSessionStore {
    pub(crate) async fn open_for_launch<Exclusion: Send + 'static>(
        state: Arc<AppState>,
        expected: &Instance,
        exclusion: Exclusion,
    ) -> Result<(Arc<Self>, Exclusion)> {
        let profile = expected.source_profile.clone();
        let id = expected.id.clone();
        let title = expected.title.clone();
        let generation = expected.lifecycle_generation;
        let provider = expected.agent_provider.clone();
        tokio::task::spawn_blocking(move || {
            let mut store = Self::open(state, &profile, Some(id.clone()))?;
            let row = store
                .load()?
                .into_iter()
                .find(|row| row.id == id)
                .ok_or(crate::session::SessionGone)?;
            row.ensure_startable()?;
            anyhow::ensure!(
                row.lifecycle_generation == generation
                    && row.title == title
                    && row.agent_provider == provider
                    && row.is_structured()
                    && row.terminal_handoff.is_none()
                    && row.launch_is_finalized(),
                crate::session::LifecycleReservationError::Superseded
            );
            store.launch_identity = Some((id, title, generation, provider));
            Ok((Arc::new(store), exclusion))
        })
        .await?
    }

    fn validate_launch_identity(&self, rows: &[Instance]) -> Result<()> {
        let Some((id, title, generation, provider)) = &self.launch_identity else {
            return Ok(());
        };
        let row = rows
            .iter()
            .find(|row| &row.id == id)
            .ok_or(crate::session::SessionGone)?;
        row.ensure_startable()?;
        anyhow::ensure!(
            &row.title == title
                && row.lifecycle_generation == *generation
                && &row.agent_provider == provider
                && row.is_structured()
                && row.terminal_handoff.is_none()
                && row.launch_is_finalized(),
            crate::session::LifecycleReservationError::Superseded
        );
        Ok(())
    }

    fn check_source(&self) -> Result<()> {
        ensure_healthy(&self.state)?;
        if let Some((id, _, _, _)) = &self.launch_identity {
            let rows = self.state.instances.blocking_read();
            self.validate_launch_identity(&rows)?;
            anyhow::ensure!(
                rows.iter()
                    .any(|row| &row.id == id && row.source_profile == self.storage.profile()),
                crate::session::LifecycleReservationError::Superseded
            );
        }
        self.storage.verify_bound_profile().map_err(|error| {
            let publication = self.state.publication.blocking_write();
            mark_profile_failure(&self.state, self.storage.profile(), &error, &publication);
            error.context(NativeStoreUnavailable)
        })
    }

    pub(crate) fn open(
        state: Arc<AppState>,
        profile: &str,
        status_id: Option<String>,
    ) -> Result<Self> {
        ensure_healthy(&state)?;
        let storage = match Storage::open(profile, state.file_watch.clone()) {
            Ok(storage) => storage,
            Err(error) => {
                let publication = state.publication.blocking_write();
                mark_profile_failure(&state, profile, &error, &publication);
                return Err(error);
            }
        };
        Ok(Self {
            storage,
            state,
            runtime: tokio::runtime::Handle::current(),
            status_id,
            launch_identity: None,
        })
    }

    pub(crate) fn set_status_id(&mut self, id: String) {
        self.status_id = Some(id);
    }

    pub(crate) fn adopt_runtime_fields(&self, instance: &Instance) -> Result<()> {
        self.update_runtime_fields(instance, |row| {
            super::reload::merge_runtime_fields(instance.clone(), row);
        })
    }

    /// Publish the runtime-only explanation of a status the commit just persisted.
    pub(crate) fn adopt_last_error(&self, instance: &Instance, error: String) -> Result<()> {
        self.update_runtime_fields(instance, |row| row.last_error.set(error))
    }

    /// The caller retains title/lifecycle exclusion through observation and adoption.
    pub(crate) fn adopt_auxiliary_observations(
        &self,
        instance: &Instance,
        observations: impl IntoIterator<Item = crate::session::AuxiliaryObservation>,
    ) -> Result<()> {
        self.update_runtime_fields(instance, |row| {
            for observation in observations {
                if let Some(current) = row
                    .auxiliary
                    .iter_mut()
                    .find(|current| current.target == observation.target)
                {
                    *current = observation;
                } else {
                    row.auxiliary.push(observation);
                }
            }
        })
    }

    pub(crate) fn adopt_agent_observation(
        &self,
        instance: &Instance,
        observation: crate::session::PaneObservation,
    ) -> Result<()> {
        self.update_runtime_fields(instance, |row| row.agent_pane = observation)
    }

    pub(crate) fn refresh_pane_observations(&self, instance: &Instance) -> Result<()> {
        self.check_available()?;
        let panes = match crate::tmux::batch_pane_metadata() {
            Ok(panes) => Some(panes),
            Err(error) => {
                tracing::warn!(target: "server.session_store", session = %instance.id, "post-effect pane observation failed: {error}");
                None
            }
        };
        let legacy_scope = {
            let metadata = self.state.canonical_metadata.blocking_read();
            let rows = self.state.instances.blocking_read();
            super::pane::legacy_tool_scope_for_panes(
                &rows,
                &metadata.raw_tool_names,
                panes.as_ref(),
            )
        };
        self.update_runtime_fields(instance, |row| {
            let metadata = self.state.canonical_metadata.blocking_read();
            let tools = metadata
                .auxiliary_tools
                .get(&row.source_profile)
                .map(Vec::as_slice)
                .unwrap_or_default();
            super::pane::sample_panes(row, tools, panes.as_ref(), legacy_scope.as_ref(), None);
        })
    }

    fn update_runtime_fields(
        &self,
        instance: &Instance,
        update: impl FnOnce(&mut Instance),
    ) -> Result<()> {
        self.check_available()?;
        let _publication = self.state.publication.blocking_write();
        ensure_healthy(&self.state)?;
        let mut rows = self.state.instances.blocking_write();
        let row = rows
            .iter_mut()
            .find(|row| row.id == instance.id)
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            row.lifecycle_generation == instance.lifecycle_generation
                && row.source_profile == instance.source_profile
                && row.title == instance.title,
            crate::session::LifecycleReservationError::Superseded
        );
        update(row);
        self.state
            .mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.state.runtime.request_publish();
        Ok(())
    }

    /// The validator must not run external effects under publication exclusion.
    pub(crate) fn move_instances_to<F>(
        &self,
        target: &Self,
        changes: &[(Instance, Instance)],
        group_move: &crate::session::GroupMovePlan,
        validate_target: F,
    ) -> Result<()>
    where
        F: FnOnce(&[Instance], &mut [Instance]) -> Result<()>,
    {
        self.move_instances_to_with_effect(
            target,
            changes,
            crate::session::ProfileMovePlan {
                group_move,
                merge_complete_post: false,
                account_swap: false,
            },
            validate_target,
            |_| Ok(()),
        )
    }

    pub(crate) fn move_instances_to_with_effect<F, B>(
        &self,
        target: &Self,
        changes: &[(Instance, Instance)],
        profile: crate::session::ProfileMovePlan<'_>,
        validate_target: F,
        before_commit: B,
    ) -> Result<()>
    where
        F: FnOnce(&[Instance], &mut [Instance]) -> Result<()>,
        B: FnOnce(&[Instance]) -> Result<()>,
    {
        anyhow::ensure!(
            Arc::ptr_eq(&self.state, &target.state),
            "profile move belongs to different runtimes"
        );
        ensure_healthy(&self.state)?;
        let reload = self
            .runtime
            .block_on(self.state.session_service.disk_reload_guard());
        let transition = self.storage.acquire_write_transition();
        let publication = self.state.publication.blocking_write();
        ensure_healthy(&self.state)?;
        let unavailable = |error: anyhow::Error| {
            tracing::warn!(target: "server.session_store", source = self.storage.profile(), target = target.storage.profile(), %error, "profile move unavailable");
            *self.state.canonical_health.blocking_write() = error
                .downcast_ref::<super::reload::ReloadFailure>()
                .map(|failure| failure.health.clone())
                .unwrap_or_else(|| crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec![
                        self.storage.profile().to_owned(),
                        target.storage.profile().to_owned(),
                    ],
                });
            self.state.runtime.request_publish();
            error.context(NativeStoreUnavailable)
        };
        let transition = transition.map_err(unavailable)?;
        {
            let metadata = self.state.canonical_metadata.blocking_read();
            for profile in [self.storage.profile(), target.storage.profile()] {
                if !metadata.profiles.iter().any(|item| item.name == profile) {
                    return Err(unavailable(
                        super::reload::ReloadFailure {
                            health: crate::daemon::RuntimeHealth::Degraded {
                                code: crate::daemon::ReloadFailureCode::Metadata,
                                profiles: vec![profile.to_owned()],
                            },
                            source: anyhow::anyhow!(
                                "committed profile is missing from canonical metadata"
                            ),
                        }
                        .into(),
                    ));
                }
            }
        }
        let rejected = std::cell::Cell::new(false);
        let committed = transition
            .move_instances_with_effect_snapshot(
                &self.storage,
                &target.storage,
                changes,
                profile,
                |existing, candidates| {
                    validate_target(existing, candidates).inspect_err(|_| rejected.set(true))
                },
                |candidates| before_commit(candidates).inspect_err(|_| rejected.set(true)),
            )
            .map_err(|error| {
                if rejected.get() || error.is::<crate::session::ProfileMoveRejected>() {
                    error
                } else {
                    unavailable(error)
                }
            })?;
        #[cfg(test)]
        before_adoption_for_test();
        self.runtime
            .block_on(super::reload::adopt_committed_profiles(
                &self.state,
                [
                    (
                        self.storage.profile(),
                        committed.source.0,
                        committed.source.1,
                    ),
                    (
                        target.storage.profile(),
                        committed.target.0,
                        committed.target.1,
                    ),
                ],
                |_| None,
                &reload,
                &publication,
            ))
            .map_err(|error| {
                unavailable(error.into()).context(crate::session::SessionCommitApplied)
            })
    }

    fn run_sandbox_migration(&self, run: impl FnOnce() -> Result<()>) -> Result<()> {
        self.check_available()?;
        run().map_err(|error| {
            if error.is::<NativeStoreUnavailable>()
                || !error
                    .is::<crate::migrations::v027_isolate_sandbox_stores::SandboxCheckpointFailure>(
                    )
            {
                return error;
            }
            let publication = self.state.publication.blocking_write();
            mark_checkpoint_failure(&self.state, self.storage.profile(), &error, &publication);
            error.context(NativeStoreUnavailable)
        })
    }

    fn commit_with_status(
        &self,
        mutation: &mut SessionMutation<'_>,
        status: Option<super::reload::StatusCommit>,
        highest_seq: Option<(&str, u64)>,
    ) -> Result<()> {
        self.check_source()?;
        let reload = self
            .runtime
            .block_on(self.state.session_service.disk_reload_guard());
        let transition = self.storage.acquire_write_transition();
        let publication = self.state.publication.blocking_write();
        ensure_healthy(&self.state)?;
        let transition = match transition {
            Ok(transition) => transition,
            Err(error) => {
                mark_profile_failure(&self.state, self.storage.profile(), &error, &publication);
                return Err(error);
            }
        };
        let mut rejected = false;
        let mut commit = || {
            transition.update_with_snapshot(&self.storage, |rows, groups| {
                self.validate_launch_identity(rows)
                    .and_then(|()| mutation(rows, groups))
                    .inspect_err(|_| rejected = true)
            })
        };
        let result = match highest_seq {
            Some((id, boundary)) => self
                .state
                .acp_supervisor
                .with_sequence_lock(id, |allocated| {
                    let highest = self
                        .state
                        .acp_event_store
                        .highest_seq_checked(id)
                        .context(NativeStoreUnavailable)?;
                    anyhow::ensure!(
                        highest == boundary && allocated <= boundary,
                        StopHistoryAdvanced
                    );
                    commit()
                }),
            None => commit(),
        };
        let ((), rows, groups) = match result {
            Ok(committed) => committed,
            Err(error) => {
                if !rejected
                    && !error.is::<StopHistoryAdvanced>()
                    && !error.is::<NativeStoreUnavailable>()
                {
                    mark_profile_failure(&self.state, self.storage.profile(), &error, &publication);
                }
                #[cfg(test)]
                {
                    // A real reload may heal health before the caller adopts runtime state.
                    // Release exactly the locks the failed commit would drop on return.
                    drop(transition);
                    drop(publication);
                    drop(reload);
                    after_failed_commit_for_test(&self.storage);
                }
                return Err(error);
            }
        };
        #[cfg(test)]
        before_adoption_for_test();
        if let Err(error) = self
            .runtime
            .block_on(super::reload::adopt_committed_profiles(
                &self.state,
                [(self.storage.profile(), rows, groups)],
                |id| status.filter(|_| self.status_id.as_deref() == Some(id)),
                &reload,
                &publication,
            ))
        {
            *self.state.canonical_health.blocking_write() = error.health.clone();
            self.state.runtime.request_publish();
            return Err(anyhow::Error::new(error).context(crate::session::SessionCommitApplied));
        }
        Ok(())
    }

    pub(crate) fn commit_stop_if_highest_seq(
        &self,
        id: &str,
        boundary: u64,
        mutation: &mut SessionMutation<'_>,
    ) -> Result<()> {
        self.commit_with_status(
            mutation,
            Some(super::reload::StatusCommit::Lifecycle),
            Some((id, boundary)),
        )
    }

    pub(crate) fn retire_trash_reservation(&self, id: &str, generation: u64) -> Result<()> {
        self.settle_lifecycle_reservation(id, None, |row| {
            row.retire_trash_reservation_if_owned(generation, crate::time::Timestamp::now());
            Ok(())
        })
    }

    fn settle_lifecycle_reservation(
        &self,
        id: &str,
        lifecycle: Option<crate::session::StorageFlock>,
        settle: impl FnOnce(&mut Instance) -> Result<()>,
    ) -> Result<()> {
        // Cleanup must not depend on canonical adoption health.
        crate::migrations::ensure_schema_supported()?;
        self.storage.verify_bound_profile()?;
        let _lifecycle = match lifecycle {
            Some(lifecycle) => lifecycle,
            None => self.storage.acquire_instance_lifecycle_lock(id)?,
        };
        let reload = self
            .runtime
            .block_on(self.state.session_service.disk_reload_guard());
        let transition = self.storage.acquire_write_transition();
        let publication = self.state.publication.blocking_write();
        let mut status_changed = false;
        let committed = transition.and_then(|transition| {
            self.storage.verify_bound_profile()?;
            transition.update_with_snapshot(&self.storage, |rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
                    let previous = row.status;
                    settle(row)?;
                    status_changed = row.status != previous;
                }
                Ok(())
            })
        });
        let ((), rows, groups) = match committed {
            Ok(committed) => committed,
            Err(error) => {
                mark_profile_failure(&self.state, self.storage.profile(), &error, &publication);
                return Err(error);
            }
        };
        if let Err(error) = self
            .runtime
            .block_on(super::reload::adopt_committed_profiles(
                &self.state,
                [(self.storage.profile(), rows, groups)],
                |changed_id| {
                    (status_changed && changed_id == id)
                        .then_some(super::reload::StatusCommit::Lifecycle)
                },
                &reload,
                &publication,
            ))
        {
            *self.state.canonical_health.blocking_write() = error.health.clone();
            self.state.runtime.request_publish();
            return Err(anyhow::Error::new(error).context(crate::session::SessionCommitApplied));
        }
        Ok(())
    }
}

impl SessionStore for NativeSessionStore {
    fn storage(&self) -> &Storage {
        &self.storage
    }

    fn release_lifecycle_reservation(
        &self,
        id: &str,
        release: crate::session::LifecycleRelease,
        generation: u64,
        lifecycle: Option<crate::session::StorageFlock>,
    ) -> Result<()> {
        if matches!(
            release,
            crate::session::LifecycleRelease::IndeterminateLaunch(_)
        ) {
            self.storage.verify_bound_profile()?;
            let (rows, _) = self.storage.load_complete_with_groups()?;
            if !rows.iter().any(|row| {
                row.id == id
                    && row.lifecycle_reservation_is_owned(
                        crate::session::LifecycleOperation::Launch,
                        generation,
                    )
            }) {
                return Ok(());
            }
        }
        let birth_proven = release.probe_birth()?;
        self.settle_lifecycle_reservation(id, lifecycle, |row| {
            release.apply(row, generation, birth_proven);
            Ok(())
        })
    }

    fn defer_lifecycle_release(
        self,
        id: String,
        release: crate::session::LifecycleRelease,
        generation: u64,
        lifecycle: Option<crate::session::StorageFlock>,
    ) {
        // Retain authority before the caller can release its last lease.
        let namespace = self.state.runtime.active_purge_namespace_lease();
        drop(lifecycle);
        let runtime = self.runtime.clone();
        let work = self.state.runtime.work.clone();
        let shutdown = work.shutdown.clone();
        let _entered = runtime.enter();
        work.spawn("lifecycle reservation release", async move {
            let mut namespace = namespace;
            let source = Arc::new((self, id));
            let retry = matches!(
                release,
                crate::session::LifecycleRelease::IndeterminateLaunch(_)
            );
            settle_deferred_release(retry, &shutdown, || {
                let source = Arc::clone(&source);
                let namespace = namespace.take();
                let release = release.clone();
                async move {
                    let fresh_namespace = if namespace.is_none() {
                        Some(source.0.state.profile_namespace.clone().read_owned().await)
                    } else {
                        None
                    };
                    tokio::task::spawn_blocking(move || {
                        let _namespace = (namespace, fresh_namespace);
                        source
                            .0
                            .release_lifecycle_reservation(&source.1, release, generation, None)
                    })
                    .await
                }
            })
            .await;
        });
    }

    fn load(&self) -> Result<Vec<Instance>> {
        self.check_source()?;
        match self.storage.load_complete_with_groups() {
            Ok((rows, _)) => {
                self.validate_launch_identity(&rows)?;
                Ok(rows)
            }
            Err(error) => {
                let publication = self.state.publication.blocking_write();
                mark_profile_failure(&self.state, self.storage.profile(), &error, &publication);
                Err(error.context(NativeStoreUnavailable))
            }
        }
    }

    fn check_available(&self) -> Result<()> {
        if self.launch_identity.is_some() {
            self.load().map(|_| ())
        } else {
            self.check_source()
        }
    }

    fn configuration(&self, profile: Option<&str>) -> Result<crate::session::config::Config> {
        self.check_available()?;
        let load = || -> Result<crate::session::config::Config> {
            let mut config = match profile {
                Some(profile) => {
                    if profile != self.storage.profile() {
                        Storage::open(profile, self.state.file_watch.clone())?;
                    }
                    crate::session::resolve_config(profile)?
                }
                None => crate::session::config::Config::load()?,
            };
            crate::session::config::profile_config::apply_cityhall_overrides(&mut config);
            Ok(config)
        };
        load().map_err(|error| {
            let publication = self.state.publication.blocking_write();
            if let Some(profile) = profile {
                mark_profile_failure(&self.state, profile, &error, &publication);
            } else {
                *self.state.canonical_health.blocking_write() =
                    crate::daemon::RuntimeHealth::Degraded {
                        code: crate::daemon::ReloadFailureCode::Metadata,
                        profiles: Vec::new(),
                    };
                self.state.runtime.request_publish();
            }
            error.context(NativeStoreUnavailable)
        })
    }

    fn commit(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
        self.commit_with_status(mutation, Some(super::reload::StatusCommit::Lifecycle), None)
    }

    fn commit_launch_ready(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
        self.commit_with_status(
            mutation,
            Some(super::reload::StatusCommit::LaunchReady),
            None,
        )
    }

    fn commit_metadata(&self, mutation: &mut SessionMutation<'_>) -> Result<()> {
        self.commit_with_status(mutation, None, None)
    }

    fn migrate_sandbox_store(
        &self,
        id: &str,
        runtime: &crate::containers::ContainerRuntime,
    ) -> Result<()> {
        let (reporter, _progress) =
            super::runtime::sandbox_reporter(self.state.clone(), id, self.storage.profile());
        let result = self.run_sandbox_migration(|| {
            crate::migrations::migrate_sandbox_store_for_with(id, Some(reporter), self, runtime)
        });
        // Content isolation also retires conversation bindings in this profile.
        match (result, self.commit_metadata(&mut |_, _| Ok(()))) {
            (Err(mut error), Err(commit_error)) => {
                tracing::warn!(
                    target: "server.session_store",
                    session = %id,
                    migration_error = %format_args!("{error:#}"),
                    error = %format_args!("{commit_error:#}"),
                    "post-migration commit failed"
                );
                if !error.is::<NativeStoreUnavailable>() {
                    if let Some(rejection) = commit_error
                        .downcast_ref::<crate::session::LifecycleReservationError>()
                        .filter(|_| !error.is::<crate::session::LifecycleReservationError>())
                    {
                        error = error.context(*rejection);
                    }
                    if let Some(blocked) = commit_error
                        .downcast_ref::<crate::session::StartBlocked>()
                        .filter(|_| !error.is::<crate::session::StartBlocked>())
                    {
                        error = error.context(*blocked);
                    }
                    if commit_error.is::<crate::session::SessionGone>()
                        && !error.is::<crate::session::SessionGone>()
                    {
                        error = error.context(crate::session::SessionGone);
                    }
                    if commit_error.is::<crate::session::SessionCommitApplied>()
                        && !error.is::<crate::session::SessionCommitApplied>()
                    {
                        error = error.context(crate::session::SessionCommitApplied);
                    }
                    if commit_error.is::<NativeStoreUnavailable>()
                        || *self.state.canonical_health.blocking_read()
                            != crate::daemon::RuntimeHealth::Healthy
                    {
                        error = error.context(NativeStoreUnavailable);
                    }
                }
                Err(error)
            }
            (Err(error), Ok(())) => Err(error),
            (Ok(()), committed) => committed,
        }
    }

    fn sandbox_registry_guard(&self) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        Some(
            self.runtime
                .block_on(self.state.session_service.disk_reload_guard()),
        )
    }

    fn commit_sandbox_checkpoint(
        &self,
        checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<'_>,
    ) -> Result<()> {
        ensure_healthy(&self.state)?;
        let prepared = (|| -> Result<_> {
            self.storage.verify_bound_profile()?;
            let prepared = checkpoint.prepare(&self.state.file_watch)?;
            let mut details = std::collections::HashMap::new();
            for storage in prepared.profiles() {
                details.insert(
                    storage.profile().to_owned(),
                    super::reload::load_profile_details(storage.profile()).map_err(|source| {
                        crate::migrations::v027_isolate_sandbox_stores::SandboxCheckpointFailure {
                            profile: Some(storage.profile().to_owned()),
                            source,
                        }
                    })?,
                );
            }
            Ok((prepared, details))
        })();
        let publication = self.state.publication.blocking_write();
        ensure_healthy(&self.state)?;
        let result = (|| -> Result<()> {
            let (prepared, mut details) = prepared?;
            self.storage.verify_bound_profile()?;
            let committed = prepared.commit()?;
            #[cfg(test)]
            before_adoption_for_test();
            self.storage.verify_bound_profile()?;
            let mut metadata = self.state.canonical_metadata.blocking_write();
            let mut current = self.state.instances.blocking_write();
            for profile in &committed {
                anyhow::ensure!(
                    details.contains_key(profile.storage.profile()),
                    "checkpoint metadata is incomplete"
                );
            }
            for profile in committed {
                let name = profile.storage.profile();
                if !metadata.profiles.iter().any(|item| item.name == name) {
                    let details = details
                        .remove(name)
                        .context("checkpoint metadata is incomplete")?;
                    metadata
                        .status_hooks
                        .insert(name.to_owned(), details.status_hooks);
                    metadata
                        .auxiliary_tools
                        .insert(name.to_owned(), details.auxiliary_tools);
                    metadata
                        .raw_tool_names
                        .insert(name.to_owned(), details.raw_tool_names);
                    metadata.profiles.push(crate::daemon::ProfileSnapshot {
                        name: name.to_owned(),
                        description: details.description,
                        groups: Vec::new(),
                        projects: details.projects,
                    });
                }
                super::reload::replace_committed_profiles(
                    &mut current,
                    &mut metadata,
                    [(name, profile.rows, profile.groups)],
                    |_| None,
                )?;
            }
            self.state
                .mutation_epoch
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.state.runtime.request_publish();
            Ok(())
        })();
        result.map_err(|error| {
            mark_checkpoint_failure(&self.state, self.storage.profile(), &error, &publication);
            error.context(NativeStoreUnavailable)
        })
    }

    fn managed_capture_store_is_exclusive(
        &self,
        current: &Instance,
        backend: crate::agents::SessionCaptureBackend,
        current_store: &std::path::Path,
    ) -> Result<bool> {
        ensure_healthy(&self.state)?;
        if !current.is_sandboxed() {
            return Ok(false);
        }
        let check = || -> std::result::Result<bool, super::reload::ReloadFailure> {
            let loaded = super::reload::load_all_profiles(&self.state.file_watch)?;
            let profile_failure = |profile: &str, source| super::reload::ReloadFailure {
                health: crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec![profile.to_owned()],
                },
                source,
            };
            if !loaded
                .metadata
                .profiles
                .iter()
                .any(|profile| profile.name == self.storage.profile())
            {
                return Err(profile_failure(
                    self.storage.profile(),
                    anyhow::anyhow!("capture profile disappeared"),
                ));
            }
            let load_config = |profile: &str| {
                self.configuration(Some(profile))
                    .map_err(|source| profile_failure(profile, source))
            };
            let mut configs = std::collections::HashMap::new();
            configs.insert(self.storage.profile(), load_config(self.storage.profile())?);
            let Some(home) = dirs::home_dir() else {
                return Ok(false);
            };
            let Ok(current_store) = std::fs::canonicalize(current_store) else {
                return Ok(false);
            };
            for peer in &loaded.instances {
                if !peer.is_managed_capture_peer(
                    &current.id,
                    peer.source_profile == self.storage.profile(),
                ) {
                    continue;
                }
                let config = match configs.entry(peer.source_profile.as_str()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(load_config(&peer.source_profile)?)
                    }
                };
                if peer.managed_capture_store_conflicts(backend, &current_store, config, &home) {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        match check() {
            Ok(exclusive) => {
                ensure_healthy(&self.state)?;
                Ok(exclusive)
            }
            Err(error) => {
                if error.source.is::<NativeStoreUnavailable>() {
                    return Err(error.source);
                }
                let _publication = self.state.publication.blocking_write();
                tracing::warn!(target: "server.session_store", %error, "capture ownership unavailable");
                *self.state.canonical_health.blocking_write() = error.health.clone();
                self.state.runtime.request_publish();
                Err(anyhow::Error::new(error).context(NativeStoreUnavailable))
            }
        }
    }
}

fn ensure_healthy(state: &AppState) -> Result<()> {
    anyhow::ensure!(
        *state.canonical_health.blocking_read() == crate::daemon::RuntimeHealth::Healthy,
        NativeStoreUnavailable
    );
    Ok(())
}

fn mark_profile_failure(
    state: &AppState,
    profile: &str,
    error: &anyhow::Error,
    _publication: &tokio::sync::RwLockWriteGuard<'_, ()>,
) {
    tracing::warn!(target: "server.session_store", profile, %error, "session store unavailable");
    *state.canonical_health.blocking_write() = crate::daemon::RuntimeHealth::Degraded {
        code: crate::daemon::ReloadFailureCode::ProfileData,
        profiles: vec![profile.to_owned()],
    };
    state.runtime.request_publish();
}

fn mark_checkpoint_failure(
    state: &AppState,
    profile: &str,
    error: &anyhow::Error,
    publication: &tokio::sync::RwLockWriteGuard<'_, ()>,
) {
    if let Some(failure) = error
        .downcast_ref::<crate::migrations::v027_isolate_sandbox_stores::SandboxCheckpointFailure>(
    ) {
        tracing::warn!(target: "server.session_store", %error, "sandbox registry unavailable");
        *state.canonical_health.blocking_write() = crate::daemon::RuntimeHealth::Degraded {
            code: if failure.profile.is_some() {
                crate::daemon::ReloadFailureCode::ProfileData
            } else {
                crate::daemon::ReloadFailureCode::Metadata
            },
            profiles: failure.profile.iter().cloned().collect(),
        };
        state.runtime.request_publish();
    } else {
        mark_profile_failure(state, profile, error, publication);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deferred_indeterminate_release_retries_after_worker_panics() {
        let shutdown = tokio_util::sync::CancellationToken::new();
        for retry in [false, true] {
            let mut attempts = 0;
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                settle_deferred_release(retry, &shutdown, || {
                    attempts += 1;
                    let n = attempts;
                    async move {
                        tokio::task::spawn_blocking(move || {
                            assert_ne!(n, 1, "release worker panicked before settlement");
                            Ok(())
                        })
                        .await
                    }
                }),
            )
            .await
            .unwrap();
            assert_eq!(attempts, if retry { 2 } else { 1 });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_indeterminate_release_caps_retry_delays() {
        use std::time::Duration;
        use tokio::time::Instant;

        let shutdown = tokio_util::sync::CancellationToken::new();
        let mut previous = Instant::now();
        let mut elapsed_secs = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(300),
            settle_deferred_release(true, &shutdown, || {
                let now = Instant::now();
                elapsed_secs.push((now - previous).as_secs());
                previous = now;
                let result = if elapsed_secs.len() == 9 {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("release not settled"))
                };
                std::future::ready(Ok(result))
            }),
        )
        .await
        .unwrap();
        assert_eq!(elapsed_secs, [0, 1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn runtime_adoption_retains_pi_capture_after_probe_path_changes() {
        use crate::session::poller::{PollerSpawn, SessionPoller};
        use std::sync::Mutex;
        use std::time::Duration;

        crate::tmux::test_helpers::require_tmux!();
        let root = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(2);
        let file_watch = crate::file_watch::FileWatchService::new().unwrap();
        let sid = "01a05234-8889-72e2-a7c9-7ebc27b25b78";
        for relaunch in [false, true] {
            for offer in ["empty", "stopped", "running", "foreign-empty"] {
                let mut row = Instance::new("pi adoption", root.path().to_str().unwrap());
                row.source_profile = "test".into();
                row.tool = "pi".into();
                row.agent_session_id = Some(sid.into());
                row.mark_pi_extension_launched_for_test();
                // This legacy capture fixture asserts metadata continuity, not Native authority.
                assert!(row.active_execution.is_none());
                let generation = row.lifecycle_generation;
                let source = row.pi_sidecar_source().unwrap();
                let directory = crate::hooks::ensure_instance_dir_path(&row.id).unwrap();
                std::fs::write(directory.join("session_id"), format!("{sid}\n")).unwrap();
                let paths: Vec<_> = ["before", "during", "after"]
                    .into_iter()
                    .map(|phase| {
                        let path = root.path().join(phase).join(format!("{phase}_{sid}.jsonl"));
                        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                        std::fs::write(
                            &path,
                            format!("{{\"type\":\"session\",\"id\":\"{sid}\"}}\n"),
                        )
                        .unwrap();
                        path.canonicalize().unwrap().to_string_lossy().into_owned()
                    })
                    .collect();
                std::fs::write(directory.join("session_path"), &paths[0]).unwrap();
                row.pi_session_path = Some(paths[0].clone());
                let tmux = row.tmux_session().unwrap();
                let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux.name());
                tmux.create(root.path().to_str().unwrap(), Some("exec cat"), "test")
                    .unwrap();
                let spawn = || {
                    let mut poller = SessionPoller::new(tmux.name().into(), "pi".into(), None);
                    let read = crate::session::capture::pi_sidecar_poll_fn(
                        row.id.clone(),
                        source.clone(),
                        None,
                    );
                    assert_eq!(
                        poller.start_observations(
                            row.id.clone(),
                            Box::new(move |_| read()),
                            Box::new(|_| {}),
                            None,
                        ),
                        PollerSpawn::Spawned
                    );
                    poller
                        .wait_for_observation_for_test(Duration::from_secs(10))
                        .unwrap();
                    assert!(poller.pending_observation_matches(|observation| {
                        observation.sid == sid
                            && observation.pi_session_path.as_ref() == Some(&paths[0])
                    }));
                    Arc::new(Mutex::new(poller))
                };
                let mut started = row.clone();
                let offered = matches!(offer, "stopped" | "running").then(spawn);
                if offer == "stopped" {
                    offered.as_ref().unwrap().lock().unwrap().stop();
                }
                started.capture_poller.set_handle(offered.clone());
                let canonical = spawn();
                let blocker = (offer != "running").then(spawn);
                // Both real observer threads occupy the private budget. Let the production
                // repair path produce a real backoff before installing the canonical watcher.
                assert!(!row.reconcile_capture_poller(&crate::tmux::LiveSessionSnapshot::new()));
                assert_eq!(row.capture_poller.repair().deferrals(), 1);
                let canonical_pacing = row.capture_poller.repair().clone();
                if let Some(blocker) = blocker {
                    blocker.lock().unwrap().stop();
                }
                row.capture_poller.set_handle(Some(canonical.clone()));
                let before = started.clone();
                if offer == "foreign-empty" {
                    started.tool = "claude".into();
                }
                crate::server::test_support::seed_instances_on_disk_for_test(
                    "test",
                    vec![row.clone()],
                );
                let watcher = file_watch.clone();
                let state = crate::server::test_support::build_test_app_state_configured(
                    vec![row],
                    move |state| state.file_watch = watcher,
                );
                crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;

                // The real Pi publisher changes its path after the launch snapshot was captured.
                std::fs::write(directory.join("session_path"), &paths[1]).unwrap();
                canonical
                    .lock()
                    .unwrap()
                    .wait_for_observation_for_test(Duration::from_secs(10))
                    .unwrap();
                let publish = state.clone();
                tokio::task::spawn_blocking(move || {
                    let store = NativeSessionStore::open(publish, "test", Some(started.id.clone()))
                        .unwrap();
                    if relaunch {
                        store
                            .update_runtime_fields(&started, |row| {
                                row.merge_post_restart_with_baseline(&before, &started)
                            })
                            .unwrap();
                    } else {
                        store.adopt_runtime_fields(&started).unwrap();
                    }
                })
                .await
                .unwrap();
                let expected = if offer == "running" {
                    offered.as_ref().unwrap()
                } else {
                    &canonical
                };
                let retained = {
                    let rows = state.instances.read().await;
                    let row = &rows[0];
                    assert_eq!(row.lifecycle_generation, generation);
                    assert!(row.active_execution.is_none());
                    assert_eq!(row.agent_session_id.as_deref(), Some(sid));
                    assert_eq!(row.tool, "pi");
                    if offer == "running" && !relaunch {
                        assert_eq!(row.capture_poller.repair().deferrals(), 0);
                    } else {
                        assert_eq!(row.capture_poller.repair(), &canonical_pacing);
                    }
                    row.capture_poller.handle().unwrap().clone()
                };
                assert!(
                    Arc::ptr_eq(&retained, expected),
                    "relaunch={relaunch} offer={offer}"
                );
                assert!(retained.lock().unwrap().is_running());
                // Queue a second real path after adoption; no injected result or timing sleep.
                if offer == "running" {
                    retained
                        .lock()
                        .unwrap()
                        .wait_for_observation_for_test(Duration::from_secs(10))
                        .unwrap();
                }
                std::fs::write(directory.join("session_path"), &paths[2]).unwrap();
                {
                    let mut poller = retained.lock().unwrap();
                    poller
                        .wait_for_observation_for_test(Duration::from_secs(10))
                        .unwrap();
                    assert!(poller.pending_observation_matches(|observation| {
                        observation.sid == sid
                            && observation.pi_session_path.as_ref() == Some(&paths[2])
                            && observation.execution.is_none()
                    }));
                }
                canonical.lock().unwrap().stop();
                if let Some(offered) = offered {
                    offered.lock().unwrap().stop();
                }
            }
        }
    }

    /// A status-bound store's commit takes the row's status from disk, as the Stop commit must; a
    /// metadata commit keeps the live one, so a Retry's sandbox commit leaves its `Starting`.
    #[tokio::test]
    #[serial_test::serial]
    async fn only_a_status_commit_writes_the_stored_status_over_the_live_row() {
        use crate::session::{Status, View};
        let _home = crate::session::test_support::isolate_app_dir();
        for (case, metadata, want) in [
            ("lifecycle", false, Status::Idle),
            ("metadata", true, Status::Starting),
        ] {
            let mut row = Instance::new("status commit", "/tmp");
            row.source_profile = "default".into();
            row.view = View::Structured;
            row.status = Status::Idle;
            let id = row.id.clone();
            Storage::new_unwatched("default")
                .unwrap()
                .update(|rows, _| {
                    *rows = vec![row.clone()];
                    Ok(())
                })
                .unwrap();
            let mut live = row.clone();
            live.status = Status::Starting;
            let state = crate::server::test_support::build_test_app_state(vec![live]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let committer = state.clone();
            tokio::task::spawn_blocking(move || {
                let native = NativeSessionStore::open(committer, "default", Some(id)).unwrap();
                let mut rename = |rows: &mut Vec<Instance>, _: &mut Vec<crate::session::Group>| {
                    rows[0].title = "renamed".into();
                    Ok(())
                };
                if metadata {
                    native.commit_metadata(&mut rename)
                } else {
                    native.commit(&mut rename)
                }
            })
            .await
            .unwrap()
            .unwrap();
            let rows = state.instances.read().await;
            assert_eq!(
                (rows[0].status, rows[0].title.as_str()),
                (want, "renamed"),
                "{case}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn creation_boundary_preserves_negotiated_acp_capability() {
        use crate::acp::{protocol::AcpBroadcastFrame, Event};
        use crate::session::{Status, View};
        let _home = crate::session::test_support::isolate_app_dir();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                for (initial, capable) in [(None, true), (Some(true), false)] {
                    let mut row = Instance::new("capability race", "/tmp");
                    row.source_profile = "default".into();
                    row.tool = "claude".into();
                    row.view = View::Structured;
                    row.status = Status::Starting;
                    row.lifecycle_generation = 7;
                    row.acp_load_session_capable = initial;
                    let id = row.id.clone();
                    Storage::new_unwatched("default")
                        .unwrap()
                        .update(|rows, _| {
                            *rows = vec![row.clone()];
                            Ok(())
                        })
                        .unwrap();
                    let state = crate::server::test_support::build_test_app_state(vec![row]);
                    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
                    let generation = state.acp_supervisor.test_insert_worker(&id).await;
                    let listener =
                        tokio::spawn(super::super::acp_events::acp_event_listener(state.clone()));
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while state.acp_events_tx.receiver_count() == 0 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    assert_eq!(state.acp_events_tx.receiver_count(), 1);
                    let (entered, observed) = tokio::sync::oneshot::channel();
                    let (release, blocked) = std::sync::mpsc::channel();
                    let producer_state = state.clone();
                    let producer_id = id.clone();
                    let native = tokio::task::spawn_blocking(move || {
                        let native =
                            NativeSessionStore::open(producer_state, "default", Some(producer_id))
                                .unwrap();
                        before_next_adoption_for_test(move || {
                            entered.send(()).unwrap();
                            blocked
                                .recv_timeout(std::time::Duration::from_secs(10))
                                .unwrap();
                        });
                        Arc::new(native)
                    })
                    .await
                    .unwrap();
                    let finalizer_state = state.clone();
                    let finalizer_id = id.clone();
                    let finalizer = tokio::spawn(async move {
                        super::super::session_spawn::finish_structured_launch(
                            &finalizer_state,
                            native,
                            &finalizer_id,
                            7,
                            Ok(()),
                        )
                        .await
                    });
                    tokio::time::timeout(std::time::Duration::from_secs(10), observed)
                        .await
                        .unwrap()
                        .unwrap();
                    state
                        .acp_events_tx
                        .send(AcpBroadcastFrame {
                            session_id: id.clone(),
                            seq: 1,
                            event: Arc::new(Event::PromptCapabilities {
                                image: false,
                                audio: false,
                                embedded_context: false,
                                load_session: Some(capable),
                                steering: false,
                            }),
                            worker_generation: Some(generation),
                            sidebar_status: None,
                        })
                        .unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while !state.acp_events_tx.is_empty() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    let during = state.instances.read().await[0].acp_load_session_capable;
                    release.send(()).unwrap();
                    finalizer.await.unwrap().unwrap();
                    assert_eq!(during, initial);
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                        while state.instances.read().await[0].acp_load_session_capable
                            != Some(capable)
                        {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    listener.abort();
                    let _ = listener.await;
                }
            });
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn created_launch_readiness_preserves_an_admitted_turn_and_newer_generation() {
        use crate::acp::{protocol::AcpBroadcastFrame, Event};
        use crate::session::{LifecycleReservationError, Status, View};
        let _home = crate::session::test_support::isolate_app_dir();
        for active in [false, true] {
            let mut row = Instance::new("handshake race", "/tmp");
            row.source_profile = "default".into();
            row.view = View::Structured;
            row.status = Status::Starting;
            row.lifecycle_generation = 7;
            let id = row.id.clone();
            let storage = Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    *rows = vec![row.clone()];
                    Ok(())
                })
                .unwrap();
            let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let listener =
                tokio::spawn(super::super::acp_events::acp_event_listener(state.clone()));
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while state.acp_events_tx.receiver_count() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let (committed, observed) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let producer_state = state.clone();
            let mut launching = row.clone();
            let producer = tokio::task::spawn_blocking(move || {
                let native =
                    NativeSessionStore::open(producer_state, "default", Some(launching.id.clone()))
                        .unwrap();
                before_next_adoption_for_test(move || {
                    committed.send(()).unwrap();
                    blocked
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                });
                launching.commit_created_launch(&native, 7, Status::Idle)
            });
            tokio::time::timeout(std::time::Duration::from_secs(10), observed)
                .await
                .unwrap()
                .unwrap();
            if active {
                let event = Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    text: "hold this turn".into(),
                    attachments: vec![],
                    prompt_id: None,
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                };
                state.acp_event_store.record(&id, 1, &event).unwrap();
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        session_id: id.clone(),
                        seq: 1,
                        event: Arc::new(event),
                        worker_generation: None,
                        sidebar_status: None,
                    })
                    .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while state.instances.read().await[0].status != Status::Running {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(
                    state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .turn_active
                );
            }
            release.send(()).unwrap();
            producer.await.unwrap().unwrap();
            assert_eq!(
                state.instances.read().await[0].status,
                if active {
                    Status::Running
                } else {
                    Status::Idle
                },
            );
            if active {
                assert!(
                    state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .turn_active
                );
                let event = Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                };
                state.acp_event_store.record(&id, 2, &event).unwrap();
                let sidebar_status = state.acp_control_cache.apply_if_cached(&id, 2, &event);
                state
                    .acp_events_tx
                    .send(AcpBroadcastFrame {
                        session_id: id.clone(),
                        seq: 2,
                        event: Arc::new(event),
                        worker_generation: None,
                        sidebar_status,
                    })
                    .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while state.instances.read().await[0].status != Status::Idle {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(
                    !state
                        .session_service
                        .fold_control_state(&id)
                        .await
                        .turn_active
                );
            }
            listener.abort();
            let _ = listener.await;
            storage
                .update(|rows, _| {
                    rows[0].lifecycle_generation = 8;
                    rows[0].status = Status::Stopped;
                    Ok(())
                })
                .unwrap();
            {
                let mut rows = state.instances.write().await;
                rows[0].lifecycle_generation = 8;
                rows[0].status = Status::Stopped;
            }
            let error = tokio::task::spawn_blocking(move || {
                let native = NativeSessionStore::open(state, "default", Some(id)).unwrap();
                row.commit_created_launch(&native, 7, Status::Idle)
            })
            .await
            .unwrap()
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<LifecycleReservationError>(),
                Some(&LifecycleReservationError::Superseded)
            );
            let persisted = storage.load().unwrap();
            assert_eq!(persisted[0].lifecycle_generation, 8);
            assert_eq!(persisted[0].status, Status::Stopped);
        }
    }

    #[test]
    #[serial_test::serial]
    fn native_profile_adoption_keeps_acknowledged_queue_updates() {
        let _home = crate::session::test_support::isolate_app_dir();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                for moving in [false, true] {
                    let mut row = Instance::new("queue race", "/tmp");
                    row.source_profile = "default".into();
                    row.view = crate::session::View::Structured;
                    let id = row.id.clone();
                    let storage = Storage::new_unwatched("default").unwrap();
                    storage
                        .update(|rows, _| {
                            *rows = vec![row.clone()];
                            Ok(())
                        })
                        .unwrap();
                    if moving {
                        Storage::new_unwatched("target")
                            .unwrap()
                            .update(|rows, _| {
                                rows.clear();
                                Ok(())
                            })
                            .unwrap();
                    }
                    let state = crate::server::test_support::build_test_app_state(vec![row]);
                    crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
                    let (entered, observed) = tokio::sync::oneshot::channel();
                    let (unblock, blocked) = std::sync::mpsc::channel();
                    let holder = tokio::task::spawn_blocking(move || {
                        entered.send(()).unwrap();
                        blocked
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .unwrap();
                    });
                    observed.await.unwrap();
                    let (committed, snapshot) = tokio::sync::oneshot::channel();
                    let (adopt, adoption) = std::sync::mpsc::channel();
                    let (finished, done) = tokio::sync::oneshot::channel();
                    let producer_state = state.clone();
                    let runtime = tokio::runtime::Handle::current();
                    let producer = std::thread::spawn(move || {
                        let _runtime = runtime.enter();
                        BEFORE_ADOPTION.set(Some(Box::new(move || {
                            committed.send(()).unwrap();
                            adoption
                                .recv_timeout(std::time::Duration::from_secs(10))
                                .unwrap();
                        })));
                        let before = producer_state.instances.blocking_read()[0].clone();
                        let native =
                            NativeSessionStore::open(producer_state.clone(), "default", None)
                                .unwrap();
                        let result = if moving {
                            let target =
                                NativeSessionStore::open(producer_state, "target", None).unwrap();
                            let mut after = before.clone();
                            after.source_profile = "target".into();
                            native.move_instances_to(
                                &target,
                                &[(before, after)],
                                &crate::session::GroupMovePlan::single("", ""),
                                |_, _| Ok(()),
                            )
                        } else {
                            (&native as &dyn SessionStore).update(|rows, _| {
                                rows[0].pin();
                                Ok(())
                            })
                        };
                        BEFORE_ADOPTION.set(None);
                        finished.send(result).unwrap();
                    });
                    snapshot.await.unwrap();
                    let enqueue = state.session_service.enqueue_prompt(
                        &id,
                        "A".into(),
                        "first".into(),
                        vec![],
                        None,
                        crate::server::session_service::QueueSender::default(),
                    );
                    tokio::pin!(enqueue);
                    assert!(futures_util::poll!(&mut enqueue).is_pending());
                    adopt.send(()).unwrap();
                    done.await.unwrap().unwrap();
                    producer.join().unwrap();
                    unblock.send(()).unwrap();
                    holder.await.unwrap();
                    assert_eq!(enqueue.await.unwrap().seq, 0);
                    assert_eq!(
                        state
                            .session_service
                            .enqueue_prompt(
                                &id,
                                "B".into(),
                                "second".into(),
                                vec![],
                                None,
                                crate::server::session_service::QueueSender::default()
                            )
                            .await
                            .unwrap()
                            .seq,
                        1
                    );
                    let memory = state.instances.read().await;
                    let fresh = Storage::open_unwatched(if moving { "target" } else { "default" })
                        .unwrap()
                        .load()
                        .unwrap();
                    for row in [&memory[0], &fresh[0]] {
                        assert_eq!(
                            row.queued_prompts
                                .iter()
                                .map(|prompt| prompt.id.as_str())
                                .collect::<Vec<_>>(),
                            ["A", "B"]
                        );
                    }
                    if moving {
                        assert!(storage.load().unwrap().is_empty());
                    }
                }
            });
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn prompt_touch_preserves_live_structured_status_and_idle_clock() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        for status in [
            crate::session::Status::Running,
            crate::session::Status::Waiting,
        ] {
            let mut row = Instance::new("live structured", "/tmp");
            row.source_profile = "default".into();
            row.view = crate::session::View::Structured;
            let prior_access = crate::time::Timestamp::now() - crate::time::Duration::days(2);
            row.last_accessed_at = Some(prior_access);
            row.idle_entered_at =
                Some(crate::time::Timestamp::now() - crate::time::Duration::hours(3));
            let storage = Storage::new_unwatched("default")?;
            storage.update(|rows, _| {
                *rows = vec![row.clone()];
                Ok(())
            })?;
            row.status = status;
            row.idle_entered_at =
                Some(crate::time::Timestamp::now() - crate::time::Duration::minutes(7));
            row.plugin_revival_pending = true;
            row.last_error.set("live diagnostic");
            let idle = row.idle_entered_at;
            let id = row.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![row]);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let mut transitions = state.status_tx.subscribe();
            assert!(matches!(
                state
                    .session_service
                    .touch_and_wake_on_prompt(&id, false)
                    .await,
                crate::server::session_service::PromptTouch::Touched { .. }
            ));
            let rows = state.instances.read().await;
            assert_eq!(rows[0].status, status);
            assert_eq!(rows[0].idle_entered_at, idle);
            assert_eq!(rows[0].last_error.as_deref(), Some("live diagnostic"));
            assert!(rows[0].plugin_revival_pending);
            assert!(matches!(
                transitions.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
            let persisted = storage.load()?;
            assert_eq!(persisted[0].status, crate::session::Status::Idle);
            assert!(persisted[0].last_accessed_at > Some(prior_access));
        }
        Ok(())
    }

    async fn profile_move_fixture(
        read_only: bool,
        cityhall: bool,
    ) -> Result<(Storage, Storage, Arc<AppState>, Instance)> {
        let source = Storage::new_unwatched("source")?;
        let target = Storage::new_unwatched("target")?;
        let mut moving = Instance::new("moving", "/tmp/native-moving");
        moving.source_profile = "source".into();
        moving.group_path = "team/sub".into();
        moving.status = crate::session::Status::Stopped;
        let mut source_peer = Instance::new("source peer", "/tmp/native-source-peer");
        source_peer.status = crate::session::Status::Stopped;
        let mut target_peer = Instance::new("target peer", "/tmp/native-target-peer");
        target_peer.status = crate::session::Status::Stopped;
        source.update(|rows, groups| {
            rows.extend([moving.clone(), source_peer]);
            let mut team = crate::session::Group::new("team", "team");
            team.collapsed = true;
            groups.extend([team, crate::session::Group::new("sub", "team/sub")]);
            Ok(())
        })?;
        target.update(|rows, groups| {
            rows.push(target_peer);
            groups.push(crate::session::Group::new("target empty", "target empty"));
            Ok(())
        })?;
        let loaded =
            super::super::reload::load_all_profiles(&crate::file_watch::FileWatchService::noop())?;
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
        state
            .instances
            .write()
            .await
            .iter_mut()
            .find(|row| row.id == moving.id)
            .unwrap()
            .status = crate::session::Status::Running;
        Ok((source, target, state, moving))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_group_route_reflects_subtrees_and_empty_groups() -> Result<()> {
        use tower::ServiceExt;
        let _home = crate::session::test_support::isolate_app_dir();
        let (_, _, state, moving) = profile_move_fixture(false, false).await?;
        let app = crate::server::test_support::build_router_for_test(state.clone());
        for (from_profile, from, to_profile, to, row_path) in [
            ("source", "team", "target", "moved", "moved/sub"),
            ("target", "moved", "target", "renamed", "renamed/sub"),
            (
                "target",
                "target empty",
                "source",
                "empty moved",
                "renamed/sub",
            ),
        ] {
            let before = state.runtime.publish(&state).await?;
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("PATCH")
                        .uri("/api/groups")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .header(
                            crate::daemon::RUNTIME_EPOCH_HEADER,
                            &before.value.cursor.epoch,
                        )
                        .extension(axum::extract::ConnectInfo(
                            crate::server::peer::ConnectionPeer::UnixOwner {
                                uid: nix::unistd::geteuid().as_raw(),
                            },
                        ))
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "source": {"profile": from_profile, "path": from},
                                "target": {"profile": to_profile, "path": to},
                            })
                            .to_string(),
                        ))?,
                )
                .await?;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let after = state.runtime.publish(&state).await?;
            assert_eq!(
                response.headers()[crate::daemon::RUNTIME_REVISION_HEADER],
                after.value.cursor.revision.to_string()
            );
            let row = after
                .value
                .contents
                .sessions
                .iter()
                .find(|row| row.id == moving.id)
                .unwrap();
            assert_eq!(row.group_path, row_path);
            assert_eq!(row.profile, "target");
            let source = after
                .value
                .contents
                .profiles
                .iter()
                .find(|profile| profile.name == from_profile)
                .unwrap();
            assert!(!source.groups.iter().any(|group| group.path == from));
            let target = after
                .value
                .contents
                .profiles
                .iter()
                .find(|profile| profile.name == to_profile)
                .unwrap();
            assert!(target.groups.iter().any(|group| group.path == to));
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_group_route_preserves_policy_and_rejects_empty_paths() -> Result<()> {
        use tower::ServiceExt;
        for (read_only, cityhall, structured, mixed, target_profile, target_path, expected) in [
            (true, false, false, false, "source", "renamed", 403),
            (false, true, false, false, "source", "renamed", 403),
            (false, true, true, false, "target", "renamed", 403),
            (false, true, true, true, "source", "renamed", 403),
            (false, true, true, false, "source", "renamed", 200),
            (false, false, false, false, "source", "", 400),
            (false, false, false, false, "source", "duplicate IDs", 409),
            (
                false,
                false,
                false,
                false,
                "source",
                crate::session::TRASH_SECTION_PATH,
                400,
            ),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (source, _, state, moving) = profile_move_fixture(read_only, cityhall).await?;
            source.update(|rows, _| {
                if structured {
                    rows.iter_mut()
                        .find(|row| row.id == moving.id)
                        .unwrap()
                        .view = crate::session::View::Structured;
                }
                if mixed {
                    let mut hidden = Instance::new("hidden terminal", "/tmp/hidden-terminal");
                    hidden.group_path = "team/hidden".into();
                    hidden.trash();
                    rows.push(hidden);
                }
                if target_path == "duplicate IDs" {
                    rows.push(rows.iter().find(|row| row.id == moving.id).unwrap().clone());
                }
                Ok(())
            })?;
            let before = std::fs::read(source.sessions_path())?;
            let snapshot = state.runtime.publish(&state).await?;
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                crate::server::test_support::build_router_for_test(state.clone()).oneshot(
                    axum::http::Request::builder()
                        .method("PATCH")
                        .uri("/api/groups")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .header(
                            crate::daemon::RUNTIME_EPOCH_HEADER,
                            &snapshot.value.cursor.epoch,
                        )
                        .extension(axum::extract::ConnectInfo(
                            crate::server::peer::ConnectionPeer::UnixOwner {
                                uid: nix::unistd::geteuid().as_raw(),
                            },
                        ))
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "source": {"profile": "source", "path": "team"},
                                "target": {"profile": target_profile, "path": target_path},
                            })
                            .to_string(),
                        ))?,
                ),
            )
            .await??;
            assert_eq!(response.status().as_u16(), expected);
            if expected != 200 {
                assert_eq!(std::fs::read(source.sessions_path())?, before);
            } else {
                assert_eq!(
                    source
                        .load()?
                        .iter()
                        .find(|row| row.id == moving.id)
                        .unwrap()
                        .group_path,
                    "renamed/sub"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_group_metadata_enforces_read_only_and_member_ownership() -> Result<()> {
        use tower::ServiceExt;
        for (read_only, cityhall, structured) in [
            (true, false, false),
            (false, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (source, _, state, moving) = profile_move_fixture(read_only, cityhall).await?;
            if structured {
                source.update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == moving.id)
                        .unwrap()
                        .view = crate::session::View::Structured;
                    Ok(())
                })?;
            }
            let snapshot = state.runtime.publish(&state).await?;
            let app = crate::server::test_support::build_router_for_test(state.clone());
            for (method, route, body, expected) in [
                (
                    "POST",
                    "/api/groups",
                    serde_json::json!({"profile": "source", "path": "created"}),
                    if read_only { 403 } else { 201 },
                ),
                (
                    "PATCH",
                    "/api/groups/collapse",
                    serde_json::json!({"group": {"profile": "source", "path": "team"}, "collapsed": false}),
                    if read_only || (cityhall && !structured) {
                        403
                    } else {
                        200
                    },
                ),
                (
                    "DELETE",
                    "/api/groups",
                    serde_json::json!({"group": {"profile": "source", "path": "team"}, "mode": "keep_sessions"}),
                    if read_only || (cityhall && !structured) {
                        403
                    } else {
                        200
                    },
                ),
            ] {
                let path = source.sessions_path().with_file_name("groups.json");
                let before = std::fs::read(&path)?;
                let response = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .method(method)
                            .uri(route)
                            .header("host", "localhost")
                            .header("content-type", "application/json")
                            .header(
                                crate::daemon::RUNTIME_EPOCH_HEADER,
                                &snapshot.value.cursor.epoch,
                            )
                            .extension(axum::extract::ConnectInfo(
                                crate::server::peer::ConnectionPeer::UnixOwner {
                                    uid: nix::unistd::geteuid().as_raw(),
                                },
                            ))
                            .body(axum::body::Body::from(body.to_string()))?,
                    )
                    .await?;
                assert_eq!(response.status().as_u16(), expected);
                if expected == 403 {
                    assert_eq!(std::fs::read(path)?, before);
                } else {
                    let reflected = state.runtime.publish(&state).await?;
                    let profile = reflected
                        .value
                        .contents
                        .profiles
                        .iter()
                        .find(|profile| profile.name == "source")
                        .unwrap();
                    let name = if method == "POST" { "created" } else { "team" };
                    if method == "DELETE" {
                        assert!(!profile.groups.iter().any(|group| group.path == name));
                        assert!(reflected
                            .value
                            .contents
                            .sessions
                            .iter()
                            .find(|row| row.id == moving.id)
                            .unwrap()
                            .group_path
                            .is_empty());
                    } else {
                        let group = profile
                            .groups
                            .iter()
                            .find(|group| group.path == name)
                            .unwrap();
                        if method == "PATCH" {
                            assert!(!group.collapsed);
                        }
                    }
                    assert_eq!(
                        response.headers()[crate::daemon::RUNTIME_REVISION_HEADER],
                        reflected.value.cursor.revision.to_string()
                    );
                }
            }
        }
        Ok(())
    }

    /// `POST /api/groups` with `sessions` creates the Group and moves them in one commit,
    /// and refuses, leaving storage untouched, when none is named, one is missing or in the
    /// Trash, or policy forbids it.
    #[tokio::test]
    #[serial_test::serial]
    async fn native_group_create_moves_its_sessions_in_one_commit() -> Result<()> {
        use axum::http::StatusCode;
        use tower::ServiceExt;
        // (case, read-only, CityHall, moving is structured, peer is trashed, path, members,
        // status, error code)
        type Case = (
            &'static str,
            bool,
            bool,
            bool,
            bool,
            &'static str,
            &'static [&'static str],
            StatusCode,
            Option<&'static str>,
        );
        let cases: [Case; 9] = [
            (
                "read-only",
                true,
                false,
                false,
                false,
                "created",
                &["moving"],
                StatusCode::FORBIDDEN,
                Some("read_only"),
            ),
            (
                "CityHall terminal",
                false,
                true,
                false,
                false,
                "created",
                &["moving"],
                StatusCode::FORBIDDEN,
                None,
            ),
            (
                "CityHall structured",
                false,
                true,
                true,
                false,
                "created",
                &["moving"],
                StatusCode::CREATED,
                None,
            ),
            (
                "no session",
                false,
                false,
                false,
                false,
                "created",
                &[],
                StatusCode::BAD_REQUEST,
                Some("group_sessions_required"),
            ),
            (
                "a missing member keeps the valid one in place",
                false,
                false,
                false,
                false,
                "created",
                &["moving", "missing"],
                StatusCode::NOT_FOUND,
                None,
            ),
            (
                "a trashed member keeps the valid one in place",
                false,
                false,
                false,
                true,
                "created",
                &["moving", "peer"],
                StatusCode::CONFLICT,
                Some("session_trashed"),
            ),
            (
                "existing group",
                false,
                false,
                false,
                false,
                "team",
                &["moving"],
                StatusCode::CONFLICT,
                None,
            ),
            (
                "distinct members move together",
                false,
                false,
                false,
                false,
                "created",
                &["moving", "peer"],
                StatusCode::CREATED,
                None,
            ),
            (
                "a repeated member moves once",
                false,
                false,
                false,
                false,
                "created",
                &["moving", "moving"],
                StatusCode::CREATED,
                None,
            ),
        ];
        for (name, read_only, cityhall, structured, trashed, path, members, expected, code) in cases
        {
            let _home = crate::session::test_support::isolate_app_dir();
            let (source, _, state, moving) = profile_move_fixture(read_only, cityhall).await?;
            let peer = source
                .load_with_groups()?
                .0
                .into_iter()
                .find(|row| row.id != moving.id)
                .unwrap()
                .id;
            source.update(|rows, _| {
                for row in rows.iter_mut() {
                    if structured && row.id == moving.id {
                        row.view = crate::session::View::Structured;
                    }
                    if trashed && row.id == peer {
                        row.trashed_at = Some(crate::time::Timestamp::now());
                    }
                }
                Ok(())
            })?;
            let snapshot = state.runtime.publish(&state).await?;
            let ids: Vec<&str> = members
                .iter()
                .map(|member| match *member {
                    "moving" => moving.id.as_str(),
                    "peer" => peer.as_str(),
                    other => other,
                })
                .collect();
            let body = serde_json::json!({"profile": "source", "path": path, "sessions": ids});
            let groups = source.sessions_path().with_file_name("groups.json");
            let before = (
                std::fs::read(source.sessions_path())?,
                std::fs::read(&groups)?,
            );
            let response = crate::server::test_support::build_router_for_test(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/groups")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .header(
                            crate::daemon::RUNTIME_EPOCH_HEADER,
                            &snapshot.value.cursor.epoch,
                        )
                        .extension(axum::extract::ConnectInfo(
                            crate::server::peer::ConnectionPeer::UnixOwner {
                                uid: nix::unistd::geteuid().as_raw(),
                            },
                        ))
                        .body(axum::body::Body::from(body.to_string()))?,
                )
                .await?;
            assert_eq!(response.status(), expected, "{name}");
            assert_eq!(
                response
                    .headers()
                    .get(crate::daemon::ERROR_CODE_HEADER)
                    .map(|value| value.to_str().unwrap()),
                code,
                "{name}"
            );
            if expected != StatusCode::CREATED {
                assert_eq!(
                    (
                        std::fs::read(source.sessions_path())?,
                        std::fs::read(&groups)?
                    ),
                    before,
                    "{name}"
                );
                continue;
            }
            let (rows, stored) = source.load_with_groups()?;
            assert!(stored.iter().any(|group| group.path == "created"), "{name}");
            for row in rows {
                let expected = if ids.contains(&row.id.as_str()) {
                    "created"
                } else {
                    ""
                };
                assert_eq!(row.group_path, expected, "{name}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_worktree_reconciliation_publishes_complete_profiles_and_enforces_policy(
    ) -> Result<()> {
        for policy in [
            "normal",
            "read_only",
            "cityhall_terminal",
            "cityhall_structured",
            "broken_groups",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (source, _, state, mut moving) =
                profile_move_fixture(policy == "read_only", policy.starts_with("cityhall")).await?;
            let root = tempfile::tempdir()?;
            let main = root.path().join("main");
            let live = root.path().join("live");
            let repo = git2::Repository::init(&main)?;
            let signature = git2::Signature::now("Test", "test@example.com")?;
            let tree = repo.find_tree(repo.index()?.write_tree()?)?;
            repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
            crate::git::GitWorktree::new(main.clone())?
                .create_worktree("work", &live, true, None)?;
            moving.project_path = root.path().join("gone").to_string_lossy().into_owned();
            moving.worktree_info = Some(crate::session::WorktreeInfo {
                branch: "work".into(),
                main_repo_path: main.to_string_lossy().into_owned(),
                managed_by_aoe: true,
                created_at: crate::time::Timestamp::now(),
                base_branch: None,
            });
            if policy == "cityhall_structured" {
                moving.view = crate::session::View::Structured;
            }
            {
                let mut rows = state.instances.write().await;
                let cached = rows.iter_mut().find(|row| row.id == moving.id).unwrap();
                *cached = moving.clone();
                cached.status = crate::session::Status::Running;
                if policy == "cityhall_terminal" {
                    cached.view = crate::session::View::Structured;
                }
            }
            source.update(|rows, groups| {
                *rows.iter_mut().find(|row| row.id == moving.id).unwrap() = moving.clone();
                let peer = rows.iter_mut().find(|row| row.id != moving.id).unwrap();
                peer.title = "external peer title".into();
                peer.view = crate::session::View::Structured;
                groups.push(crate::session::Group::new(
                    "external empty",
                    "external empty",
                ));
                Ok(())
            })?;
            let groups_path = source.sessions_path().with_file_name("groups.json");
            if policy == "broken_groups" {
                std::fs::write(&groups_path, b"{")?;
            }
            let before = std::fs::read(source.sessions_path())?;
            crate::server::api::reconcile_worktree_paths(&state).await;
            let snapshot = state.runtime.publish(&state).await?;
            let row = snapshot
                .value
                .contents
                .sessions
                .iter()
                .find(|row| row.id == moving.id)
                .unwrap();
            if matches!(policy, "normal" | "cityhall_structured") {
                assert_eq!(
                    std::path::Path::new(&row.project_path),
                    live.canonicalize()?,
                    "{policy}"
                );
                assert_eq!(
                    crate::session::Status::from_api_str(&row.status),
                    Some(crate::session::Status::Running),
                    "runtime state was overwritten"
                );
                let profile = snapshot
                    .value
                    .contents
                    .profiles
                    .iter()
                    .find(|profile| profile.name == "source")
                    .unwrap();
                assert!(
                    profile
                        .groups
                        .iter()
                        .any(|group| group.path == "external empty"),
                    "complete group metadata was not published"
                );
                assert!(
                    snapshot
                        .value
                        .contents
                        .sessions
                        .iter()
                        .any(|row| row.profile == "source" && row.title == "external peer title"),
                    "peer changes were not published"
                );
            } else {
                assert_eq!(
                    std::fs::read(source.sessions_path())?,
                    before,
                    "{policy} wrote session data"
                );
                assert_eq!(
                    row.project_path, moving.project_path,
                    "{policy} changed the mirror"
                );
            }
            if policy == "broken_groups" {
                assert_eq!(std::fs::read(groups_path)?, b"{");
                assert!(matches!(
                    &*state.canonical_health.read().await,
                    crate::daemon::RuntimeHealth::Degraded { .. }
                ));
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_group_delete_keeps_hidden_members_and_respects_empty_only() -> Result<()> {
        use tower::ServiceExt;
        let _home = crate::session::test_support::isolate_app_dir();
        let (source, _, state, moving) = profile_move_fixture(false, false).await?;
        let mut hidden = Instance::new("hidden", "/tmp/group-hidden");
        hidden.group_path = "team/deep".into();
        hidden.trash();
        let hidden_id = hidden.id.clone();
        let mut outside = Instance::new("outside", "/tmp/group-outside");
        outside.group_path = "teamwork".into();
        let outside_id = outside.id.clone();
        source.update(|rows, _| {
            rows.extend([hidden, outside]);
            Ok(())
        })?;
        let app = crate::server::test_support::build_router_for_test(state.clone());
        for (profile, path, mode, expected) in [
            ("source", "team", "empty_only", 409),
            ("source", "team", "keep_sessions", 200),
            ("target", "target empty", "empty_only", 200),
        ] {
            let before = std::fs::read(source.sessions_path())?;
            let snapshot = state.runtime.publish(&state).await?;
            let response = app.clone().oneshot(axum::http::Request::builder()
                .method("DELETE").uri("/api/groups")
                .header("host", "localhost").header("content-type", "application/json")
                .header(crate::daemon::RUNTIME_EPOCH_HEADER, &snapshot.value.cursor.epoch)
                .extension(axum::extract::ConnectInfo(crate::server::peer::ConnectionPeer::UnixOwner { uid: nix::unistd::geteuid().as_raw() }))
                .body(axum::body::Body::from(serde_json::json!({"group": {"profile": profile, "path": path}, "mode": mode}).to_string()))?).await?;
            assert_eq!(response.status().as_u16(), expected);
            if expected == 409 {
                assert_eq!(
                    response.headers()[crate::daemon::ERROR_CODE_HEADER],
                    "group_not_empty"
                );
                assert_eq!(std::fs::read(source.sessions_path())?, before);
                continue;
            }
            let snapshot = state.runtime.publish(&state).await?;
            assert_eq!(
                response.headers()[crate::daemon::RUNTIME_REVISION_HEADER],
                snapshot.value.cursor.revision.to_string()
            );
            let body: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 65536).await?)?;
            let results = body["sessions"].as_array().unwrap();
            if mode == "keep_sessions" {
                let ids: std::collections::HashSet<_> = results
                    .iter()
                    .map(|row| row["id"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    ids,
                    std::collections::HashSet::from([moving.id.as_str(), hidden_id.as_str()])
                );
                for id in [&moving.id, &hidden_id] {
                    let row = snapshot
                        .value
                        .contents
                        .sessions
                        .iter()
                        .find(|row| &row.id == id)
                        .unwrap();
                    assert!(row.group_path.is_empty());
                }
                assert_eq!(
                    snapshot
                        .value
                        .contents
                        .sessions
                        .iter()
                        .find(|row| row.id == outside_id)
                        .unwrap()
                        .group_path,
                    "teamwork"
                );
            } else {
                assert!(results.is_empty());
            }
            let groups = &snapshot
                .value
                .contents
                .profiles
                .iter()
                .find(|entry| entry.name == profile)
                .unwrap()
                .groups;
            assert!(!groups
                .iter()
                .any(|group| group.path == path || group.path.starts_with(&format!("{path}/"))));
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_profile_move_publishes_both_complete_profiles() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let (source, target, state, moving) = profile_move_fixture(false, false).await?;
        state.runtime.publish(&state).await?;
        source.update(|rows, groups| {
            rows.iter_mut()
                .find(|row| row.title == "source peer")
                .unwrap()
                .title = "source peer committed".into();
            groups.push(crate::session::Group::new("source empty", "source empty"));
            Ok(())
        })?;
        target.update(|rows, groups| {
            rows.iter_mut()
                .find(|row| row.title == "target peer")
                .unwrap()
                .title = "target peer committed".into();
            groups.push(crate::session::Group::new("peer empty", "peer empty"));
            Ok(())
        })?;
        let namespace = state.profile_namespace.read().await;
        let worker_state = state.clone();
        let worker_moving = moving.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let source = NativeSessionStore::open(worker_state.clone(), "source", None)?;
            let target = NativeSessionStore::open(worker_state, "target", None)?;
            let mut after = worker_moving.clone();
            after.group_path = "moved/sub".into();
            source.move_instances_to(
                &target,
                &[(worker_moving, after)],
                &crate::session::GroupMovePlan::subtree("team", "moved"),
                |_, _| Ok(()),
            )?;
            Ok(())
        })
        .await??;
        drop(namespace);
        let published = state.runtime.publish(&state).await?;
        let rows = &published.value.contents.sessions;
        let moved = rows.iter().find(|row| row.id == moving.id).unwrap();
        assert_eq!(moved.profile, "target");
        assert_eq!(moved.group_path, "moved/sub");
        assert_eq!(
            crate::session::Status::from_api_str(&moved.status),
            Some(crate::session::Status::Running)
        );
        assert_eq!(rows.iter().filter(|row| row.id == moving.id).count(), 1);
        assert!(rows.iter().any(|row| row.title == "source peer committed"));
        assert!(rows.iter().any(|row| row.title == "target peer committed"));
        let profiles = &published.value.contents.profiles;
        let source_profile = profiles
            .iter()
            .find(|profile| profile.name == "source")
            .unwrap();
        let target_profile = profiles
            .iter()
            .find(|profile| profile.name == "target")
            .unwrap();
        assert_eq!(source_profile.groups, source.load_complete_with_groups()?.1);
        assert_eq!(target_profile.groups, target.load_complete_with_groups()?.1);
        assert_eq!(
            source_profile
                .groups
                .iter()
                .map(|group| group.path.as_str())
                .collect::<Vec<_>>(),
            ["source empty"]
        );
        assert!(target_profile
            .groups
            .iter()
            .any(|group| group.path == "moved" && group.collapsed));
        assert!(target_profile
            .groups
            .iter()
            .any(|group| group.path == "peer empty"));
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn native_profile_move_rejects_incomplete_or_replaced_authority() -> Result<()> {
        for fault in [
            "source rows",
            "target groups",
            "metadata",
            "target binding",
            #[cfg(unix)]
            "crossed registries",
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let (source, target, state, moving) = profile_move_fixture(false, false).await?;
            let before = state.runtime.publish(&state).await?;
            let source_groups = source.sessions_path().with_file_name("groups.json");
            let target_groups = target.sessions_path().with_file_name("groups.json");
            match fault {
                #[cfg(unix)]
                "crossed registries" => {
                    let mut data: Vec<serde_json::Value> =
                        serde_json::from_slice(&std::fs::read(source.sessions_path())?)?;
                    for row in &mut data {
                        row["name"] = serde_json::json!("shared");
                        row["path"] = serde_json::json!("shared");
                    }
                    let bytes = serde_json::to_vec(&data)?;
                    let _: Vec<Instance> = serde_json::from_slice(&bytes)?;
                    let _: Vec<crate::session::Group> = serde_json::from_slice(&bytes)?;
                    std::fs::write(&target_groups, bytes)?;
                    std::fs::remove_file(source.sessions_path())?;
                    std::os::unix::fs::symlink(&target_groups, source.sessions_path())?;
                }
                "source rows" | "target groups" => {
                    let path = if fault == "source rows" {
                        source.sessions_path()
                    } else {
                        &target_groups
                    };
                    let mut data: Vec<serde_json::Value> =
                        serde_json::from_slice(&std::fs::read(path)?)?;
                    data.push(serde_json::json!({"id": 5, "path": 5}));
                    std::fs::write(path, serde_json::to_vec(&data)?)?;
                }
                "metadata" => state
                    .canonical_metadata
                    .write()
                    .await
                    .profiles
                    .retain(|profile| profile.name != "target"),
                _ => {}
            }
            let source_before = (
                std::fs::read(source.sessions_path())?,
                std::fs::read(&source_groups)?,
            );
            let target_before = (
                std::fs::read(target.sessions_path())?,
                std::fs::read(&target_groups)?,
            );
            let target_directory = target.sessions_path().parent().unwrap().to_path_buf();
            let detached = target_directory.with_file_name("detached-target");
            let replacement = b"replacement profile must not be overwritten";
            let namespace = state.profile_namespace.read().await;
            let worker_state = state.clone();
            let worker_target = target_directory.clone();
            let worker_detached = detached.clone();
            let result = tokio::task::spawn_blocking(move || -> Result<()> {
                let source = NativeSessionStore::open(worker_state.clone(), "source", None)?;
                let target = NativeSessionStore::open(worker_state, "target", None)?;
                let mut after = moving.clone();
                after.group_path = "moved/sub".into();
                source.move_instances_to(
                    &target,
                    &[(moving, after)],
                    &crate::session::GroupMovePlan::subtree("team", "moved"),
                    |_, _| {
                        if fault == "target binding" {
                            std::fs::rename(&worker_target, &worker_detached)?;
                            std::fs::create_dir(&worker_target)?;
                            std::fs::write(target.storage.sessions_path(), replacement)?;
                            std::fs::write(
                                target.storage.sessions_path().with_file_name("groups.json"),
                                b"[]",
                            )?;
                        }
                        Ok(())
                    },
                )?;
                Ok(())
            })
            .await?;
            drop(namespace);
            assert!(result.is_err(), "accepted {fault}");
            assert_eq!(std::fs::read(source.sessions_path())?, source_before.0);
            assert_eq!(std::fs::read(&source_groups)?, source_before.1);
            if fault == "target binding" {
                assert_eq!(std::fs::read(target.sessions_path())?, replacement);
                assert_eq!(std::fs::read(&target_groups)?, b"[]");
                assert_eq!(
                    std::fs::read(detached.join("sessions.json"))?,
                    target_before.0
                );
                assert_eq!(
                    std::fs::read(detached.join("groups.json"))?,
                    target_before.1
                );
            } else {
                assert_eq!(std::fs::read(target.sessions_path())?, target_before.0);
                assert_eq!(std::fs::read(&target_groups)?, target_before.1);
            }
            assert!(!source
                .sessions_path()
                .with_file_name("sessions.corrupt.jsonl")
                .exists());
            assert!(!target_groups
                .with_file_name("groups.corrupt.jsonl")
                .exists());
            let after = state.runtime.publish(&state).await?;
            assert!(matches!(
                &after.value.contents.health,
                crate::daemon::RuntimeHealth::Degraded { .. }
            ));
            assert_eq!(
                after.value.contents.sessions,
                before.value.contents.sessions
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shutdown_drains_abandoned_native_purge_before_releasing_authority() -> Result<()> {
        use crate::session::deletion::{DeletionRequest, PurgeTransaction};
        let _guard = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("purge-release")?;
        let mut row = Instance::new("purge", "/tmp/purge-release");
        row.source_profile = storage.profile().to_owned();
        row.status = crate::session::Status::Stopped;
        row.trash();
        storage.update(|rows, _| {
            rows.push(row.clone());
            Ok(())
        })?;
        let id = row.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![row.clone()]);
        *state.canonical_metadata.write().await =
            super::super::reload::load_all_profiles(&state.file_watch)?.metadata;
        let (reserved, reservation) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let (dropped, drop_complete) = tokio::sync::oneshot::channel();
        let parent_state = state.clone();
        state.runtime.work.spawn("test.purge_parent", async move {
            let _namespace = parent_state
                .runtime
                .purge_namespace_lease(&parent_state.profile_namespace)
                .await;
            let worker_state = parent_state.clone();
            let transaction = tokio::task::spawn_blocking(move || {
                let backend = NativeSessionStore::open(
                    worker_state,
                    &row.source_profile,
                    Some(row.id.clone()),
                )
                .unwrap();
                match PurgeTransaction::reserve(
                    backend,
                    DeletionRequest {
                        session_id: row.id.clone(),
                        instance: row,
                        delete_worktree: false,
                        delete_branch: false,
                        delete_sandbox: false,
                        force_delete: false,
                        detach_hooks: true,
                        keep_scratch: true,
                    },
                    None,
                )
                .unwrap()
                {
                    Ok(transaction) => transaction,
                    Err(_) => panic!("purge reservation refused"),
                }
            })
            .await
            .unwrap();
            reserved.send(()).unwrap();
            released.await.unwrap();
            drop(transaction);
            dropped.send(()).unwrap();
        });
        reservation.await?;
        state.runtime.publish(&state).await?;
        let publication = state.publication.write().await;
        let mut writer = Box::pin(state.profile_namespace.write());
        assert!(futures_util::poll!(writer.as_mut()).is_pending());
        state.runtime.work.shutdown.cancel();
        release.send(()).unwrap();
        drop_complete.await?;
        let mut drain = Box::pin(state.runtime.work.drain());
        assert!(
            futures_util::poll!(drain.as_mut()).is_pending(),
            "shutdown must wait for the reservation commit"
        );
        let writer_overtook_release = match futures_util::poll!(writer.as_mut()) {
            std::task::Poll::Ready(guard) => {
                drop(guard);
                true
            }
            std::task::Poll::Pending => false,
        };
        drop(publication);
        tokio::time::timeout(std::time::Duration::from_secs(5), drain).await?;
        if !writer_overtook_release {
            drop(tokio::time::timeout(std::time::Duration::from_secs(5), writer).await?);
        }
        assert!(
            !writer_overtook_release,
            "namespace writer overtook the deferred purge reservation release"
        );
        assert!(storage
            .load()?
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .lifecycle_reservation
            .is_none());
        assert!(state
            .instances
            .read()
            .await
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .lifecycle_reservation
            .is_none());
        let response =
            crate::server::runtime::get_runtime_snapshot(axum::extract::State(state.clone())).await;
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
        let snapshot: crate::daemon::RuntimeSnapshot = serde_json::from_slice(&bytes)?;
        assert!(
            snapshot
                .contents
                .sessions
                .iter()
                .find(|row| row.id == id)
                .unwrap()
                .lifecycle_reservation
                .is_none(),
            "resnapshot must reflect the completed reservation release without a push loop"
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_migration_settlement_preserves_primary_causes_and_authority() -> Result<()> {
        for damage in ["checkpoint", "migration", "both", "settlement"] {
            let _home = crate::session::test_support::isolate_app_dir();
            let app = crate::session::get_app_dir()?;
            std::fs::write(
                app.join(".schema_version"),
                crate::migrations::current_schema_version().to_string(),
            )?;
            let storage = Storage::new_unwatched("migration-owner")?;
            let mut owner = Instance::new("owner", "/tmp/migration-owner");
            owner.source_profile = storage.profile().into();
            owner.tool = "gemini".into();
            owner.sandbox_store_generation = 0;
            owner.sandbox_info = (damage != "settlement").then(|| {
                serde_json::from_value(serde_json::json!({
                    "enabled": true, "image": "test-image", "container_name": "migration-owner"
                }))
                .unwrap()
            });
            storage.update(|rows, _| {
                rows.push(owner.clone());
                Ok(())
            })?;
            let mut rows = vec![owner.clone()];
            let peer = if damage == "checkpoint" {
                let peer = Storage::new_unwatched("migration-peer")?;
                let mut row = Instance::new("peer", "/tmp/migration-peer");
                row.source_profile = peer.profile().into();
                peer.update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })?;
                rows.push(row);
                Some(peer)
            } else {
                None
            };
            let state = crate::server::test_support::build_test_app_state(rows);
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            let previous = serde_json::to_value(&*state.instances.read().await)?;
            let worker_state = state.clone();
            let id = owner.id.clone();
            let error = tokio::task::spawn_blocking(move || -> Result<anyhow::Error> {
                let store =
                    NativeSessionStore::open(worker_state.clone(), "migration-owner", None)?;
                if let Some(peer) = peer.as_ref() {
                    std::fs::write(peer.sessions_path(), b"{")?;
                } else if damage != "settlement" {
                    std::fs::write(app.join(".v027-sandbox-transition.json"), b"{")?;
                }
                if matches!(damage, "both" | "settlement") {
                    before_next_adoption_for_test(move || {
                        worker_state
                            .canonical_metadata
                            .blocking_write()
                            .profiles
                            .clear();
                    });
                }
                Ok(store
                    .migrate_sandbox_store(&id, &crate::containers::ContainerRuntime::docker())
                    .expect_err("migration or its final canonical adoption must fail"))
            })
            .await??;
            if damage == "checkpoint" {
                let failure = error
                    .downcast_ref::<
                        crate::migrations::v027_isolate_sandbox_stores::SandboxCheckpointFailure,
                    >()
                    .expect("the original cohort checkpoint failure must survive final adoption");
                assert_eq!(failure.profile.as_deref(), Some("migration-peer"));
                assert!(error.is::<NativeStoreUnavailable>(), "{error:#}");
                assert_eq!(
                    std::fs::read(Storage::open_unwatched("migration-peer")?.sessions_path())?,
                    b"{"
                );
            } else {
                assert_eq!(
                    error.chain().any(|cause| cause.is::<serde_json::Error>()),
                    damage != "settlement",
                    "{damage}: {error:#}"
                );
                assert_eq!(
                    error.is::<crate::session::SessionCommitApplied>(),
                    damage != "migration",
                    "{damage}: {error:#}"
                );
                assert_eq!(
                    error.is::<NativeStoreUnavailable>(),
                    damage == "both",
                    "{damage}: {error:#}"
                );
                if damage != "settlement" {
                    assert_eq!(
                        std::fs::read(
                            crate::session::get_app_dir()?.join(".v027-sandbox-transition.json")
                        )?,
                        b"{"
                    );
                }
            }
            assert_eq!(
                serde_json::to_value(&*state.instances.read().await)?,
                previous,
                "{damage} must not adopt a partial profile"
            );
            assert_eq!(
                *state.canonical_health.read().await == crate::daemon::RuntimeHealth::Healthy,
                damage == "migration",
                "{damage}"
            );
            assert_eq!(storage.load()?[0].id, owner.id);
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_migration_publishes_planning_and_the_entire_committed_cohort() -> Result<()> {
        for damage in ["none", "queue", "groups", "sessions", "revoked"] {
            let queue_race = damage == "queue";
            let _guard = crate::session::test_support::isolate_app_dir();
            let home = dirs::home_dir().unwrap();
            std::fs::create_dir_all(home.join(".gemini/sandbox/history"))?;
            std::fs::write(
                home.join(".gemini/sandbox/history/owned.json"),
                b"conversation",
            )?;
            let mut rows = Vec::new();
            let mut saved = Vec::new();
            for profile in ["native-migration-a", "native-migration-b"] {
                let storage = Storage::new_unwatched(profile)?;
                let mut row = Instance::new(profile, "/tmp/native-migration");
                row.source_profile = profile.to_owned();
                row.tool = "gemini".to_owned();
                row.status = crate::session::Status::Stopped;
                row.view = crate::session::View::Structured;
                row.sandbox_store_generation = 0;
                row.sandbox_info = Some(crate::session::SandboxInfo {
                    provider: None,
                    enabled: true,
                    container_id: None,
                    image: "test-image".to_owned(),
                    container_name: format!("test-{}", row.id),
                    extra_env: None,
                    custom_instruction: None,
                    before_start_env: Vec::new(),
                    before_start_hook_env: Vec::new(),
                    container_workdir: None,
                    workspace_root_identity: None,
                });
                let mut raw = serde_json::to_value(&row)?;
                raw["future_field"] = serde_json::json!({"preserved": true});
                let bytes = serde_json::to_vec(&vec![raw])?;
                std::fs::write(storage.sessions_path(), &bytes)?;
                saved.push((storage.sessions_path().to_owned(), bytes));
                rows.push(row);
            }
            let mut legacy = rows[0].clone();
            legacy.id = Instance::new("legacy", "/tmp/legacy").id;
            let legacy_path = crate::session::get_app_dir()?.join("sessions.json");
            let legacy_bytes = serde_json::to_vec(&vec![&legacy])?;
            std::fs::write(&legacy_path, &legacy_bytes)?;
            saved.push((legacy_path.clone(), legacy_bytes));
            let state = crate::server::test_support::build_test_app_state(rows.clone());
            *state.canonical_metadata.write().await =
                super::super::reload::load_all_profiles(&state.file_watch)?.metadata;
            let previous = serde_json::to_value(&*state.instances.read().await)?;
            let groups_path = saved[1].0.with_file_name("groups.json");
            if damage == "groups" {
                std::fs::write(&groups_path, br#"[{"path":5}]"#)?;
            }
            if damage == "sessions" {
                std::fs::write(&saved[1].0, b"{")?;
                saved[1].1 = b"{".to_vec();
            }
            let worker_state = state.clone();
            let owner = rows[0].clone();
            let queued_id = rows[0].id.clone();
            let queued_profile = rows[0].source_profile.clone();
            let (copy_entered, copying) = tokio::sync::oneshot::channel();
            let (resume_copy, copy_paused) = std::sync::mpsc::channel();
            let (checkpoint_committed, checkpoint) = tokio::sync::oneshot::channel();
            let (resume_checkpoint, checkpoint_paused) = std::sync::mpsc::channel();
            let migration = tokio::task::spawn_blocking(move || -> Result<(Result<()>, bool)> {
                if queue_race {
                    let entered = std::cell::RefCell::new(Some(copy_entered));
                    let checkpoint_hook: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
                        std::cell::RefCell::new(Some(Box::new(move || {
                            checkpoint_committed.send(()).unwrap();
                            checkpoint_paused
                                .recv_timeout(std::time::Duration::from_secs(10))
                                .unwrap();
                        })));
                    crate::migrations::v027_isolate_sandbox_stores::COPY_GATE.set(Some(Box::new(
                        move |_| {
                            if let Some(entered) = entered.borrow_mut().take() {
                                entered.send(()).unwrap();
                                copy_paused
                                    .recv_timeout(std::time::Duration::from_secs(10))
                                    .unwrap();
                                BEFORE_ADOPTION.set(checkpoint_hook.borrow_mut().take());
                            }
                        },
                    )));
                }
                let store =
                    NativeSessionStore::open(worker_state.clone(), &owner.source_profile, None)?;
                let saw_plan = std::cell::Cell::new(false);
                let outcome = store.run_sandbox_migration(|| {
                    crate::migrations::v027_isolate_sandbox_stores::migrate_instance_with(
                        &owner.id,
                        &|_| {
                            if worker_state
                                .instances
                                .blocking_read()
                                .iter()
                                .any(|row| !row.sandbox_store_transition_paths.is_empty())
                            {
                                saw_plan.set(true);
                                if damage == "revoked" {
                                    *worker_state.canonical_health.blocking_write() =
                                        crate::daemon::RuntimeHealth::Degraded {
                                            code: crate::daemon::ReloadFailureCode::Metadata,
                                            profiles: Vec::new(),
                                        };
                                }
                            }
                            Ok(false)
                        },
                        &|_| Ok(true),
                        Some(&store),
                    )
                });
                crate::migrations::v027_isolate_sandbox_stores::COPY_GATE.set(None);
                BEFORE_ADOPTION.set(None);
                Ok((outcome, saw_plan.get()))
            });
            if queue_race {
                copying.await?;
                for original in &rows {
                    let storage = Storage::open_unwatched(&original.source_profile)?;
                    let planning: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(storage.sessions_path())?)?;
                    assert_eq!(
                        planning[0]["future_field"],
                        serde_json::json!({"preserved": true}),
                        "planning checkpoint must preserve raw fields before ordinary queue writes"
                    );
                }
                let queued = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    state.session_service.enqueue_prompt(
                        &queued_id,
                        "during-copy".into(),
                        "accepted while cohort copy is unlocked".into(),
                        vec![],
                        None,
                        crate::server::session_service::QueueSender::default(),
                    ),
                )
                .await
                .expect("unlocked cohort copy must not retain the reload gate")
                .unwrap();
                assert_eq!(queued.seq, 0);
                resume_copy.send(())?;
            }
            let after_checkpoint = state.session_service.enqueue_prompt(
                &queued_id,
                "after-checkpoint".into(),
                "accepted across checkpoint adoption".into(),
                vec![],
                None,
                crate::server::session_service::QueueSender::default(),
            );
            tokio::pin!(after_checkpoint);
            if queue_race {
                checkpoint.await?;
                assert!(futures_util::poll!(&mut after_checkpoint).is_pending());
                resume_checkpoint.send(())?;
            }
            let (outcome, saw_plan) = if queue_race {
                let (migration, queued) = tokio::join!(migration, after_checkpoint);
                assert_eq!(queued.unwrap().seq, 1);
                migration??
            } else {
                migration.await??
            };
            if queue_race {
                assert_eq!(
                    state
                        .session_service
                        .enqueue_prompt(
                            &queued_id,
                            "after-adoption".into(),
                            "accepted after checkpoint".into(),
                            vec![],
                            None,
                            crate::server::session_service::QueueSender::default()
                        )
                        .await
                        .unwrap()
                        .seq,
                    2
                );
            }
            if damage == "revoked" {
                assert!(outcome
                    .expect_err("revoked authority must stop the copy")
                    .is::<NativeStoreUnavailable>());
                assert!(saw_plan);
                let current = state.instances.read().await;
                for row in current.iter() {
                    assert!(row.sandbox_store_generation < 2);
                    assert!(!row.sandbox_store_transition_paths.is_empty());
                    let private = crate::session::config::container_config::sandbox_store_dir(
                        "gemini", &home, None, &row.id,
                    )?
                    .unwrap();
                    assert!(!private.join("history/owned.json").exists());
                }
                assert_eq!(
                    std::fs::read(home.join(".gemini/sandbox/history/owned.json"))?,
                    b"conversation"
                );
                continue;
            }
            if !matches!(damage, "none" | "queue") {
                let error =
                    outcome.expect_err("partial metadata must reject the entire checkpoint");
                assert!(error.is::<NativeStoreUnavailable>());
                assert_eq!(
                    serde_json::to_value(&*state.instances.read().await)?,
                    previous
                );
                assert_eq!(
                    *state.canonical_health.read().await,
                    crate::daemon::RuntimeHealth::Degraded {
                        code: crate::daemon::ReloadFailureCode::ProfileData,
                        profiles: vec!["native-migration-b".to_owned()],
                    }
                );
                for (path, bytes) in saved {
                    assert_eq!(std::fs::read(path)?, bytes);
                }
                if damage == "groups" {
                    assert_eq!(std::fs::read(&groups_path)?, br#"[{"path":5}]"#);
                }
                assert!(!groups_path.with_file_name("groups.corrupt.jsonl").exists());
                continue;
            }
            outcome?;
            assert!(
                saw_plan,
                "the pending transition must be visible before the copy finishes"
            );
            let current = state.instances.read().await;
            assert!(current.iter().all(|row| row.id != legacy.id));
            let root: serde_json::Value = serde_json::from_slice(&std::fs::read(legacy_path)?)?;
            assert_eq!(root[0]["sandbox_store_generation"], 2);
            for original in rows {
                let row = current.iter().find(|row| row.id == original.id).unwrap();
                assert_eq!(row.sandbox_store_generation, 2);
                assert!(row.sandbox_store_transition_paths.is_empty());
                assert_eq!(row.status, crate::session::Status::Stopped);
                let storage = Storage::new_unwatched(&original.source_profile)?;
                let disk: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(storage.sessions_path())?)?;
                assert_eq!(disk[0]["sandbox_store_generation"], 2);
                if queue_race && row.id == queued_id {
                    assert_eq!(
                        row.queued_prompts
                            .iter()
                            .map(|prompt| prompt.id.as_str())
                            .collect::<Vec<_>>(),
                        ["during-copy", "after-checkpoint", "after-adoption"]
                    );
                    assert_eq!(
                        disk[0]["queued_prompts"],
                        serde_json::to_value(&row.queued_prompts)?
                    );
                    assert_eq!(row.queued_prompt_next_seq, 3);
                }
                if !queue_race || original.source_profile != queued_profile {
                    assert_eq!(
                        disk[0]["future_field"],
                        serde_json::json!({"preserved": true})
                    );
                }
                let private = crate::session::config::container_config::sandbox_store_dir(
                    "gemini", &home, None, &row.id,
                )?
                .unwrap();
                assert_eq!(
                    std::fs::read(private.join("history/owned.json"))?,
                    b"conversation"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn capture_ownership_rejects_incomplete_peers_and_replaced_profiles() -> Result<()> {
        for replace_owner in [false, true] {
            let app = tempfile::tempdir()?;
            let _guard = crate::session::test_support::isolate_app_dir_at(app.path());
            let owner = Storage::new_unwatched("native-capture-owner")?;
            let peer = Storage::new_unwatched("native-capture-peer")?;
            let mut current = Instance::new("owner", "/tmp/native-capture-owner");
            current.source_profile = owner.profile().to_owned();
            current.tool = "gemini".to_owned();
            current.sandbox_info = Some(crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test-image".to_owned(),
                container_name: "test-owner".to_owned(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            owner.update(|rows, _| {
                rows.push(current.clone());
                Ok(())
            })?;
            let mut peer_row = Instance::new("peer", "/tmp/native-capture-peer");
            peer_row.source_profile = peer.profile().to_owned();
            peer.update(|rows, _| {
                rows.push(peer_row.clone());
                Ok(())
            })?;
            let state =
                crate::server::test_support::build_test_app_state(vec![current.clone(), peer_row]);
            *state.canonical_metadata.write().await =
                super::super::reload::load_all_profiles(&state.file_watch)?.metadata;
            let previous = serde_json::to_value(&*state.instances.read().await)?;
            let capture_store = tempfile::tempdir()?;
            let capture_path = capture_store.path().to_owned();
            let displaced = app.path().join("displaced-owner");
            let worker_state = state.clone();
            let error = tokio::task::spawn_blocking(move || -> Result<anyhow::Error> {
                let store = NativeSessionStore::open(worker_state, owner.profile(), None)?;
                let damaged_path = if replace_owner {
                    std::fs::rename(owner.sessions_path().parent().unwrap(), displaced)?;
                    let replacement = Storage::new_unwatched(owner.profile())?;
                    replacement.update(|rows, _| {
                        rows.push(Instance::new("replacement", "/tmp/replacement"));
                        Ok(())
                    })?;
                    replacement.sessions_path().to_owned()
                } else {
                    std::fs::write(peer.sessions_path(), br#"[{"id":5}]"#)?;
                    peer.sessions_path().to_owned()
                };
                let bytes = std::fs::read(&damaged_path)?;
                let error = store
                    .managed_capture_store_is_exclusive(
                        &current,
                        crate::agents::SessionCaptureBackend::Gemini,
                        &capture_path,
                    )
                    .expect_err("incomplete ownership must not authorize capture");
                assert_eq!(std::fs::read(&damaged_path)?, bytes);
                assert!(!damaged_path
                    .with_file_name("sessions.corrupt.jsonl")
                    .exists());
                Ok(error)
            })
            .await??;
            assert!(error.downcast_ref::<NativeStoreUnavailable>().is_some());
            assert_eq!(
                serde_json::to_value(&*state.instances.read().await)?,
                previous
            );
            assert_eq!(
                *state.canonical_health.read().await,
                crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: vec![if replace_owner {
                        "native-capture-owner"
                    } else {
                        "native-capture-peer"
                    }
                    .to_owned()],
                }
            );
        }
        Ok(())
    }
}
