//! Sandbox container lifecycle for structured view sessions.

use crate::acp::runner_lifecycle::WorkerPhase;
use crate::server::session_store::NativeSessionStore;
use crate::session::{BeforeStartHook, Instance, Releasing, SessionStore};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Sessions with a launch that gave its guards up for a hook. It may hold no worker lease
/// then, and still ends if the lifecycle generation moves.
static IN_HOOK: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<()>>>,
> = std::sync::LazyLock::new(Default::default);

pub(crate) fn launch_is_in_hook(id: &str) -> bool {
    let marks = IN_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    marks.get(id).is_some_and(|mark| mark.strong_count() > 0)
}

pub(crate) struct LaunchExclusion {
    state: Arc<crate::server::AppState>,
    namespace: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    instance: Option<tokio::sync::OwnedMutexGuard<()>>,
    submission: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// Set while the guards are given up for a hook run: whether the launch held the
    /// submission guard, which [`Self::reacquire`] takes back.
    released: Option<bool>,
    /// Held until the guards are back, see [`launch_is_in_hook`].
    in_hook: Option<Arc<()>>,
    /// The session's worker owner when the guards were given up.
    owner: Option<(
        Option<crate::acp::runner_lifecycle::Lease>,
        crate::acp::runner_lifecycle::WorkerPhase,
    )>,
    /// Ends every wait for the guards, see [`Self::acquire_cancellable`].
    cancelled: CancellationToken,
    /// The worker lease this launch already holds, see [`Self::holding`].
    lease: Option<crate::acp::runner_lifecycle::Lease>,
    /// See [`Self::occupied`].
    occupied: bool,
    /// Set once this launch may replace the container, so [`Self::reacquire`] refuses it
    /// when another lease owns the worker.
    replacing: bool,
}

impl LaunchExclusion {
    pub(crate) async fn acquire(
        state: Arc<crate::server::AppState>,
        id: &str,
        submission: bool,
    ) -> Result<Self> {
        let namespace = state.profile_namespace.clone().read_owned().await;
        let submission = if submission {
            Some(
                state
                    .session_service
                    .prompt_submission_for_session(id)
                    .await
                    .ok_or(crate::session::SessionGone)?,
            )
        } else {
            None
        };
        let instance = state.instance_lock(id).await.lock_owned().await;
        Ok(Self {
            state,
            namespace: Some(namespace),
            instance: Some(instance),
            submission,
            released: None,
            in_hook: None,
            owner: None,
            cancelled: CancellationToken::new(),
            lease: None,
            occupied: false,
            replacing: false,
        })
    }

    /// [`Self::acquire`] for a launch that already holds its lease. A purge keeps the guards
    /// until that lease is gone, so `cancelled` ends this wait and the one after a hook.
    /// `None` when it did.
    pub(crate) async fn acquire_cancellable(
        state: Arc<crate::server::AppState>,
        id: &str,
        submission: bool,
        cancelled: &CancellationToken,
    ) -> Option<Result<Self>> {
        let acquired = cancelled
            .run_until_cancelled(Self::acquire(state, id, submission))
            .await?;
        Some(acquired.map(|exclusion| Self {
            cancelled: cancelled.clone(),
            ..exclusion
        }))
    }

    /// Records the worker lease this launch already holds, so it is not taken for another's.
    pub(crate) fn holding(mut self, lease: crate::acp::runner_lifecycle::Lease) -> Self {
        self.lease = Some(lease);
        self
    }

    /// Whether the come-up left the container alone because another launch owns the worker.
    /// A caller that can still reserve the worker afterwards must not spawn into it.
    pub(crate) fn occupied(&self) -> bool {
        self.occupied
    }

    /// Gives the guards up for a hook run, which holds the session's resolution slot. It
    /// never waits for them while it holds the slot: they are taken back by
    /// [`Self::reacquire`] once the slot is free, so every caller takes the guards first and
    /// the slot second.
    fn release_for_hook(&mut self, id: &str) {
        let submission = self.submission.is_some();
        self.released.get_or_insert(submission);
        {
            let mut marks = IN_HOOK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            marks.retain(|_, mark| mark.strong_count() > 0);
            let mark = marks.get(id).and_then(|mark| mark.upgrade());
            let mark = mark.unwrap_or_default();
            marks.insert(id.to_owned(), Arc::downgrade(&mark));
            self.in_hook = Some(mark);
        }
        let owner = self.state.acp_supervisor.worker_owner(id);
        self.owner.get_or_insert(owner);
        self.instance.take();
        self.submission.take();
        self.namespace.take();
    }

    /// Takes back what [`Self::release_for_hook`] gave up, then re-validates the launch: the
    /// session may have been deleted, trashed or restarted while the guards were out, and
    /// another launch may have reserved, started or respawned its worker, which then owns
    /// the container: that supersedes this launch before it can discard anything. Does
    /// nothing when the guards were not released.
    fn reacquire(&mut self, instance: &Instance, store: &NativeSessionStore) -> Result<()> {
        let Some(submission) = self.released else {
            return Ok(());
        };
        let owner = self.owner.take();
        let acquired = tokio::runtime::Handle::current().block_on(Self::acquire_cancellable(
            self.state.clone(),
            &instance.id,
            submission,
            &self.cancelled,
        ));
        let (lease, replacing) = (self.lease.take(), self.replacing);
        *self = acquired.context("the launch was cancelled during its hook")??;
        (self.lease, self.replacing) = (lease, replacing);
        validate_launch(store, instance)?;
        let now = self.state.acp_supervisor.worker_owner(&instance.id);
        // A worker reserved before the hook is in `owner` already, hence `replacing`.
        let changed = owner.is_some_and(|before| before != now);
        if now.0 != self.lease
            && (self.replacing || changed)
            && matches!(now.1, WorkerPhase::Resuming | WorkerPhase::Running)
        {
            if instance.terminal_destination_preflight && now.1 == WorkerPhase::Resuming {
                return Err(AgentStarting.into());
            }
            return Err(crate::session::LifecycleReservationError::Superseded.into());
        }
        Ok(())
    }

    pub(crate) fn take_submission(&mut self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.submission.take()
    }

    /// The before-start hook of a launch under this exclusion: it mints with the guards
    /// released and takes them back after the session's slot is released.
    fn before_start_hook<'a>(
        &'a mut self,
        store: &'a NativeSessionStore,
    ) -> impl BeforeStartHook + 'a {
        Releasing::new(
            self,
            |exclusion: &mut &mut Self,
             instance: &mut Instance,
             config: &crate::session::LaunchConfig| {
                exclusion.release_for_hook(&instance.id);
                instance.mint_before_start_env(config)
            },
            move |exclusion: &mut &mut Self, instance: &mut Instance| {
                exclusion.reacquire(instance, store)
            },
        )
    }
}

/// The published text of a launch error: its chain, without a pull's runtime output or the
/// source lines a config parse error quotes.
pub(crate) fn launch_error_text(error: &anyhow::Error) -> String {
    use crate::containers::error::DockerError;
    let mut parts = Vec::new();
    for cause in error.chain() {
        if cause.is::<toml::de::Error>() {
            break;
        }
        if let Some(DockerError::ImagePullFailed { runtime, image, .. }) = cause.downcast_ref() {
            parts.push(format!("{runtime} couldn't pull image {image}"));
            break;
        }
        parts.push(cause.to_string());
    }
    parts.join(": ")
}

/// The sandbox login admission of a launch, or of a switch to an agent or provider, without
/// bringing anything up: a refusal leaves the session's worker and container as they are. It resolves a `before_start` hook the
/// cheap decision cannot see, once per session, so the launch that follows finds the
/// resolution. The hook runs with the launch locks released, as the come-up's does.
pub(crate) async fn admit_sandbox_launch(
    store: Arc<NativeSessionStore>,
    mut instance: Instance,
    mut exclusion: LaunchExclusion,
    (launch_agent, provider): (Option<String>, Option<String>),
    request_env: Vec<(String, String)>,
) -> Result<LaunchExclusion> {
    tokio::task::spawn_blocking(move || {
        admit_sandbox_launch_blocking(
            &store,
            &mut instance,
            &mut exclusion,
            (launch_agent.as_deref(), provider.as_deref()),
            &request_env,
        )?;
        Ok(exclusion)
    })
    .await
    .context("sandbox login admission task failed to join")?
}

fn admit_sandbox_launch_blocking(
    store: &Arc<NativeSessionStore>,
    instance: &mut Instance,
    exclusion: &mut LaunchExclusion,
    launches: (Option<&str>, Option<&str>),
    request_env: &[(String, String)],
) -> Result<()> {
    validate_launch(&**store, instance)?;
    if instance.is_sandboxed() {
        instance.ensure_sandbox_launchable_for(
            &**store,
            launches,
            request_env,
            &mut exclusion.before_start_hook(store),
        )?;
    }
    Ok(())
}

pub(crate) async fn ensure_container_for_session(
    store: Arc<NativeSessionStore>,
    instance: Instance,
    exclusion: LaunchExclusion,
) -> Result<(Option<crate::session::SandboxInfo>, LaunchExclusion)> {
    ensure_container_for_session_with_request_env(store, instance, exclusion, None, Vec::new())
        .await
}

/// [`ensure_container_for_session`] for a launch that carries a request's `provider_env` and
/// the agent the request selected. The sandbox login admission counts a credential the
/// request supplies for this launch, as the launch forwards it, and reads the allowlist of
/// `launch_agent`'s adapter, the one the launch forwards host variables by and the container
/// is built for (`None` is the stored agent). Neither is stored or logged, and a later
/// launch without the request is admitted on what is stored.
pub(crate) async fn ensure_container_for_session_with_request_env(
    store: Arc<NativeSessionStore>,
    instance: Instance,
    exclusion: LaunchExclusion,
    launch_agent: Option<String>,
    request_env: Vec<(String, String)>,
) -> Result<(Option<crate::session::SandboxInfo>, LaunchExclusion)> {
    ensure_container_holding_exclusion(store, instance, exclusion, launch_agent, request_env)
        .await
        .map_err(|(error, _)| error)
}

/// [`ensure_container_for_session_with_request_env`], whose failure keeps the exclusion so the
/// caller can publish it before another launch starts. `None` when the task panicked.
pub(crate) async fn ensure_container_holding_exclusion(
    store: Arc<NativeSessionStore>,
    mut instance: Instance,
    mut exclusion: LaunchExclusion,
    launch_agent: Option<String>,
    request_env: Vec<(String, String)>,
) -> std::result::Result<
    (Option<crate::session::SandboxInfo>, LaunchExclusion),
    (anyhow::Error, Option<LaunchExclusion>),
> {
    let ensured = tokio::task::spawn_blocking(move || {
        let ensured = ensure_container_blocking(
            &store,
            &mut instance,
            &mut exclusion,
            launch_agent.as_deref(),
            &request_env,
            None,
        );
        (ensured, exclusion)
    })
    .await
    .context("docker ensure task failed to join");
    match ensured {
        Ok((Ok(sandbox), exclusion)) => Ok((sandbox, exclusion)),
        Ok((Err(error), exclusion)) => Err((error, Some(exclusion))),
        Err(error) => Err((error, None)),
    }
}

/// [`ensure_container_holding_exclusion`] for a switch to `agent`, or to `provider` with the
/// same agent. The row names either only once the agent runs, so its container comes back
/// unsaved.
pub(crate) async fn ensure_container_for_switch(
    store: Arc<NativeSessionStore>,
    mut instance: Instance,
    mut exclusion: LaunchExclusion,
    agent: String,
    provider: Option<String>,
) -> Result<(
    Option<crate::session::SandboxInfo>,
    Option<UnsavedContainer>,
    LaunchExclusion,
)> {
    tokio::task::spawn_blocking(move || {
        let mut unsaved = None;
        let sandbox = ensure_container_blocking(
            &store,
            &mut instance,
            &mut exclusion,
            Some(&agent),
            &[],
            Some((provider.as_deref(), &mut unsaved)),
        )?;
        Ok((sandbox, unsaved, exclusion))
    })
    .await
    .context("docker ensure task failed to join")?
}

/// The container of an agent or provider switch that is not saved yet. The row still names the one
/// it replaced, if any, which stays set aside, so no other launch removes that one.
#[derive(Clone)]
pub(crate) struct UnsavedContainer {
    session: String,
    from: crate::process::worker_registry::SwitchedFrom,
    container: crate::containers::DockerContainer,
    created: bool,
    sandbox: Option<crate::session::SandboxInfo>,
    pin: Option<crate::session::SandboxPin>,
}

impl UnsavedContainer {
    /// Names it in the row, with the agent or provider it was built for.
    pub(crate) fn record(&self, row: &mut Instance) {
        row.sandbox_info.clone_from(&self.sandbox);
        row.sandbox_pin.clone_from(&self.pin);
        row.unsaved_container = None;
    }

    /// Removes the replaced container, once the switch is saved.
    pub(crate) fn settle(&self) {
        self.container.settle_aside();
    }

    /// Removes the container of a failed switch and takes the one it replaced back, unless the
    /// switch was saved or a worker still runs. The next launch then settles them.
    pub(crate) async fn undo(
        self,
        state: &Arc<crate::server::AppState>,
        store: Arc<NativeSessionStore>,
    ) {
        let session = self.session.clone();
        let undone = async {
            let exclusion = LaunchExclusion::acquire(state.clone(), &session, false).await?;
            let worker = state.acp_supervisor.worker_state(&session).await;
            anyhow::ensure!(
                worker == crate::daemon::AcpWorkerState::Absent,
                "the session's worker is {worker:?}"
            );
            tokio::task::spawn_blocking(move || {
                let _exclusion = exclusion;
                self.undo_blocking(&store)
            })
            .await?
        }
        .await;
        if let Err(error) = undone {
            tracing::warn!(target: "containers.runtime", %session, error = %format_args!("{error:#}"),
                "kept the sandbox container of a failed switch; the next start of the session goes back to the old one");
        }
    }

    fn undo_blocking(&self, store: &NativeSessionStore) -> Result<()> {
        let id = |sandbox: &Option<crate::session::SandboxInfo>| {
            sandbox
                .as_ref()
                .and_then(|sandbox| sandbox.container_id.clone())
        };
        let Some(built) = id(&self.sandbox).filter(|_| self.created) else {
            return Ok(());
        };
        let _lifecycle = store
            .storage()
            .acquire_instance_lifecycle_lock(&self.session)?;
        // Not through the store, which a failed save leaves unavailable.
        store.storage().verify_bound_profile()?;
        let (rows, _) = store.storage().load_complete_with_groups()?;
        let row = rows.iter().find(|row| row.id == self.session);
        let Some(row) = row else {
            return Ok(());
        };
        // The id alone does not say that the switch was saved: Apple Container gives a new
        // container the id of the last.
        let unsaved = row.is_structured()
            && crate::process::worker_registry::SwitchedFrom::of(row) == self.from;
        if !unsaved && id(&row.sandbox_info).as_ref() == Some(&built) {
            return Ok(());
        }
        Ok(self.container.abandon_created(&built, false)?)
    }
}

/// Refuses a switch to the Terminal view while the session's container may be one that an agent
/// or provider switch has not saved yet.
#[derive(Debug, thiserror::Error)]
#[error(
    "The session stays in the structured view, because a switch of its agent or provider is not \
     finished. Wait for the switch to end or stop the session, then try again."
)]
pub(crate) struct SwitchUnfinished;

/// A switch to Terminal view found a worker still coming up and no running container.
#[derive(Debug, thiserror::Error)]
#[error("the agent is still starting")]
pub(crate) struct AgentStarting;

fn ensure_container_blocking(
    store: &Arc<NativeSessionStore>,
    instance: &mut Instance,
    exclusion: &mut LaunchExclusion,
    launch_agent: Option<&str>,
    request_env: &[(String, String)],
    switch: Option<(Option<&str>, &mut Option<UnsavedContainer>)>,
) -> Result<Option<crate::session::SandboxInfo>> {
    validate_launch(&**store, instance)?;
    if !instance.is_sandboxed() {
        return Ok(None);
    }
    let provider = switch.as_ref().and_then(|(provider, _)| *provider);
    instance.ensure_sandbox_launchable_for(
        &**store,
        (launch_agent, provider),
        request_env,
        &mut exclusion.before_start_hook(store),
    )?;
    // A worker that is up or coming up owns its container: `reserve_spawn` refuses this
    // launch, and a Terminal preflight leaves a replacement to retirement.
    let (owner, phase) = exclusion.state.acp_supervisor.worker_owner(&instance.id);
    let owned = owner != exclusion.lease;
    let worker_up = owned && phase == WorkerPhase::Running;
    let coming_up = owned && phase == WorkerPhase::Resuming;
    let reuse_only = worker_up || coming_up;
    if reuse_only && !instance.terminal_destination_preflight {
        exclusion.occupied = true;
        return Ok(instance.sandbox_info.clone());
    }
    let recorded = instance.sandbox_info.as_ref();
    let recorded = recorded.and_then(|sandbox| sandbox.container_id.clone());
    let current = crate::containers::DockerContainer::from_session_id(&instance.id);
    // The target of a switch under way may be starting in the container it would remove.
    let switching = switch.is_none() && exclusion.state.acp_supervisor.is_switching(&instance.id);
    let undoes = !worker_up && !coming_up && !switching;
    // Under another worker, a probe that finds this container gone is the same refusal as below.
    let gone = |error: anyhow::Error| match error.downcast_ref() {
        Some(crate::containers::error::DockerError::ContainerNotFound(name))
            if reuse_only && *name == current.name =>
        {
            AgentStarting.into()
        }
        _ => error,
    };
    // The Terminal launch that follows would record the container of an unsaved switch.
    if instance.terminal_destination_preflight
        && (switching
            || reuse_only
                && (current.replaced_is(recorded.as_deref())?
                    || current
                        .is_unsaved(instance.unsaved_container.as_deref())
                        .map_err(|error| gone(error.into()))?))
    {
        return Err(SwitchUnfinished.into());
    }
    let provider_swap = instance
        .sandbox_info
        .as_ref()
        .is_some_and(|sandbox| sandbox.provider != instance.agent_provider);
    // Refuse an already-stopped container before considering a coming worker's pick.
    if coming_up
        && !crate::containers::DockerContainer::from_session_id(&instance.id).is_running()?
    {
        return Err(AgentStarting.into());
    }
    if worker_up && provider_swap {
        // The Terminal launch after retirement plans its container from the recorded pick.
        record_provider_pick(instance, &**store)?;
        return Err(crate::session::DestinationContainerDeferred.into());
    }
    // A preflight never replaces a running container, so another worker does not stop it.
    exclusion.replacing = !instance.terminal_destination_preflight;
    instance
        .ensure_workspace_mount_is_project(&**store, false)
        .map_err(gone)?;
    if provider.is_some() {
        instance.apply_switch_provider();
    } else {
        record_provider_pick(instance, &**store)?;
    }
    if undoes {
        current
            .undo_unsaved(recorded.as_deref(), instance.unsaved_container.as_deref())
            .context("ensuring sandbox container")?;
        let next = (switch.is_some()).then(|| uuid::Uuid::new_v4().to_string());
        record_unsaved_container(instance, &**store, next)?;
    }
    // The one place that decides whether the container is kept. A hook run gives the
    // guards up; taking them back refuses the launch if another one took the worker.
    let label = (switch.as_ref()).and_then(|_| instance.unsaved_container.clone());
    let hook = exclusion.before_start_hook(store);
    let ensured = if reuse_only {
        // The sampled owner may begin respawning and its container stop after the probe.
        // Keep this launch reuse-only: it must not restart or replace that container.
        instance
            .preflight_running_container_in(&**store, hook)
            .map(|container| (container, false))
            .map_err(|error| {
                if error.is::<crate::session::ContainerNotAttachable>() {
                    AgentStarting.into()
                } else {
                    error
                }
            })
    } else {
        instance.ensure_structured_agent_container_in(&**store, hook, label.as_deref())
    };
    let (container, created) = ensured.context("ensuring sandbox container")?;
    if let Some((_, unsaved)) = switch {
        let current = store
            .storage()
            .acquire_instance_lifecycle_lock(&instance.id)
            .and_then(|_lifecycle| validate_launch(&**store, instance));
        abandon_if_superseded(current, store, instance, &container, created)?;
        *unsaved = Some(UnsavedContainer {
            session: instance.id.clone(),
            from: crate::process::worker_registry::SwitchedFrom::of(instance),
            container,
            created,
            sandbox: instance.sandbox_info.clone(),
            pin: instance.sandbox_pin.clone(),
        });
        return Ok(instance.sandbox_info.clone());
    }
    // Under another worker even a leftover set-aside container stays.
    let recorded = if reuse_only {
        record_built_sandbox(store, instance)
    } else {
        publish_built_sandbox(store, instance, &container, created)
    };
    recorded.context("recording the sandbox container")?;
    Ok(instance.sandbox_info.clone())
}

fn validate_launch(store: &dyn SessionStore, expected: &Instance) -> Result<()> {
    let row = store
        .load()?
        .into_iter()
        .find(|row| row.id == expected.id)
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    anyhow::ensure!(
        store.storage().profile() == expected.source_profile
            && row.lifecycle_generation == expected.lifecycle_generation
            && row.title == expected.title
            && row.agent_provider == expected.agent_provider
            && row.is_structured()
            && row.launch_is_finalized(),
        crate::session::LifecycleReservationError::Superseded
    );
    row.ensure_startable()?;
    Ok(())
}

fn publish_built_sandbox(
    store: &NativeSessionStore,
    instance: &Instance,
    container: &crate::containers::DockerContainer,
    created: bool,
) -> Result<()> {
    let recorded = record_built_sandbox(store, instance);
    abandon_if_superseded(recorded, store, instance, container, created)?;
    container.settle_aside();
    Ok(())
}

/// Undoes the create of a launch that `outcome` says another one superseded.
fn abandon_if_superseded(
    outcome: Result<()>,
    store: &NativeSessionStore,
    instance: &Instance,
    container: &crate::containers::DockerContainer,
    created: bool,
) -> Result<()> {
    if let Err(error) = outcome {
        if created
            && !error.is::<crate::session::SessionCommitApplied>()
            && (error.is::<crate::session::LifecycleReservationError>()
                || error.is::<crate::session::SessionGone>())
        {
            let id = instance
                .sandbox_info
                .as_ref()
                .and_then(|sandbox| sandbox.container_id.as_deref())
                .expect("successful construction records its container ID");
            // A newer launch owns the session's containers under this lock.
            let gone = error.is::<crate::session::SessionGone>();
            let cleanup = store
                .storage()
                .acquire_instance_lifecycle_lock(&instance.id)
                .and_then(|_lifecycle| Ok(container.abandon_created(id, gone)?));
            if let Err(cleanup) = cleanup {
                anyhow::bail!("Sandbox construction was superseded: {error:#}; created container {id} requires cleanup: {cleanup}");
            }
        }
        return Err(error);
    }
    Ok(())
}

fn record_built_sandbox(store: &NativeSessionStore, instance: &Instance) -> Result<()> {
    let _lifecycle = store
        .storage()
        .acquire_instance_lifecycle_lock(&instance.id)?;
    validate_launch(store, instance)?;
    store.commit_metadata(&mut |rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == instance.id)
            .ok_or(crate::session::LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            row.lifecycle_generation == instance.lifecycle_generation
                && row.title == instance.title
                && row.agent_provider == instance.agent_provider,
            crate::session::LifecycleReservationError::Superseded
        );
        row.sandbox_info = instance.sandbox_info.clone();
        row.sandbox_pin = instance.sandbox_pin.clone();
        Ok(())
    })?;
    store
        .adopt_runtime_fields(instance)
        .context(crate::session::SessionCommitApplied)
}

/// Names the switch about to create a container in the row, so that a start after a crash knows
/// that container, or forgets the one before, whose container is gone.
fn record_unsaved_container(
    instance: &mut Instance,
    store: &dyn SessionStore,
    switch: Option<String>,
) -> Result<()> {
    if instance.unsaved_container == switch {
        return Ok(());
    }
    let _lifecycle = store
        .storage()
        .acquire_instance_lifecycle_lock(&instance.id)?;
    validate_launch(store, instance)?;
    store
        .commit_metadata(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == instance.id)
                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
            row.unsaved_container.clone_from(&switch);
            Ok(())
        })
        .context("recording the switch that creates the sandbox container")?;
    instance.unsaved_container = switch;
    Ok(())
}

/// Makes the session's pick the one the container is planned with. It decides nothing about
/// an existing container, which is compared with that plan on every launch.
fn record_provider_pick(instance: &mut Instance, store: &dyn SessionStore) -> Result<()> {
    let _lifecycle = store
        .storage()
        .acquire_instance_lifecycle_lock(&instance.id)?;
    validate_launch(store, instance)?;
    let Some(sandbox) = instance.sandbox_info.as_ref() else {
        return Ok(());
    };
    if sandbox.provider == instance.agent_provider {
        return Ok(());
    }
    store
        .commit_metadata(&mut |rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == instance.id)
                .ok_or(crate::session::LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_generation == instance.lifecycle_generation
                    && row.title == instance.title
                    && row.agent_provider == instance.agent_provider,
                crate::session::LifecycleReservationError::Superseded
            );
            let sandbox = row
                .sandbox_info
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("sandbox removed"))?;
            sandbox.provider = instance.agent_provider.clone();
            Ok(())
        })
        .context("recording the provider the sandbox container is planned for")?;
    instance.sandbox_info.as_mut().unwrap().provider = instance.agent_provider.clone();
    Ok(())
}

/// A fake `docker` on `PATH` whose containers are directories, for sandbox construction tests.
#[cfg(all(test, unix))]
pub(crate) mod test_support {
    pub(crate) struct ConstructionHookCleanup(pub(crate) String);

    impl Drop for ConstructionHookCleanup {
        fn drop(&mut self) {
            crate::hooks::cleanup_hook_status_dir(&self.0);
        }
    }

    pub(crate) fn construction_runtime(
    ) -> (tempfile::TempDir, crate::session::test_support::EnvGuard) {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(root.path().join("resources")).unwrap();
        std::fs::write(root.path().join("next-id"), "built-original").unwrap();
        // IDs own resource directories. Names are mutable attributes, not deletion keys.
        // Both ID and name lookup work, so name-based cleanup would remove a replacement.
        let script = r#"#!/bin/sh
set -eu
root=@ROOT@
find_resource() {
    if [ -d "$root/resources/$1" ]; then
        resource="$root/resources/$1"
        return 0
    fi
    for candidate in "$root"/resources/*; do
        [ -d "$candidate" ] || continue
        if [ "$(cat "$candidate/name")" = "$1" ]; then
            resource="$candidate"
            return 0
        fi
    done
    # As Docker and as Apple Container say it.
    echo "Error: No such container: $1, container not found: $1" >&2
    return 1
}
# The probe addressed the old container; by its next lookup, the name belongs to a new ID.
miss_reusing_name() {
    if [ -e "$resource/stops" ]; then printf false > "$resource/running"; fi
    mv "$resource" "$resource-reused"
    echo "Error: No such container: $target" >&2
}
# One `-e` value or env-file entry; a bare name takes the caller's value, if it has one.
set_env() {
    case "$1" in
        ''|'#'*) ;;
        *=*) printf '%s\n' "$1" ;;
        *) if printenv "$1" > /dev/null; then printf '%s=%s\n' "$1" "$(printenv "$1")"; fi ;;
    esac
}
list_env() {
    sep=
    printf '['
    while IFS= read -r line || [ -n "$line" ]; do
        printf '%s"%s"' "$sep" "$(printf '%s' "$line" | sed 's/[\\"]/\\&/g')"
        sep=,
    done
    printf ']'
}
printf '%s\n' "$*" >> "$root/calls"
case "$0:$1" in
    */container:system) exit 0 ;;
    */container:logs) find_resource "$2"; exit ;;
    */container:inspect)
        find_resource "$2" || exit 1
        id=${resource##*/}
        status=stopped
        if [ "$(cat "$resource/running")" = true ]; then status=running; fi
        providers=$(sed 's/"/\\"/g' "$resource/providers" 2>/dev/null || true)
        printf '[{"id":"%s","status":"%s","configuration":{"id":"%s","platform":{"os":"linux","architecture":"arm64"},"labels":{' "$id" "$status" "$id"
        printf '"com.agent-of-empires.sandbox-store-generation":"%s",' "$(cat "$resource/generation")"
        if [ -n "$providers" ]; then
            printf '"com.agent-of-empires.provider-inputs":"%s",' "$providers"
        fi
        if [ -e "$resource/shared" ]; then
            printf '"com.agent-of-empires.shared-credential-mounts":"%s",' "$(cat "$resource/shared")"
        fi
        if [ -e "$resource/switch" ]; then
            printf '"com.agent-of-empires.switch":"%s",' "$(cat "$resource/switch")"
        fi
        printf '"com.agent-of-empires.agent-tool":"%s"},' "$(cat "$resource/agent")"
        if [ ! -e "$resource/env" ]; then echo OTHER=1 > "$resource/env"; fi
        printf '"initProcess":{"environment":%s},"mounts":[]}}]\n' "$(list_env < "$resource/env")"
        exit ;;
    */container:image)
        printf '[{"variants":[{"platform":{"os":"linux","architecture":"arm64"},"config":{"config":{}}}]}]\n'
        exit ;;
    */container:delete) set -- rm "$2" "${3-$2}" ;;
esac
case "$1" in
    image)
        [ "$2" = inspect ]
        if [ -e "$root/no-image" ] && [ "$#" -eq 3 ]; then echo 'No such image' >&2; exit 1; fi
        case "$*" in *Config.Env*) cat "$root/image-config" 2>/dev/null || echo '[null,null]' ;; esac ;;
    volume) [ "$2" = ls ]; exit 0 ;;
    ps)
        for candidate in "$root"/resources/*/name; do
            if [ -e "$candidate" ]; then cat "$candidate"; echo; fi
        done ;;
    exec) exit 1 ;;
    run)
        shift
        name= workdir= generation= agent= fingerprint= providers= switch=
        : > "$root/run-env"
        : > "$root/run-args"
        # What `containers.conf` adds, which no argument asks for.
        if [ -e "$root/unseen-env" ]; then cat "$root/unseen-env" > "$root/run-env"; fi
        while [ "$#" -gt 0 ]; do
            case "$1" in
                --name) name=$2; shift 2 ;;
                -e) set_env "$2" >> "$root/run-args"; shift 2 ;;
                --env-file)
                    while IFS= read -r line || [ -n "$line" ]; do
                        set_env "$line"
                    done < "$2" >> "$root/run-env"
                    shift 2 ;;
                -w) workdir=$2; shift 2 ;;
                --label)
                    case "$2" in
                        com.agent-of-empires.sandbox-store-generation=*) generation=${2#*=} ;;
                        com.agent-of-empires.agent-tool=*) agent=${2#*=} ;;
                        com.agent-of-empires.mount-fingerprint=*) fingerprint=${2#*=} ;;
                        com.agent-of-empires.provider-inputs=*) providers=${2#*=} ;;
                        com.agent-of-empires.workspace-root=*) wsroot=${2#*=} ;;
                        com.agent-of-empires.switch=*) switch=${2#*=} ;;
                    esac
                    shift 2 ;;
                *) shift ;;
            esac
        done
        # As Docker lists them: env files first, then every `-e`, which outranks them.
        cat "$root/run-args" >> "$root/run-env"
        [ -n "$name" ]
        if find_resource "$name" 2>/dev/null; then
            echo 'name already in use' >&2
            exit 1
        fi
        fails=$(cat "$root/run-fails" 2>/dev/null || true)
        if [ "$fails" = create ]; then echo 'invalid argument' >&2; exit 125; fi
        id=$(cat "$root/next-id")
        resource="$root/resources/$id"
        mkdir "$resource"
        printf '%s' "$name" > "$resource/name"
        printf '%s' "$workdir" > "$resource/workdir"
        printf '%s' "$generation" > "$resource/generation"
        printf '%s' "$agent" > "$resource/agent"
        printf '%s' "$fingerprint" > "$resource/fingerprint"
        printf '%s' "$providers" > "$resource/providers"
        if [ -n "$switch" ]; then printf '%s' "$switch" > "$resource/switch"; fi
        mv "$root/run-env" "$resource/env"
        if [ -e "$root/unseen-mounts" ]; then cp "$root/unseen-mounts" "$resource/mounts"; fi
        if [ -n "${wsroot+x}" ]; then printf '%s' "$wsroot" > "$resource/root"; fi
        if [ "$fails" = start ]; then
            printf '%s' false > "$resource/running"
            : > "$resource/never-started"
            echo 'port is already allocated' >&2
            exit 125
        fi
        printf '%s' true > "$resource/running"
        if [ "$fails" = exit ]; then printf '%s' false > "$resource/running"; fi
        printf '%s\n' "$id"
        ;;
    container)
        [ "$2" = inspect ]
        for target do :; done
        find_resource "$target" || exit 1
        id=${resource##*/}
        if [ "$#" -eq 3 ]; then
            mounts=$(cat "$resource/mounts" 2>/dev/null || echo '[]')
            printf '[{"Id":"%s","State":{"Running":true},"Mounts":%s}]\n' "$id" "$mounts"
        else
            case "$4" in
                '{{.Id}}')
                    if [ -e "$resource/id-misses" ]; then
                        rm "$resource/id-misses"
                        miss_reusing_name
                        exit 1
                    fi
                    printf '%s\n' "$id" ;;
                '{{.State.Running}}')
                    running=$(cat "$resource/running")
                    if [ -e "$resource/probe-hold" ]; then
                        rm "$resource/probe-hold"
                        printf 'up\n' > "$resource/probe-up"
                        read -r go < "$resource/probe-go"
                    fi
                    printf '%s\n' "$running"
                    if [ -e "$resource/probe-values" ]; then
                        printf '%s\n' "$running" >> "$resource/probe-values"
                    fi
                    # `stops` and `vanishes` count the probes still answered before that happens.
                    for change in stops vanishes replaced; do
                        [ -e "$resource/$change" ] || continue
                        left=$(cat "$resource/$change")
                        if [ "${left:-0}" -gt 0 ]; then
                            echo $((left - 1)) > "$resource/$change"
                        elif [ "$change" = stops ]; then
                            printf false > "$resource/running"
                        elif [ "$change" = replaced ]; then
                            rm "$resource/replaced"
                            mv "$resource" "$resource-next"
                        else
                            rm -r "$resource"
                        fi
                    done ;;
                '{{.State.StartedAt}}')
                    if [ -e "$resource/never-started" ]; then
                        echo 0001-01-01T00:00:00Z
                    else
                        echo 2026-01-01T00:00:00Z
                    fi ;;
                '{{.Config.WorkingDir}}') cat "$resource/workdir" ;;
                *sandbox-store-generation*) cat "$resource/generation" ;;
                *agent-tool*)
                    if [ -e "$resource/label-misses" ]; then
                        left=$(cat "$resource/label-misses")
                        if [ "$left" -gt 0 ]; then
                            echo $((left - 1)) > "$resource/label-misses"
                        else
                            rm "$resource/label-misses"
                            miss_reusing_name
                            exit 1
                        fi
                    fi
                    cat "$resource/agent" ;;
                *empires.switch*) cat "$resource/switch" 2>/dev/null || true ;;
                *mount-fingerprint*) cat "$resource/fingerprint" ;;
                *shared-credential-mounts*) cat "$resource/shared" 2>/dev/null || true ;;
                *provider-inputs*) cat "$resource/providers" 2>/dev/null || true ;;
                '{{.Image}}') echo image-id ;;
                '{{json .Config.Env}}')
                    if [ ! -e "$resource/env" ]; then echo null; exit 0; fi
                    list_env < "$resource/env"
                    echo ;;
                '{{json .Config.Labels}}')
                    if [ -e "$resource/root-misses" ]; then
                        rm "$resource/root-misses"
                        miss_reusing_name
                        exit 1
                    fi
                    if [ -e "$resource/root" ]; then
                        printf '{"com.agent-of-empires.workspace-root":"%s"}\n' "$(cat "$resource/root")"
                    else
                        echo null
                    fi ;;
                *) echo 'unsupported inspect format' >&2; exit 64 ;;
            esac
        fi
        ;;
    start)
        find_resource "$2" || exit 1
        if [ ! -e "$resource/exits" ]; then printf '%s' true > "$resource/running"; fi
        ;;
    stop)
        for target do :; done
        find_resource "$target" || exit 1
        printf '%s' false > "$resource/running"
        ;;
    rename)
        if find_resource "$3" 2>/dev/null; then echo 'name already in use' >&2; exit 1; fi
        find_resource "$2" || exit 1
        printf '%s' "$3" > "$resource/name"
        ;;
    rm)
        for target do :; done
        find_resource "$target" || exit 1
        if [ -e "$root/deny-remove" ]; then
            echo 'fixture removal refused' >&2
            exit 1
        fi
        rm -r "$resource"
        ;;
    *) echo 'unsupported runtime command' >&2; exit 64 ;;
esac
"#
        .replace(
            "@ROOT@",
            &crate::session::environment::shell_escape(&root.path().to_string_lossy()),
        );
        let docker = bin.join("docker");
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = crate::session::test_support::path_prepended(&bin);
        (root, path)
    }
}

#[cfg(test)]
mod tests {

    #[cfg(unix)]
    use super::test_support::{construction_runtime, ConstructionHookCleanup};
    use super::*;
    use crate::session::SandboxInfo;
    use std::sync::atomic::Ordering;

    #[test]
    fn a_config_parse_error_is_published_without_its_source_line() {
        let parsed = toml::from_str::<toml::Table>("token = hunter2");
        let error = parsed
            .context("Failed to parse config.toml")
            .context("ensuring sandbox container")
            .unwrap_err();
        assert_eq!(
            launch_error_text(&error),
            "ensuring sandbox container: Failed to parse config.toml"
        );
    }

    fn sandboxed(built_for: Option<&str>) -> Instance {
        let mut instance = Instance::new("claude", "/tmp/aoe-provider-stamp");
        instance.source_profile = "default".into();
        instance.view = crate::session::View::Structured;
        instance.agent_provider = Some("vertex".into());
        instance.sandbox_info = Some(SandboxInfo {
            provider: built_for.map(str::to_owned),
            enabled: true,
            container_id: Some("old-container".into()),
            image: "alpine:latest".into(),
            container_name: "aoe-sandbox-stamp".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: Some("/old-workdir".into()),
            workspace_root_identity: None,
        });
        instance
    }

    async fn native(
        instance: &Instance,
    ) -> (Arc<crate::server::AppState>, Arc<NativeSessionStore>) {
        crate::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![instance.clone()],
        );
        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let (store, ()) = NativeSessionStore::open_for_launch(state.clone(), instance, ())
            .await
            .unwrap();
        (state, store)
    }

    #[cfg(unix)]
    fn construction_instance(project: &std::path::Path) -> Instance {
        let mut instance = sandboxed(None);
        instance.project_path = project.to_string_lossy().into_owned();
        instance.tool = "bash".into();
        instance.agent_provider = None;
        instance.sandbox_store_generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
        let sandbox = instance.sandbox_info.as_mut().unwrap();
        sandbox.container_id = None;
        sandbox.container_name = crate::containers::DockerContainer::generate_name(&instance.id);
        sandbox.container_workdir = None;
        instance
    }

    #[cfg(unix)]
    async fn construct_for_test(
        store: Arc<NativeSessionStore>,
        mut instance: Instance,
    ) -> (Instance, crate::containers::DockerContainer, bool) {
        tokio::task::spawn_blocking(move || -> Result<_> {
            let (container, created) = instance.ensure_container_with_hook_in(
                &*store,
                &tokio_util::sync::CancellationToken::new(),
                None,
                Instance::mint_before_start_env,
            )?;
            Ok((instance, container, created))
        })
        .await
        .unwrap()
        .unwrap()
    }

    #[cfg(unix)]
    fn seed_running_resource(root: &std::path::Path, id: &str, name: &str) {
        let resource = root.join("resources").join(id);
        std::fs::create_dir(&resource).unwrap();
        let generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION.to_string();
        for (field, value) in [
            ("name", name),
            ("workdir", "/workspace/project"),
            ("generation", generation.as_str()),
            ("agent", ""),
            ("fingerprint", ""),
            ("running", "true"),
        ] {
            std::fs::write(resource.join(field), value).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn reusing_a_container_replaces_a_stale_stored_id() {
        use crate::session::DirectoryIdentity;
        let stale = DirectoryIdentity { dev: 1, ino: 2 };
        let labelled = DirectoryIdentity { dev: 7, ino: 42 };
        // Adoption takes the identity from the container's own label: a labelled
        // container restores it, an unlabelled one clears the stored value.
        for (label, expected) in [(Some("7:42"), Some(labelled)), (None, None)] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let sandbox = instance.sandbox_info.as_mut().unwrap();
            sandbox.container_id = Some("replaced-long-ago".into());
            sandbox.workspace_root_identity = Some(stale);
            let name = sandbox.container_name.clone();
            seed_running_resource(runtime.path(), "live-id", &name);
            let root = runtime.path().join("resources/live-id/root");
            match label {
                Some(label) => std::fs::write(root, label).unwrap(),
                None => std::fs::remove_file(root).unwrap_or(()),
            }
            let (_state, store) = native(&instance).await;
            let (built, _container, created) = construct_for_test(store, instance).await;
            assert!(!created);
            let sandbox = built.sandbox_info.unwrap();
            assert_eq!(sandbox.container_id.as_deref(), Some("live-id"));
            assert_eq!(sandbox.workspace_root_identity, expected, "{label:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_present_root_label_is_validated_even_when_empty() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let (_built, container, _created) = construct_for_test(store, instance).await;
        let root = runtime.path().join("resources/built-original/root");

        std::fs::remove_file(&root).unwrap_or(());
        assert_eq!(
            container.workspace_root_identity("built-original").unwrap(),
            None
        );
        std::fs::write(&root, "7:42").unwrap();
        assert!(container
            .workspace_root_identity("built-original")
            .unwrap()
            .is_some());
        for invalid in ["", "junk"] {
            std::fs::write(&root, invalid).unwrap();
            assert!(
                container.workspace_root_identity("built-original").is_err(),
                "{invalid:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn an_overridden_workspace_mount_is_refused_by_path_before_anything_runs() {
        let _app = crate::session::test_support::isolate_app_dir();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let set_volumes = |volumes: Vec<String>| {
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                config.sandbox.extra_volumes = volumes;
            })
            .unwrap();
        };
        let preflight = |instance: Instance, store: Arc<NativeSessionStore>, replacing: bool| async move {
            tokio::task::spawn_blocking(move || {
                instance.ensure_workspace_mount_is_project(&*store, replacing)
            })
            .await
            .unwrap()
        };

        set_volumes(Vec::new());
        preflight(instance.clone(), store.clone(), false)
            .await
            .unwrap();

        // The override's source does not exist: the conflict is still named.
        set_volumes(vec!["/nonexistent/elsewhere:/workspace/project".into()]);
        let error = preflight(instance.clone(), store.clone(), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        assert!(
            std::fs::read_dir(runtime.path().join("resources"))
                .unwrap()
                .next()
                .is_none(),
            "the preflight creates nothing"
        );

        // An existing container keeps its own bind when reused, but a planned
        // replacement is judged on the config that would replace it.
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        seed_running_resource(runtime.path(), "old", &name);
        preflight(instance.clone(), store.clone(), false)
            .await
            .unwrap();
        let error = preflight(instance.clone(), store.clone(), true)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        // A container built for another tool is replaced by the launch.
        std::fs::write(runtime.path().join("resources/old/agent"), "another-tool").unwrap();
        let error = preflight(instance, store, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        assert!(
            runtime.path().join("resources").join("old").exists(),
            "the refused replacement leaves the old container"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_reused_container_is_judged_at_its_live_workdir_not_a_stale_pin() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.sandbox_info.as_mut().unwrap().container_workdir = Some("/stale".into());
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        seed_running_resource(runtime.path(), "old", &name);
        let resource = runtime.path().join("resources/old");
        std::fs::write(resource.join("workdir"), "/live").unwrap();
        let bind = |source: &str, target: &str| {
            format!(r#"{{"Type":"bind","Source":"{source}","Destination":"{target}","RW":true}}"#)
        };
        std::fs::write(
            resource.join("mounts"),
            format!(
                "[{},{}]",
                bind(&project.to_string_lossy(), "/live"),
                bind("/nonexistent/elsewhere", "/stale")
            ),
        )
        .unwrap();
        let (_state, store) = native(&instance).await;
        tokio::task::spawn_blocking(move || {
            instance.ensure_workspace_mount_is_project(&*store, false)
        })
        .await
        .unwrap()
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_shared_credential_replacement_is_checked_before_the_container_is_removed() {
        let app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            config.sandbox.extra_volumes = vec!["/nonexistent/elsewhere:/workspace/project".into()];
        })
        .unwrap();
        let claude = app.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join(".credentials.json"),
            crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
        )
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.tool = "claude".into();
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        // Built before its agent shared a credential file: the label is empty.
        seed_running_resource(runtime.path(), "old", &name);
        std::fs::write(runtime.path().join("resources/old/running"), "false").unwrap();
        let (_state, store) = native(&instance).await;

        let structured_store = store.clone();
        let mut structured = instance.clone();
        let error = tokio::task::spawn_blocking(move || {
            structured.ensure_container_with_hook_in(
                &*structured_store,
                &tokio_util::sync::CancellationToken::new(),
                None,
                Instance::mint_before_start_env,
            )
        })
        .await
        .unwrap()
        .expect_err("the Structured launch is refused")
        .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        assert!(
            runtime.path().join("resources/old").exists(),
            "the refused replacement leaves the old container"
        );

        let mut terminal = instance;
        terminal.view = crate::session::View::Terminal;
        let (_built, _container, created) = construct_for_test(store, terminal).await;
        assert!(created, "a Terminal launch still replaces it");
        assert!(!runtime.path().join("resources/old").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_stopped_containers_old_bind_is_judged_where_it_is_reused() {
        let app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let claude = app.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(
            claude.join(".credentials.json"),
            crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
        )
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        instance.tool = "claude".into();
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = instance
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        // Stopped, with an old bind that mounts the workspace from elsewhere.
        seed_running_resource(runtime.path(), "old", &name);
        let resource = runtime.path().join("resources/old");
        std::fs::write(resource.join("running"), "false").unwrap();
        std::fs::write(
            resource.join("mounts"),
            r#"[{"Type":"bind","Source":"/nonexistent/elsewhere","Destination":"/workspace/project","RW":true}]"#,
        )
        .unwrap();
        let (_state, store) = native(&instance).await;
        let launch = |mut instance: Instance, store: Arc<NativeSessionStore>| async move {
            tokio::task::spawn_blocking(move || {
                instance
                    .ensure_container_with_hook_in(
                        &*store,
                        &tokio_util::sync::CancellationToken::new(),
                        None,
                        Instance::mint_before_start_env,
                    )
                    .map(|(_, created)| created)
            })
            .await
            .unwrap()
        };
        let preflight = |instance: Instance, store: Arc<NativeSessionStore>| async move {
            tokio::task::spawn_blocking(move || {
                instance.ensure_workspace_mount_is_project(&*store, false)
            })
            .await
            .unwrap()
        };

        // Same credential label: the container is reused, so its old bind is refused
        // before it starts.
        std::fs::write(resource.join("shared"), "/root/.claude/.credentials.json").unwrap();
        let error = launch(instance.clone(), store.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("extra_volumes"), "{error}");
        // The launch finished the pending store move; nothing else replaces it now.
        preflight(instance.clone(), store.clone()).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(resource.join("running")).unwrap(),
            "false",
            "the refused reuse never starts the container"
        );

        // A credential mismatch replaces it, so the corrected planned mount decides.
        std::fs::write(resource.join("shared"), "").unwrap();
        preflight(instance.clone(), store.clone()).await.unwrap();
        assert!(launch(instance, store).await.unwrap());
        assert_ne!(
            std::fs::read_to_string(resource.join("name")).unwrap(),
            name
        );
    }

    /// Every launch after a Daemon restart, which empties the row's `before_start` result,
    /// keeps the container and its writable layer exactly while the environment it was
    /// created with is what a new one would get, and is refused, with the container kept, when
    /// AoE cannot tell. The hook runs once per launch.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_switch_after_a_daemon_restart_resolves_the_hook_before_it_discards() {
        const PROJECT: &str = "ANTHROPIC_VERTEX_PROJECT_ID";
        let _env = crate::session::test_support::EnvGuard::unset(&[
            PROJECT,
            "CLAUDE_CODE_USE_BEDROCK",
            "ANTHROPIC_VERTEX_REGION",
            "CLOUD_ML_REGION",
            "GOOGLE_APPLICATION_CREDENTIALS",
        ])
        .and_set("CLAUDE_CODE_USE_VERTEX", "1")
        .and_set("SHELL", "/bin/sh");
        const PROJ: &str = "ANTHROPIC_VERTEX_PROJECT_ID=proj";
        const PROJ2: &str = "ANTHROPIC_VERTEX_PROJECT_ID=proj2";
        const MOVED: &str = "CLAUDE_CODE_USE_VERTEX=1 ANTHROPIC_VERTEX_PROJECT_ID=proj";
        let (vertex, proj, proj2) = (Some("vertex"), Some("proj"), Some("proj2"));
        // The user's `--env-file`: none, or its text, missing at the launch when `GONE`.
        const GONE: &str = "gone";
        const OTHER: &str = "OTHER=1\n";
        const OTHER_PROJ: &str = "OTHER=1\nANTHROPIC_VERTEX_PROJECT_ID=proj\n";
        let (kept, replaced, refused) = (Ok(true), Ok(false), Err(()));
        // (agent, pick, host value, hook lines and env file at creation, the same at the
        // launch, whether the container is kept or the launch refused).
        #[rustfmt::skip]
        let rows = [
            ("work-claude", vertex, (proj, PROJ, ""), (proj, PROJ2, ""), kept),
            ("work-claude", vertex, (proj, PROJ, ""), (proj2, PROJ, ""), replaced),
            ("work-claude", vertex, (proj, PROJ, ""), (proj2, PROJ2, ""), replaced),
            ("work-claude", vertex, (proj, "", ""), (None, PROJ, ""), kept),
            ("codex", None, (proj, "", ""), (None, MOVED, ""), kept),
            ("claude", vertex, (proj, "", ""), (None, "", ""), replaced),
            // 774a86c370 kept it: any env file excused every variable the plan left unset.
            ("claude", vertex, (proj, "", OTHER), (None, "", OTHER), replaced),
            ("codex", None, (proj, "", OTHER), (None, "", OTHER), replaced),
            // 774a86c370 kept it, as here.
            ("claude", vertex, (None, "", OTHER_PROJ), (None, "", OTHER_PROJ), kept),
            ("claude", vertex, (proj, "", OTHER), (None, "", OTHER_PROJ), kept),
            // 774a86c370 kept it without the variable.
            ("claude", vertex, (None, "", OTHER), (None, "", OTHER_PROJ), replaced),
            // 774a86c370 removed it, then failed to create another from the missing file.
            ("claude", vertex, (proj, "", OTHER), (proj2, "", GONE), refused),
        ];
        const UNSEEN: &str = "OTHER=1\nANTHROPIC_VERTEX_PROJECT_ID=unseen\n";
        const UNSEEN_MOUNT: &str = r#"[{"Type":"bind","Source":"/etc/hosts","Destination":"/root/.config/gcloud/application_default_credentials.json","RW":false}]"#;
        const IGNORED: &str = "ignored-image-volume";
        // What the runtime adds to each container unasked. 411a641a40 replaced the refused.
        #[rustfmt::skip]
        let unseen = [
            ("unseen-env", UNSEEN, ("claude", vertex, (None, "", ""), (None, "", ""), refused)),
            ("unseen-env", UNSEEN, ("claude", vertex, (None, "", OTHER), (None, "", UNSEEN), kept)),
            ("unseen-env", UNSEEN, ("claude", vertex, (proj, "", ""), (proj, "", ""), kept)),
            ("unseen-mounts", UNSEEN_MOUNT, ("claude", vertex, (None, "", ""), (None, "", ""), refused)),
            // On Podman with `image_volume_mode = "ignore"`, the image now declares a volume
            // under a mount of the user's. e6bc56225b replaced it.
            (IGNORED, "", ("claude", vertex, (None, "", ""), (None, "", ""), refused)),
        ];
        let rows = rows.into_iter().map(|row| ("", "", row)).chain(unseen);
        for (row, running) in rows.flat_map(|row| [(row, false), (row, true)]) {
            let (added, content, (agent, pick, then, now, expected)) = row;
            let ((host_then, hook_then, file_then), (host_now, hook_now, file_now)) = (then, now);
            let case = format!("{row:?} running={running}");
            let set_host = |value: Option<&str>| match value {
                Some(value) => std::env::set_var(PROJECT, value),
                None => std::env::remove_var(PROJECT),
            };
            set_host(host_then);
            let app = crate::session::test_support::isolate_app_dir();
            let counter = app.path().join("hook-runs");
            let env_file = app.path().join("user.env");
            let user_config = app.path().join("user-config");
            let ignored = added == IGNORED;
            let hook = |lines: &str| {
                let counter = crate::session::environment::shell_escape(&counter.to_string_lossy());
                vec![format!(
                    "echo x >> {counter}; for line in {lines}; do echo $line; done"
                )]
            };
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                if ignored {
                    c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Podman;
                    let volume = format!("{}:/root/.config", user_config.display());
                    c.sandbox.extra_volumes = vec![volume];
                }
                let detect_as = &mut c.session.agent_detect_as;
                detect_as.insert("work-claude".into(), "claude".into());
                c.host_hooks.before_start = hook(hook_then);
                if !file_then.is_empty() {
                    let path = env_file.to_string_lossy().into_owned();
                    c.sandbox.extra_run_args = vec!["--env-file".into(), path];
                }
            })
            .unwrap();
            std::fs::write(&env_file, file_then).unwrap();
            let claude = app.path().join(".claude");
            std::fs::create_dir_all(&claude).unwrap();
            let credential =
                crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2);
            std::fs::write(claude.join(".credentials.json"), credential).unwrap();
            let (runtime, _path) = construction_runtime();
            if ignored {
                let bin = runtime.path().join("bin");
                std::os::unix::fs::symlink(bin.join("docker"), bin.join("podman")).unwrap();
                std::fs::create_dir_all(user_config.join("gcloud")).unwrap();
                let file = "gcloud/application_default_credentials.json";
                std::fs::write(user_config.join(file), "").unwrap();
            } else if !added.is_empty() {
                std::fs::write(runtime.path().join(added), content).unwrap();
            }
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            (instance.tool, instance.agent_name) = ("claude".into(), Some("claude".into()));
            instance.agent_provider = pick.map(String::from);
            instance.sandbox_info.as_mut().unwrap().provider = pick.map(String::from);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let (_state, store) = native(&instance).await;
            let (mut built, _, created) = construct_for_test(store.clone(), instance).await;
            assert!(created, "{case}");
            let resource = runtime.path().join("resources/built-original");
            std::fs::write(resource.join("running"), running.to_string()).unwrap();
            std::fs::write(resource.join("shared"), "/root/.claude/.credentials.json").unwrap();
            std::fs::write(resource.join("layer"), "").unwrap();
            if ignored {
                let mount = serde_json::json!([{
                    "Type": "bind", "Source": user_config, "Destination": "/root/.config", "RW": true,
                }]);
                std::fs::write(resource.join("mounts"), mount.to_string()).unwrap();
                let image = r#"[null,{"/root/.config/gcloud":{}}]"#;
                std::fs::write(runtime.path().join("image-config"), image).unwrap();
            }
            crate::session::config::update_config(|c| c.host_hooks.before_start = hook(hook_now))
                .unwrap();
            set_host(host_now);
            match file_now {
                GONE => std::fs::remove_file(&env_file).unwrap(),
                text => std::fs::write(&env_file, text).unwrap(),
            }
            let sandbox = built.sandbox_info.as_mut().unwrap();
            sandbox.before_start_env.clear();
            let name = sandbox.container_name.clone();
            std::fs::write(runtime.path().join("next-id"), "replacement").unwrap();
            let launched = tokio::task::spawn_blocking(move || {
                let hook = &mut Instance::mint_before_start_env;
                built.ensure_sandbox_launchable_for(&*store, (Some(agent), None), &[], hook)?;
                built.ensure_structured_agent_container_in(&*store, hook, None)
            })
            .await
            .unwrap();
            assert!(
                resource.join("layer").exists(),
                "{case}: kept until recorded"
            );
            let layer = std::fs::read_to_string(resource.join("name")).unwrap() == name;
            match launched {
                Ok(_) => assert_eq!(Ok(layer), expected, "{case}"),
                Err(error) => {
                    let unknown = error.downcast_ref::<crate::containers::error::DockerError>();
                    assert!(
                        matches!(
                            unknown,
                            Some(
                                crate::containers::error::DockerError::ProviderInputUnknown { .. }
                            )
                        ),
                        "{case}: {error:#}"
                    );
                    assert_eq!((expected, layer), (refused, true), "{case}");
                }
            }
            let runs = std::fs::read_to_string(&counter).unwrap().lines().count();
            assert_eq!(runs, 2, "{case}: creation and this launch");
        }
    }

    /// Whatever replaces a container, a replacement that cannot come up keeps it and its
    /// writable layer. Each launch is repeated without the failure, and then replaces it, and
    /// removes it once the row records the new one.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_replacement_that_fails_keeps_the_container_it_would_replace() {
        let _env = crate::session::test_support::EnvGuard::unset(&[]).and_set("SHELL", "/bin/sh");
        // (what the container differs in, whether it runs); `move` differs in nothing, but its
        // agent's store is pending a move, which sets a stopped container aside for good.
        let containers = [
            ("providers", true),
            ("providers", false),
            ("agent", true),
            ("agent", false),
            ("generation", false),
            ("move", false),
        ];
        // `create`, `start` and `exit`: `run` refuses, leaves a container that never started,
        // or one that stopped at once.
        let rows =
            containers.map(|row| ["pull", "hook", "create", "start", "exit"].map(|f| (f, row)));
        for (fails, (differs, running)) in rows.into_iter().flatten() {
            let case = format!("{fails} {differs} running={running}");
            let app = crate::session::test_support::isolate_app_dir();
            let hook = |lines: Vec<String>| {
                crate::session::config::update_config(|config| {
                    config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                    config.host_hooks.before_start = lines;
                })
                .unwrap()
            };
            let (runtime, _path) = construction_runtime();
            let no_image = runtime.path().join("no-image");
            let run_fails = runtime.path().join("run-fails");
            match fails {
                "pull" => {
                    hook(Vec::new());
                    std::fs::write(&no_image, "").unwrap();
                }
                "hook" => hook(vec!["exit 1".into()]),
                run => {
                    hook(Vec::new());
                    std::fs::write(&run_fails, run).unwrap();
                }
            }
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = &instance.sandbox_info.as_ref().unwrap().container_name;
            seed_running_resource(runtime.path(), "old", name);
            let old = runtime.path().join("resources/old");
            std::fs::write(old.join("layer"), "").unwrap();
            let (field, value) = match differs {
                "providers" => (differs, r#"["AOE_TEST_OLD"]"#),
                "agent" => (differs, "another-tool"),
                "generation" => (differs, "1"),
                _ => ("shared", "/root/.claude/.credentials.json"),
            };
            std::fs::write(old.join(field), value).unwrap();
            if differs == "providers" {
                std::fs::write(old.join("env"), "AOE_TEST_OLD=1\n").unwrap();
            }
            if differs == "move" {
                instance.tool = "claude".into();
                let claude = app.path().join(".claude");
                std::fs::create_dir_all(&claude).unwrap();
                let credential =
                    crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2);
                std::fs::write(claude.join(".credentials.json"), credential).unwrap();
                // Without it the store move does nothing.
                std::fs::write(
                    crate::session::get_app_dir()
                        .unwrap()
                        .join(".schema_version"),
                    crate::migrations::current_schema_version().to_string(),
                )
                .unwrap();
                assert!(instance.sandbox_store_move_pending());
            }
            std::fs::write(old.join("running"), running.to_string()).unwrap();
            let (_state, store) = native(&instance).await;
            let launch = || {
                let (mut instance, store) = (instance.clone(), store.clone());
                tokio::task::spawn_blocking(move || {
                    let hook = &mut Instance::mint_before_start_env;
                    let (container, created) =
                        instance.ensure_structured_agent_container_in(&*store, hook, None)?;
                    publish_built_sandbox(&store, &instance, &container, created)?;
                    Ok::<_, anyhow::Error>(created)
                })
            };
            let error = launch().await.unwrap().expect_err(&case);
            let pull = matches!(
                error.downcast_ref(),
                Some(crate::containers::error::DockerError::ImagePullFailed { .. })
            );
            assert_eq!(pull, fails == "pull", "{case}: {error:#}");
            assert!(old.join("layer").exists(), "{case}");
            let ran = !matches!(fails, "pull" | "hook");
            let says = error.to_string();
            let plain = says.contains("AoE kept the old container and its files")
                && !["invalid argument", "already allocated"]
                    .iter()
                    .any(|raw| says.contains(raw));
            assert_eq!(plain, ran, "{case}: {says}");
            assert_eq!(
                std::fs::read_to_string(old.join("running")).unwrap(),
                (running && !ran).to_string(),
                "{case}: only a new container stops it"
            );
            let left = std::fs::read_to_string(old.join("name")).unwrap();
            let expected = if ran && differs == "move" {
                format!("moved-{name}")
            } else {
                name.clone()
            };
            assert_eq!(left, expected, "{case}");
            let all = std::fs::read_dir(runtime.path().join("resources")).unwrap();
            assert_eq!(all.count(), 1, "{case}: nothing else is left");

            let runs = runtime.path().join("hook-runs");
            let counter = crate::session::environment::shell_escape(&runs.to_string_lossy());
            hook(vec![format!("echo x >> {counter}")]);
            let _ = std::fs::remove_file(&no_image);
            let _ = std::fs::remove_file(&run_fails);
            assert!(launch().await.unwrap().expect(&case), "{case}");
            assert!(!old.exists(), "{case}");
            let runs = std::fs::read_to_string(&runs).unwrap();
            assert_eq!(runs.lines().count(), 1, "{case}: one hook run");
        }
    }

    /// What a launch, or a removal, makes of the containers an interrupted one left.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn an_interrupted_replacement_is_settled_by_the_next_launch_or_a_delete() {
        // (the container in the old one's place, whether the row records it, the old one's name,
        // what ends up in use; `None`: refused, with nothing changed).
        let rows = [
            (None, false, "old", Some("old")),
            (Some("never-started"), false, "old", Some("old")),
            (Some("ran"), false, "old", Some("new")),
            (Some("ran"), true, "old", Some("new")),
            (Some("exits"), false, "old", None),
            (Some("exits"), true, "old", None),
            (Some("other-tool"), false, "old", None),
            (None, false, "moved", Some("built-original")),
            (
                Some("never-started"),
                false,
                "moved",
                Some("built-original"),
            ),
        ];
        for (row, delete) in rows.into_iter().flat_map(|row| [(row, false), (row, true)]) {
            let (new, recorded, aside, used) = row;
            let case = format!("{row:?} delete={delete}");
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            let resources = runtime.path().join("resources");
            seed_running_resource(runtime.path(), "old", &format!("{aside}-{name}"));
            std::fs::write(resources.join("old/running"), "false").unwrap();
            if let Some(state) = new {
                seed_running_resource(runtime.path(), "new", &name);
                let running = state == "other-tool";
                std::fs::write(resources.join("new/running"), running.to_string()).unwrap();
                std::fs::write(resources.join("new").join(state), "").unwrap();
                if running {
                    std::fs::write(resources.join("new/agent"), state).unwrap();
                }
            }
            let sandbox = instance.sandbox_info.as_mut().unwrap();
            sandbox.container_id = recorded.then(|| "new".to_owned());
            let mut left = Vec::new();
            if delete {
                let removed =
                    crate::containers::DockerContainer::from_session_id(&instance.id).discard();
                assert!(
                    matches!(removed, crate::containers::Teardown::Removed),
                    "{case}: {removed:?}"
                );
            } else {
                let (_state, store) = native(&instance).await;
                let launched = tokio::task::spawn_blocking(move || {
                    let hook = &mut Instance::mint_before_start_env;
                    let (container, created) =
                        instance.ensure_structured_agent_container_in(&*store, hook, None)?;
                    publish_built_sandbox(&store, &instance, &container, created)
                })
                .await
                .unwrap();
                assert_eq!(launched.is_ok(), used.is_some(), "{case}: {launched:?}");
                left.extend(match used {
                    Some(used) => vec![used],
                    None => vec!["new", "old"],
                });
                let current = resources.join(left[0]);
                assert_eq!(
                    std::fs::read_to_string(current.join("name")).unwrap(),
                    name,
                    "{case}"
                );
                assert_eq!(
                    std::fs::read_to_string(current.join("running")).unwrap(),
                    (new != Some("exits")).to_string(),
                    "{case}"
                );
            }
            let mut found: Vec<_> = std::fs::read_dir(&resources)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            found.sort();
            assert_eq!(found, left, "{case}");
        }
    }

    /// A restart that switches the tool sets the container aside, for its launch to replace.
    /// Only Recreate container removes it at once.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_tool_switch_keeps_the_container_that_recreate_removes() {
        use crate::session::{ContainerRuntimeName, OldContainer};
        let switch = |built_for: Option<&str>| OldContainer::Replace {
            built_for: built_for.map(str::to_owned),
        };
        // (runtime, asked for, the tool label, the old container's new name; `None`: removed).
        // `own`: built for the tool the session switches to, after a switch away from it failed.
        let rows = [
            ("docker", switch(Some("fish")), "own", Some("")),
            ("container", switch(Some("fish")), "own", Some("")),
            ("docker", switch(Some("fish")), "another-tool", Some("old-")),
            ("docker", switch(None), "", Some("moved-")),
            ("docker", OldContainer::Discard, "another-tool", None),
            ("container", switch(Some("fish")), "another-tool", Some("")),
            ("container", OldContainer::Discard, "another-tool", None),
        ];
        for row in rows {
            let case = format!("{row:?}");
            let (binary, asked, label, prefix) = row;
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = match binary {
                    "docker" => ContainerRuntimeName::Docker,
                    _ => ContainerRuntimeName::AppleContainer,
                };
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let bin = runtime.path().join("bin");
            std::os::unix::fs::symlink(bin.join("docker"), bin.join("container")).unwrap();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = &instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "old", name);
            let old = runtime.path().join("resources/old");
            let own = instance.container_agent_identity().unwrap();
            let built_for = if label == "own" { &own } else { label };
            std::fs::write(old.join("agent"), built_for).unwrap();
            let (_state, store) = native(&instance).await;
            let cleared = tokio::task::spawn_blocking(move || {
                let generation = instance.lifecycle_generation;
                instance.clear_reserved_restart_container(&*store, generation, asked)
            })
            .await
            .unwrap();
            let refused = prefix == Some("") && label != "own";
            assert_eq!(cleared.is_err(), refused, "{case}: {cleared:?}");
            let left = std::fs::read_to_string(old.join("name")).ok();
            assert_eq!(
                left,
                prefix.map(|prefix| format!("{prefix}{name}")),
                "{case}"
            );
        }
    }

    /// A restart into another tool that fails removes the container it built, also when the
    /// session had none to take back.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_failed_tool_switch_keeps_no_container_when_there_was_none() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let built = runtime.path().join("resources/built-original");
        let target = built.clone();
        tokio::task::spawn_blocking(move || {
            let built_for = Some("fish".into());
            let old = crate::session::OldContainer::Replace { built_for };
            let generation = instance.lifecycle_generation;
            assert!(instance.clear_reserved_restart_container(&*store, generation, old)?);
            let hook = &mut Instance::mint_before_start_env;
            let (container, _) =
                instance.ensure_structured_agent_container_in(&*store, hook, None)?;
            assert!(target.exists(), "precondition");
            container.undo_switch(&instance.container_agent_identity()?)?;
            anyhow::Ok(())
        })
        .await
        .unwrap()
        .unwrap();
        assert!(!built.exists());
    }

    /// No label says which tool an old container was built for. After a switch that fails, the
    /// new tool never runs in it, and switching back does.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn an_unlabelled_container_comes_back_only_for_the_tool_it_was_built_for() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let name = &instance.sandbox_info.as_ref().unwrap().container_name;
        seed_running_resource(runtime.path(), "old", name);
        let old = runtime.path().join("resources/old/name");
        let fails = runtime.path().join("run-fails");
        let (_state, store) = native(&instance).await;
        // Each step switches from one tool to the other, or only starts again (`None`).
        // The switch that creates a container is undone, as when its agent cannot start.
        for (from, to, run, created) in [
            (Some("fish"), "bash", "create", None),
            (None, "bash", "start", None),
            (Some("bash"), "fish", "create", Some(false)),
            (Some("fish"), "bash", "nothing", Some(true)),
            (None, "fish", "create", Some(false)),
        ] {
            let case = format!("{from:?} to {to}, {run} fails");
            let comes_back = to == "fish";
            std::fs::write(&fails, run).unwrap();
            let (store, mut instance) = (store.clone(), instance.clone());
            instance.tool = to.into();
            let launched = tokio::task::spawn_blocking(move || {
                store.commit(&mut |rows, _| {
                    rows[0].tool = to.into();
                    Ok(())
                })?;
                if let Some(from) = from {
                    let generation = instance.lifecycle_generation;
                    let old = crate::session::OldContainer::Replace {
                        built_for: Some(from.into()),
                    };
                    instance.clear_reserved_restart_container(&*store, generation, old)?;
                }
                let hook = &mut Instance::mint_before_start_env;
                let (container, created) =
                    instance.ensure_structured_agent_container_in(&*store, hook, None)?;
                if created {
                    container.undo_switch(to)?;
                }
                anyhow::Ok(created)
            })
            .await
            .unwrap();
            assert_eq!(launched.ok(), created, "{case}");
            let now = std::fs::read_to_string(&old).unwrap();
            assert_eq!(now == *name, comes_back, "{case}: {now}");
        }
    }

    /// Apple Container cannot rename one, so AoE keeps it and says how to go on. Removing it is
    /// the user's choice and still works.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn apple_container_refuses_every_replacement_and_still_removes_on_request() {
        let rows = [
            ("providers", true),
            ("providers", false),
            ("agent", true),
            ("agent", false),
            ("generation", false),
            ("move", false),
        ];
        for (differs, running) in rows {
            let case = format!("{differs} running={running}");
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime =
                    crate::session::ContainerRuntimeName::AppleContainer;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let bin = runtime.path().join("bin");
            std::os::unix::fs::symlink(bin.join("docker"), bin.join("container")).unwrap();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = &instance.sandbox_info.as_ref().unwrap().container_name;
            seed_running_resource(runtime.path(), "old", name);
            let old = runtime.path().join("resources/old");
            match differs {
                "providers" => {
                    std::fs::write(old.join("providers"), r#"["AOE_TEST_OLD"]"#).unwrap();
                    std::fs::write(old.join("env"), "AOE_TEST_OLD=1").unwrap();
                }
                "agent" => std::fs::write(old.join("agent"), "another-tool").unwrap(),
                "generation" => std::fs::write(old.join("generation"), "1").unwrap(),
                _ => {
                    instance.tool = "claude".into();
                    assert!(instance.sandbox_store_move_pending());
                }
            }
            std::fs::write(old.join("running"), running.to_string()).unwrap();
            let (_state, store) = native(&instance).await;
            let id = instance.id.clone();
            let error = tokio::task::spawn_blocking(move || {
                let hook = &mut Instance::mint_before_start_env;
                instance
                    .ensure_structured_agent_container_in(&*store, hook, None)
                    .map(|_| ())
            })
            .await
            .unwrap()
            .expect_err(&case);
            assert!(
                matches!(
                    error.downcast_ref(),
                    Some(crate::containers::error::DockerError::CannotReplace(_))
                ),
                "{case}: {error:#}"
            );
            assert!(error.to_string().contains("Recreate container"), "{case}");
            let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
            let changes = ["run", "stop", "start", "delete", "rename"];
            assert!(
                !calls
                    .lines()
                    .any(|call| changes.contains(&call.split(' ').next().unwrap())),
                "{case}: {calls}"
            );
            let removed = crate::containers::DockerContainer::from_session_id(&id).discard();
            assert!(
                matches!(removed, crate::containers::Teardown::Removed),
                "{case}: {removed:?}"
            );
            assert!(!old.exists(), "{case}");
        }
    }

    /// A switch its container stops leaves the session on what it has and says so: before the
    /// worker is stopped, or with a `before_start` hook after it, and then the worker is asked
    /// back.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_structured_switch_its_container_stops_changes_nothing() {
        use crate::session::ContainerRuntimeName::{AppleContainer, Docker};
        use axum::{extract::Path, extract::State, response::IntoResponse, Json};
        const PICK: &str = "CLAUDE_CODE_USE_VERTEX";
        let _env =
            crate::session::test_support::unset_claude_auth_routes().and_set("SHELL", "/bin/sh");
        // (runtime, what is switched, the pick before it, the case, what the user reads).
        // A case other than "early" gets past the check that runs before the worker stops.
        let rows = [
            (
                AppleContainer,
                "provider",
                None,
                "early",
                "remove the container",
            ),
            (
                AppleContainer,
                "agent",
                Some("vertex"),
                "early",
                "remove the container",
            ),
            (
                AppleContainer,
                "provider",
                None,
                "hook",
                "remove the container",
            ),
            (
                AppleContainer,
                "agent",
                Some("vertex"),
                "hook",
                "remove the container",
            ),
            (
                AppleContainer,
                "provider",
                None,
                "hook, stopped",
                "remove the container",
            ),
            (
                AppleContainer,
                "agent",
                Some("vertex"),
                "hook, stopped",
                "remove the container",
            ),
            (Docker, "provider", None, "early", "\"gone.env\""),
            (
                Docker,
                "provider",
                None,
                "other tool",
                "could not be started",
            ),
            (Docker, "provider", None, "no image", "couldn't pull image"),
            (
                Docker,
                "agent",
                Some("vertex"),
                "no image",
                "couldn't pull image",
            ),
            (
                Docker,
                "provider",
                None,
                "no image, stopped",
                "couldn't pull image",
            ),
        ];
        for (runtime_name, what, pick, kind, says) in rows {
            let case = format!("{runtime_name:?} {what} {kind}");
            let (hook, stopped) = (kind.starts_with("hook"), kind.ends_with("stopped"));
            let gone = runtime_name == Docker && !kind.starts_with("no image");
            let _app = crate::session::test_support::isolate_app_dir();
            let configure = |runtime_name, gone: bool| {
                crate::session::config::update_config(|config| {
                    config.sandbox.container_runtime = runtime_name;
                    if hook {
                        config.host_hooks.before_start = vec!["echo FOO=bar".into()];
                    }
                    if gone {
                        config.sandbox.extra_run_args =
                            vec!["--env-file".into(), "/private-dir/gone.env".into()];
                    }
                })
                .unwrap()
            };
            configure(Docker, false);
            let (runtime, _path) = construction_runtime();
            let bin = runtime.path().join("bin");
            std::os::unix::fs::symlink(bin.join("docker"), bin.join("container")).unwrap();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            (instance.tool, instance.agent_name) = ("claude".into(), Some("claude".into()));
            instance.agent_provider = pick.map(String::from);
            instance.sandbox_info.as_mut().unwrap().provider = pick.map(String::from);
            instance.agent_model = Some("a-model".into());
            if stopped {
                instance.status = crate::session::Status::Stopped;
                instance.mark_idle_dormant();
            }
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let id = instance.id.clone();
            let (state, store) = native(&instance).await;
            construct_for_test(store, instance).await;
            let env = pick.map_or("OTHER=1\n".into(), |_| format!("{PICK}=1\n"));
            let resource = runtime.path().join("resources/built-original");
            std::fs::write(resource.join("env"), env).unwrap();
            std::fs::write(resource.join("shared"), "/root/.claude/.credentials.json").unwrap();
            match kind {
                "other tool" => std::fs::write(resource.join("agent"), "another-tool").unwrap(),
                _ if kind.starts_with("no image") => {
                    std::fs::write(runtime.path().join("no-image"), "").unwrap()
                }
                _ => {}
            }
            configure(runtime_name, gone);
            let supervisor = &state.acp_supervisor;
            if !stopped {
                supervisor.test_insert_worker_cmd_recording(&id).await;
            }

            let (at, path) = (State(state.clone()), Path(id.clone()));
            let response = if what == "agent" {
                let body = serde_json::json!({ "target": "codex" });
                let body = Json(serde_json::from_value(body).unwrap());
                let switch = crate::server::api::switch_acp_agent(at, path, Ok(body));
                switch.await.into_response()
            } else {
                let body = serde_json::json!({ "provider": "vertex" });
                let body = Json(serde_json::from_value(body).unwrap());
                let switch = crate::server::api::switch_acp_provider(at, path, Ok(body));
                switch.await.into_response()
            };
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body)
                .unwrap_or_else(|_| panic!("{case}: {}", String::from_utf8_lossy(&body)));
            let message = body["message"].as_str().unwrap();
            let stays = format!("The session stays on its current {what}.");
            assert!(message.starts_with(&stays), "{case}: {message}");
            assert!(message.contains(says), "{case}: {message}");
            let way_out = message.contains("switch again") || message.contains("log");
            assert!(way_out, "{case}: {message}");
            assert!(!message.contains("private-dir"), "{case}: {message}");
            assert!(!message.contains("ry again"), "{case}: {message}");
            let early = kind == "early";
            assert_eq!(supervisor.is_running(&id).await, early, "{case}");
            let asked_back = supervisor.take_respawn_requests().contains(&id);
            assert_eq!(asked_back, !early && !stopped, "{case}");
            let row =
                crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);
            // The reconciler starts no worker for a dormant session.
            assert_eq!(row.is_idle_dormant(), stopped, "{case}");
            assert_eq!(row.status == crate::session::Status::Stopped, stopped);
            assert_eq!(row.agent_provider.as_deref(), pick, "{case}");
            let planned = row.sandbox_info.unwrap().provider;
            assert_eq!(planned.as_deref(), pick, "{case}");
            assert_eq!(row.agent_model.as_deref(), Some("a-model"), "{case}");
            assert_eq!(row.agent_name.as_deref(), Some("claude"), "{case}");
            assert!(resource.exists(), "{case}");
        }
    }

    /// A Structured agent switch keeps the old container, and the row on it, until the target
    /// runs and the switch is saved. Any other end takes it back, a cut off one with the next
    /// launch.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_structured_switch_keeps_the_old_container_until_it_is_saved() {
        use crate::server::test_support as support;
        use axum::{extract::Path, extract::State, response::IntoResponse, Json};
        use std::sync::atomic::Ordering;
        let _env = crate::session::test_support::unset_claude_auth_routes();
        let ends = [
            "saved",
            "saved, terminal",
            "no start",
            "no start, stopped",
            "signed out",
            "signed out, stopped",
            "limited",
            "unsaved",
            "disconnected",
            "cut off",
            "cut off, started",
            "cut off, terminal",
            "cut off, container stopped, terminal",
            "cut off, provider",
            "cut off, restart",
            "cut off, stop",
        ];
        let runs = ["agent", "provider"].map(|what| ends.map(|end| (what, end)));
        for (what, end) in runs.into_iter().flatten() {
            if end.ends_with("terminal") && !crate::tmux::is_tmux_available() {
                continue;
            }
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                let probe = toml::from_str("command = 'true'").unwrap();
                config.tools.insert("probe".into(), probe);
            })
            .unwrap();
            let app = crate::session::get_app_dir().unwrap();
            crate::tmux::tool_retirement::initialize(&app).unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            (instance.tool, instance.agent_name) = ("claude".into(), Some("claude".into()));
            instance.agent_provider = Some("vertex".into());
            instance.acp_session_id = Some("acp-old".into());
            instance.sandbox_info.as_mut().unwrap().provider = Some("vertex".into());
            let stopped = end.ends_with("stopped");
            if stopped {
                instance.status = crate::session::Status::Stopped;
                instance.mark_idle_dormant();
            }
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let id = instance.id.clone();
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            let resource = |of: &str| runtime.path().join("resources").join(of);
            let recorded = || {
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                row.sandbox_info.unwrap().container_id.unwrap()
            };

            let failure = Arc::new(std::sync::Mutex::new(None));
            let launching = Arc::new(tokio::sync::Notify::new());
            let opened = Arc::new(tokio::sync::Notify::new());
            let (held, started) = (failure.clone(), launching.clone());
            let save_waits = Arc::new(std::sync::Mutex::new(None));
            let saving = save_waits.clone();
            let go_on = opened.clone();
            let start = support::assigning_launcher();
            let old = resource("built-original");
            let launches = std::sync::atomic::AtomicUsize::new(0);
            let seat = Arc::new(std::sync::OnceLock::<std::sync::Weak<_>>::new());
            let at = seat.clone();
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |config, session| {
                assert!(old.exists(), "{what}, {end}: kept while the target starts");
                match end {
                    "cut off, provider" if launches.fetch_add(1, Ordering::SeqCst) == 1 => {
                        start(config, session)
                    }
                    "saved" => start(config, session),
                    "disconnected" | "saved, terminal" => {
                        let go_on = go_on.clone();
                        started.notify_one();
                        let start = start(config, session);
                        Box::pin(async move {
                            go_on.notified().await;
                            start.await
                        })
                    }
                    "cut off, started" => {
                        let state: Arc<crate::server::AppState> =
                            at.get().unwrap().upgrade().unwrap();
                        let (held, started) = (saving.clone(), started.clone());
                        let start = start(config, session.clone());
                        Box::pin(async move {
                            // The save waits for this, so the agent runs and the row is the old one.
                            let exclusion = LaunchExclusion::acquire(state, &session.0, true).await;
                            *held.lock().unwrap() = Some(exclusion.unwrap());
                            started.notify_one();
                            start.await
                        })
                    }
                    "unsaved" => {
                        let fails = support::fail_session_writes_for_test("default");
                        *held.lock().unwrap() = Some(fails);
                        start(config, session)
                    }
                    // The agent answers, then ends before it has a session.
                    "signed out" | "signed out, stopped" | "limited" => Box::pin(async move {
                        use crate::acp::state::{Event, RateLimitInfo, StartupCause};
                        let (client, events, _) =
                            crate::acp::acp_client::AcpClient::fake_for_test_cmd_recording(session);
                        let ended = if end == "limited" {
                            let info = RateLimitInfo::undated();
                            let reason = "rate_limited".into();
                            let initiator = None;
                            vec![
                                Event::RateLimit { info },
                                Event::Stopped { reason, initiator },
                            ]
                        } else {
                            vec![Event::AgentStartupError {
                                message: "Authentication required".into(),
                                cause: Some(StartupCause::AuthRequired),
                                scheduled_wake: false,
                            }]
                        };
                        for event in ended {
                            events.try_send(event).unwrap();
                        }
                        Ok(client)
                    }),
                    cut if cut.starts_with("cut off") => {
                        started.notify_one();
                        Box::pin(std::future::pending())
                    }
                    _ => Box::pin(async {
                        Err(crate::acp::acp_client::AcpError::Spawn("no adapter".into()))
                    }),
                }
            });
            support::seed_instances_on_disk_for_test("default", vec![instance.clone()]);
            let state =
                support::build_test_app_state_with_launcher(vec![instance.clone()], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            let open = NativeSessionStore::open_for_launch(state.clone(), &instance, ());
            let (store, ()) = open.await.unwrap();
            let (built, container, created) = construct_for_test(store.clone(), instance).await;
            let publish = move || publish_built_sandbox(&store, &built, &container, created);
            tokio::task::spawn_blocking(publish).await.unwrap().unwrap();
            assert_eq!(recorded(), "built-original");
            let shared = "/root/.claude/.credentials.json";
            std::fs::write(resource("built-original").join("shared"), shared).unwrap();
            std::fs::write(runtime.path().join("next-id"), "built-target").unwrap();
            if !stopped {
                state
                    .acp_supervisor
                    .test_insert_worker_cmd_recording(&id)
                    .await;
            }

            seat.set(Arc::downgrade(&state)).unwrap();
            let request = |what: &'static str| {
                let (state, id) = (state.clone(), id.clone());
                async move {
                    // The endpoint outlives its request. Only the end of the Daemon cuts it off.
                    let answer = if end.starts_with("cut off") {
                        let pick = if what == "agent" { "codex" } else { "api" };
                        crate::server::api::switch_for_test(state, id, what, pick).await
                    } else if what == "agent" {
                        let body = serde_json::from_value(serde_json::json!({"target": "codex"}));
                        let body = Ok(Json(body.unwrap()));
                        crate::server::api::switch_acp_agent(State(state), Path(id), body)
                            .await
                            .into_response()
                    } else {
                        let body = serde_json::from_value(serde_json::json!({"provider": "api"}));
                        let body = Ok(Json(body.unwrap()));
                        crate::server::api::switch_acp_provider(State(state), Path(id), body)
                            .await
                            .into_response()
                    };
                    let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
                    String::from_utf8_lossy(&body.unwrap()).into_owned()
                }
            };
            let open_terminal = || async {
                std::fs::write(resource("built-target").join("shared"), shared).unwrap();
                let terminal = crate::server::pane::ensure_native_container_terminal(
                    &state, &id, 0, None, false, None,
                );
                // The row is written by then. The shell ends at once: the fake runtime fails `exec`.
                if let Err(error) = terminal.await {
                    let ended = error.to_string() == "Auxiliary target is unavailable";
                    assert!(ended, "{what}, {end}: {error:#}");
                }
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                let _ = row.kill_container_terminal();
                assert_eq!(recorded(), "built-original", "{what}, {end}: terminal");
                assert!(
                    resource("built-original").exists(),
                    "{what}, {end}: terminal"
                );
            };
            let mut switch = Box::pin(request(what));
            let mut answer = tokio::select! {
                answer = &mut switch => answer,
                () = launching.notified() => String::new(),
            };
            if end == "saved, terminal" {
                let mut row = support::load_instances_from_disk_for_test("default").remove(0);
                let shell = crate::server::pane::ensure_native_container_terminal(
                    &state, &id, 0, None, false, None,
                );
                let refusal = shell.await.expect_err("a shell waits for the switch");
                let refused = refusal.is::<crate::server::pane::ShellDuringSwitch>();
                assert!(refused, "{what}: {refusal:#}");
                // Closing a terminal or a tool does not fail the switch.
                use crate::server::pane::{stop_native_auxiliary, AuxiliaryStopRequest};
                let target = crate::session::AuxiliaryTarget::Tool {
                    tool_name: "probe".into(),
                };
                let adoption = None;
                let body = crate::daemon::StopAuxiliaryBody { target, adoption };
                for close in [
                    AuxiliaryStopRequest::PairedTerminals { index: 1 },
                    AuxiliaryStopRequest::Target(body),
                ] {
                    let closed = stop_native_auxiliary(&state, &id, close).await;
                    closed.unwrap_or_else(|error| panic!("{what}: {error:#}"));
                }
                row.terminal_destination_preflight = true;
                let exclusion = LaunchExclusion::acquire(state.clone(), &id, true).await;
                let store =
                    NativeSessionStore::open_for_launch(state.clone(), &row, exclusion.unwrap());
                let (store, exclusion) = store.await.unwrap();
                let handoff = ensure_container_for_session(store, row, exclusion).await;
                let refusal = handoff.err().expect("a handoff waits for the switch");
                assert!(refusal.is::<SwitchUnfinished>(), "{refusal:#}");
                opened.notify_one();
                answer = switch.await;
            } else {
                if end == "cut off, started" {
                    let running = async {
                        while state.acp_supervisor.running_lease(&id).is_none() {
                            tokio::task::yield_now().await;
                        }
                    };
                    tokio::select! {
                        _ = &mut switch => panic!("{what}: the save waits"),
                        () = running => {}
                    }
                }
                drop(switch);
            }
            if end == "disconnected" {
                opened.notify_one();
                let done = async {
                    while state.acp_supervisor.is_switching(&id) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                };
                let limit = std::time::Duration::from_secs(20);
                tokio::time::timeout(limit, done).await.expect(what);
            }
            drop(failure.lock().unwrap().take());
            let succeeded = answer.contains("switch_seq") || answer.contains("model_cleared");
            assert_eq!(
                succeeded,
                end.starts_with("saved"),
                "{what}, {end}: {answer}"
            );
            let cause = match (end, what) {
                ("limited", _) => "usage limit",
                (end, "agent") if end.starts_with("signed out") => "is not signed in",
                (end, _) if end.starts_with("signed out") => "has no login",
                _ => "",
            };
            assert!(answer.contains(cause), "{what}, {end}: {answer}");
            let parked = state.acp_event_store.rate_limit_park(&id).is_some();
            assert!(!parked, "{what}, {end}");
            if end == "cut off, started" {
                // The runner keeps what the row had, and the next Daemon stops it for that.
                let lease = state.acp_supervisor.running_lease(&id).unwrap();
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                let from = crate::process::worker_registry::SwitchedFrom::of(&row);
                assert_eq!(lease.switched_from(), Some(from), "{what}, {end}");
                state.acp_supervisor.test_remove_worker(&id).await;
                drop(save_waits.lock().unwrap().take());
            }
            if end.starts_with("cut off") {
                assert!(resource("built-target").exists(), "precondition");
                assert_eq!(recorded(), "built-original", "{what}, {end}");
                if end.contains("container stopped") {
                    std::fs::write(resource("built-target").join("running"), "false").unwrap();
                }
                if end.ends_with("terminal") {
                    open_terminal().await;
                }
                if end.ends_with("stop") {
                    let query = axum::extract::Query(Default::default());
                    let (at, path) = (State(state.clone()), Path(id.clone()));
                    let answer = crate::server::api::shutdown_acp(at, path, query).await;
                    assert!(answer.into_response().status().is_success(), "{what}");
                    for of in ["built-original", "built-target"] {
                        let running = std::fs::read_to_string(resource(of).join("running"));
                        assert_eq!(running.unwrap(), "false", "{what}, {of}");
                    }
                }
                if end.ends_with("provider") {
                    std::fs::write(runtime.path().join("next-id"), "built-next").unwrap();
                    let answer = request("provider").await;
                    assert!(answer.contains("model_cleared"), "{what}, {end}: {answer}");
                    let row = support::load_instances_from_disk_for_test("default").remove(0);
                    assert_eq!(row.agent_provider.as_deref(), Some("api"), "{what}, {end}");
                    assert_eq!(recorded(), "built-next", "{what}, {end}");
                    assert!(!resource("built-original").exists(), "{what}, {end}");
                    assert!(!resource("built-target").exists(), "{what}, {end}");
                    continue;
                }
                let mut row = support::load_instances_from_disk_for_test("default").remove(0);
                let exclusion = LaunchExclusion::acquire(state.clone(), &id, true).await;
                let opened =
                    NativeSessionStore::open_for_launch(state.clone(), &row, exclusion.unwrap());
                let (store, exclusion) = opened.await.unwrap();
                if end.ends_with("restart") {
                    // Into another tool, which sets the old container aside in its turn.
                    row.tool = "codex".into();
                    let old = crate::session::OldContainer::Replace { built_for: None };
                    let restart = move || {
                        let generation = row.lifecycle_generation;
                        row.clear_reserved_restart_container(&*store, generation, old)
                    };
                    let set_aside = tokio::task::spawn_blocking(restart).await.unwrap();
                    assert!(set_aside.unwrap(), "{what}, {end}");
                    assert!(resource("built-original").exists(), "{what}, {end}");
                    assert!(!resource("built-target").exists(), "{what}, {end}");
                    continue;
                }
                let ensured =
                    ensure_container_holding_exclusion(store, row, exclusion, None, Vec::new())
                        .await;
                assert!(ensured.is_ok(), "{what}, {end}");
            }
            let saved = end.starts_with("saved") || end == "disconnected";
            let (kept, gone) = if saved {
                ("built-target", "built-original")
            } else {
                ("built-original", "built-target")
            };
            assert!(!resource(gone).exists(), "{what}, {end}");
            let named = std::fs::read_to_string(resource(kept).join("name")).unwrap();
            assert_eq!(named, name, "{what}, {end}");
            assert_eq!(recorded(), kept, "{what}, {end}");
            let row = support::load_instances_from_disk_for_test("default").remove(0);
            let moved = |to, from| if saved { to } else { from };
            let (agent, provider) = match what {
                "agent" => (moved("codex", "claude"), "vertex"),
                _ => ("claude", moved("api", "vertex")),
            };
            assert_eq!(row.agent_name.as_deref(), Some(agent), "{what}, {end}");
            let conversation = moved("acp-new", "acp-old");
            assert_eq!(
                row.acp_session_id.as_deref(),
                Some(conversation),
                "{what}, {end}"
            );
            let stopped = stopped || end == "cut off, stop";
            assert_eq!(row.is_idle_dormant(), stopped, "{what}, {end}");
            if saved {
                // A restart after a crash loads the row through the store of the switch.
                let lease = state.acp_supervisor.running_lease(&id).unwrap();
                let admission = lease.admission();
                let start = || Ok::<_, crate::acp::acp_client::AcpError>(());
                crate::acp::supervisor::with_durable_launch(admission, id.clone(), start)
                    .await
                    .unwrap_or_else(|error| panic!("{what}: {error}"));
            }
            assert_eq!(
                row.agent_provider.as_deref(),
                Some(provider),
                "{what}, {end}"
            );
            // The plan of the launch stays with it: the shared row takes the stored provider.
            let mut live = state.instances.read().await[0].clone();
            let stored = crate::session::Storage::new_unwatched("default").unwrap();
            live.reconcile_from_store(&stored).unwrap();
            let planned = live.sandbox_info.unwrap().provider;
            assert_eq!(planned.as_deref(), Some(provider), "{what}, {end}");
        }
    }

    /// A session may have no container, as after one was removed by hand. A switch that fails
    /// removes the one it built. One that a crash cuts off leaves one that a stop stops and the
    /// next start removes.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_failed_switch_keeps_no_container_when_there_was_none() {
        use crate::server::test_support as support;
        use crate::session::ContainerRuntimeName::{AppleContainer, Docker};
        use axum::extract::{Path, Query, State};
        let _env = crate::session::test_support::unset_claude_auth_routes();
        // Apple Container gives the new one the id that the row still has.
        let rows = [
            (AppleContainer, Some("built-target"), "fails"),
            (AppleContainer, Some("built-target"), "cut off"),
            (AppleContainer, Some("built-target"), "cut off, stop"),
            (Docker, None, "fails"),
            (Docker, None, "cut off, stop"),
        ];
        let runs = [("agent", "codex"), ("provider", "api")];
        for (what, pick, (binary, recorded, end)) in runs
            .into_iter()
            .flat_map(|(what, pick)| rows.map(|row| (what, pick, row)))
        {
            let case = format!("{what} {binary:?} {end}");
            let cut = end != "fails";
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|c| c.sandbox.container_runtime = binary)
                .unwrap();
            let (runtime, _path) = construction_runtime();
            let bin = runtime.path().join("bin");
            std::os::unix::fs::symlink(bin.join("docker"), bin.join("container")).unwrap();
            std::fs::write(runtime.path().join("next-id"), "built-target").unwrap();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut row = construction_instance(&project);
            (row.tool, row.agent_name) = ("claude".into(), Some("claude".into()));
            row.agent_provider = Some("vertex".into());
            let sandbox = row.sandbox_info.as_mut().unwrap();
            sandbox.provider = Some("vertex".into());
            sandbox.container_id = recorded.map(Into::into);
            let _hooks = ConstructionHookCleanup(row.id.clone());
            let id = row.id.clone();
            let built = runtime.path().join("resources/built-target");
            let stored = || {
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                let sandbox = row.sandbox_info.unwrap();
                (row.agent_name, sandbox.provider, sandbox.container_id)
            };
            support::seed_instances_on_disk_for_test("default", vec![row.clone()]);
            let before = stored();
            let launching = Arc::new(tokio::sync::Notify::new());
            let (started, target) = (launching.clone(), built.clone());
            let launcher: crate::acp::supervisor::Launcher = Arc::new(move |_, _| {
                assert!(target.exists(), "precondition");
                started.notify_one();
                Box::pin(async move {
                    if cut {
                        std::future::pending::<()>().await;
                    }
                    Err(crate::acp::acp_client::AcpError::Spawn("no adapter".into()))
                })
            });
            let state = support::build_test_app_state_with_launcher(vec![row], launcher);
            support::refresh_canonical_metadata_for_test(&state).await;
            let switch = crate::server::api::switch_for_test(state.clone(), id.clone(), what, pick);
            if cut {
                tokio::select! {
                    _ = switch => panic!("{case}: the launch waits"),
                    () = launching.notified() => {}
                }
                assert_eq!(stored(), before, "{case}");
                if end.ends_with("stop") {
                    let query = Query(Default::default());
                    let stop = crate::server::api::shutdown_acp(State(state), Path(id), query);
                    let status = axum::response::IntoResponse::into_response(stop.await).status();
                    assert!(status.is_success(), "{case}: {status}");
                    let running = std::fs::read_to_string(built.join("running")).unwrap();
                    assert_eq!(running, "false", "{case}");
                }
                // The next Daemon has only what is on disk. Its container gets the same id.
                std::fs::write(built.join("unsaved"), "").unwrap();
                std::fs::write(built.join("shared"), "/root/.claude/.credentials.json").unwrap();
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                let next = support::build_test_app_state(vec![row.clone()]);
                support::refresh_canonical_metadata_for_test(&next).await;
                row.ensure_switch_keeps_container("claude", Some("api"))
                    .unwrap_or_else(|error| panic!("{case}: {error:#}"));
                let exclusion = LaunchExclusion::acquire(next.clone(), &row.id, true).await;
                let opened = NativeSessionStore::open_for_launch(next, &row, exclusion.unwrap());
                let (store, exclusion) = opened.await.unwrap();
                ensure_container_for_session(store, row, exclusion)
                    .await
                    .unwrap_or_else(|error| panic!("{case}: {error:#}"));
                assert!(built.exists() && !built.join("unsaved").exists(), "{case}");
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                assert_eq!(row.unsaved_container, None, "{case}");
                assert_eq!(stored().2.as_deref(), Some("built-target"), "{case}");
                continue;
            } else {
                let answer = switch.await;
                assert!(!answer.status().is_success(), "{case}");
                let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
                assert!(calls.lines().any(|call| call.starts_with("run ")), "{case}");
                assert!(!built.exists(), "{case}");
                // The row may still hold the id of the switch. A container that a paired terminal
                // creates later does not carry it, so the next one keeps it.
                let row = support::load_instances_from_disk_for_test("default").remove(0);
                assert!(row.unsaved_container.is_some(), "{case}: precondition");
                let (_next, store) = native(&row).await;
                construct_for_test(store.clone(), row.clone()).await;
                std::fs::write(built.join("shared"), "/root/.claude/.credentials.json").unwrap();
                std::fs::write(built.join("running"), "false").unwrap();
                std::fs::write(built.join("file"), "").unwrap();
                let (_, _, created) = construct_for_test(store, row).await;
                assert!(!created && built.join("file").exists(), "{case}");
            }
            assert_eq!(stored(), before, "{case}");
        }
    }

    /// A provider switch is judged on the login its target needs, not on the one the row names.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_provider_switch_needs_the_login_of_its_target() {
        let _env = crate::session::test_support::unset_claude_auth_routes();
        for (from, to, held) in [("vertex", "api", true), ("api", "vertex", false)] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            (instance.tool, instance.agent_name) = ("claude".into(), Some("claude".into()));
            instance.agent_provider = Some(from.into());
            instance.sandbox_info.as_mut().unwrap().provider = Some(from.into());
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let id = instance.id.clone();
            let (state, store) = native(&instance).await;
            let (built, container, created) = construct_for_test(store.clone(), instance).await;
            let publish = move || publish_built_sandbox(&store, &built, &container, created);
            tokio::task::spawn_blocking(publish).await.unwrap().unwrap();
            let old = runtime.path().join("resources/built-original");
            std::fs::write(old.join("shared"), "/root/.claude/.credentials.json").unwrap();
            std::fs::write(runtime.path().join("next-id"), "built-target").unwrap();
            crate::session::config::update_config(|config| {
                config.sandbox.shared_credential =
                    crate::session::config::SharedCredentialMode::SeparateLogin;
            })
            .unwrap();

            let row =
                crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);
            let exclusion = LaunchExclusion::acquire(state.clone(), &id, true).await;
            let opened =
                NativeSessionStore::open_for_launch(state.clone(), &row, exclusion.unwrap());
            let (store, exclusion) = opened.await.unwrap();
            let store = store.switching_to(to);
            let agent = "claude".to_string();
            let ensured =
                ensure_container_for_switch(store, row, exclusion, agent, Some(to.into())).await;
            let refused = ensured.as_ref().err().map(|error| {
                assert!(
                    error.is::<crate::session::SandboxLoginRequired>(),
                    "{to}: {error:#}"
                );
            });
            assert_eq!(refused.is_some(), held, "{from} to {to}");
            assert!(old.exists(), "{from} to {to}");
            let built = runtime.path().join("resources/built-target").exists();
            assert_eq!(built, !held, "{from} to {to}");
            if held {
                drop(ensured);
                // The endpoint refuses it before it stops the agent.
                state
                    .acp_supervisor
                    .test_insert_worker_cmd_recording(&id)
                    .await;
                let answer =
                    crate::server::api::switch_for_test(state.clone(), id.clone(), "provider", to);
                let body = axum::body::to_bytes(answer.await.into_body(), usize::MAX).await;
                let body = String::from_utf8_lossy(&body.unwrap()).into_owned();
                assert!(body.contains("sandbox login"), "{body}");
                assert!(state.acp_supervisor.is_running(&id).await, "{body}");
                assert!(state.acp_supervisor.take_respawn_requests().is_empty());
            }
        }
    }

    /// A Terminal launch keeps the container it replaced until its pane exists, and one that
    /// fails in its `on_launch` hooks takes it back. The caller of a switch does, with the row.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_terminal_launch_keeps_the_old_container_past_its_hooks() {
        use crate::session::{LifecycleOperation, OldContainer, ResumeAttemptPolicy};
        for launch in ["switch", "restart", "start"] {
            let switched = launch == "switch";
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                // The fake runtime fails every `exec`.
                config.hooks.on_launch = vec!["true".into()];
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            instance.view = crate::session::View::Terminal;
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "old", &name);
            let old = runtime.path().join("resources/old");
            std::fs::write(old.join("agent"), "another-tool").unwrap();
            crate::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![instance.clone()],
            );
            let store = crate::session::Storage::open_unwatched("default").unwrap();
            tokio::task::spawn_blocking(move || {
                let named = || std::fs::read_to_string(old.join("name"));
                if launch == "start" {
                    instance
                        .start_with_size_opts_in(None, false, &store, true, None)
                        .expect_err("the hook failed");
                    assert_eq!(named()?, name, "{launch}");
                    return anyhow::Ok(());
                }
                let old_container = if switched {
                    OldContainer::Replace { built_for: None }
                } else {
                    OldContainer::Keep
                };
                let title_lock = crate::session::acquire_session_title_lock(&instance.id)?;
                let lifecycle_lock = store.acquire_instance_lifecycle_lock(&instance.id)?;
                let generation = instance.acquire_lifecycle_reservation(
                    &store,
                    LifecycleOperation::Launch,
                    None,
                )?;
                let reservation = instance.prepare_reserved_launch_hooks(
                    &store,
                    switched,
                    old_container.clone(),
                    crate::session::LaunchReservation {
                        generation,
                        revival: None,
                        title_lock,
                        lifecycle_lock,
                    },
                )?;
                instance.run_agent_launch_hooks(true, &store, None, Some(generation))?;
                assert!(old.exists(), "{launch}: kept past the new one's start");
                let options = crate::session::ResumeLaunchOptions {
                    resume_policy: ResumeAttemptPolicy::HonorAutoResumeSetting,
                    restart: switched,
                    old_container,
                    conversation_carry: None,
                };
                let timed_out = Err(anyhow::anyhow!("an on_launch hook timed out"));
                instance
                    .finish_reserved_launch(&store, None, options, reservation, timed_out)
                    .expect_err("the launch failed");
                assert!(old.exists(), "{launch}");
                if switched {
                    let identity = instance.container_agent_identity()?;
                    crate::containers::DockerContainer::from_session_id(&instance.id)
                        .undo_switch(&identity)?;
                }
                assert_eq!(named()?, name, "{launch}");
                anyhow::Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        }
    }

    /// A result resolved before a running container is replaced, after the admitted one
    /// expired, is gated as the admission gates it.
    /// Here the gate refuses it, so the writable layer stays. Not a row of the restart test:
    /// its Vertex pick passes the login gate whatever the hook emits.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_hook_result_resolved_before_a_discard_is_gated_first() {
        let app = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::unset(&[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ])
        .and_set("SHELL", "/bin/sh");
        let hook = |line: &str| {
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                c.sandbox.shared_credential =
                    crate::session::config::SharedCredentialMode::SeparateLogin;
                c.host_hooks.before_start = vec![format!("echo {line}")];
            })
            .unwrap()
        };
        hook("ANTHROPIC_API_KEY=sk-hook");
        let store_dir = app.path().join(".claude/sandbox-v2");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join(".credentials.json"), "{}").unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = construction_instance(&project);
        (instance.tool, instance.agent_name) = ("claude".into(), Some("claude".into()));
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (_state, store) = native(&instance).await;
        let (mut built, _, _) = construct_for_test(store.clone(), instance).await;
        // Holds an old agent's variable, so the launch would replace it.
        let resource = runtime.path().join("resources/built-original");
        std::fs::write(resource.join("providers"), r#"["AOE_TEST_OLD"]"#).unwrap();
        std::fs::write(resource.join("env"), "AOE_TEST_OLD=1\n").unwrap();
        std::fs::write(resource.join("shared"), "/root/.claude/.credentials.json").unwrap();
        std::fs::write(resource.join("layer"), "").unwrap();
        let error = tokio::task::spawn_blocking(move || {
            let run = &mut Instance::mint_before_start_env;
            built.ensure_sandbox_launchable_for(&*store, (None, None), &[], run)?;
            // A changed hook drops the admitted result, as its expiry would.
            hook("FOO=bar");
            built.ensure_structured_agent_container_in(&*store, run, None)
        })
        .await
        .unwrap()
        .expect_err("the gate refuses the replacement");
        assert!(
            error.is::<crate::session::SandboxLoginRequired>(),
            "{error:#}"
        );
        assert!(resource.join("layer").exists());
    }

    /// Configures a `before_start` hook that creates the returned path once it runs, and ends
    /// when a line is written to the returned FIFO.
    #[cfg(unix)]
    fn held_before_start_hook(dir: &std::path::Path) -> (std::path::PathBuf, std::fs::File) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let (up, go) = (dir.join("hook-up"), dir.join("hook-go"));
        assert!(std::process::Command::new("mkfifo")
            .arg(&go)
            .status()
            .unwrap()
            .success());
        // Held read-write, so the hook's open never blocks and its read waits for the line.
        let go_fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&go)
            .unwrap();
        let quoted = |path: &std::path::Path| {
            crate::session::environment::shell_escape(&path.to_string_lossy())
        };
        let hook = format!("touch {}; read line < {}", quoted(&up), quoted(&go));
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            c.host_hooks.before_start = vec![hook];
        })
        .unwrap();
        (up, go_fifo)
    }

    /// A stopped container of another agent, which a launch or shell of `instance` would replace.
    #[cfg(unix)]
    fn seed_replaceable_resource(
        root: &std::path::Path,
        instance: &Instance,
    ) -> std::path::PathBuf {
        let name = &instance.sandbox_info.as_ref().unwrap().container_name;
        seed_running_resource(root, "old", name);
        let old = root.join("resources/old");
        std::fs::write(old.join("agent"), "another-tool").unwrap();
        std::fs::write(old.join("running"), "false").unwrap();
        std::fs::write(old.join("layer"), "").unwrap();
        old
    }

    #[cfg(unix)]
    async fn hook_runs<T>(up: &std::path::Path, launch: &tokio::task::JoinHandle<T>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !up.exists() {
            assert!(
                !launch.is_finished(),
                "the launch ended before its hook ran"
            );
            assert!(std::time::Instant::now() < deadline, "the hook never ran");
            tokio::task::yield_now().await;
        }
    }

    /// A switch can begin while the hook of a sandbox shell runs with the guards given up.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_switch_begun_during_the_hook_keeps_a_shell_out() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let app = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::unset(&[]).and_set("SHELL", "/bin/sh");
        let (up, mut go_fifo) = held_before_start_hook(app.path());
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let old = seed_replaceable_resource(runtime.path(), &instance);
        let (state, _store) = native(&instance).await;
        let (at, id) = (state.clone(), instance.id.clone());
        let shell = tokio::spawn(async move {
            crate::server::pane::ensure_native_container_terminal(&at, &id, 0, None, false, None)
                .await
                .map(|_| ())
        });
        hook_runs(&up, &shell).await;
        let _switch = state.acp_supervisor.begin_switch_request(&instance.id);
        std::io::Write::write_all(&mut go_fifo, b"go\n").unwrap();
        let refusal = shell.await.unwrap().expect_err("the shell is refused");
        let refused = refusal.is::<crate::server::pane::ShellDuringSwitch>();
        assert!(refused, "{refusal:#}");
        assert!(old.join("layer").exists());
        let row =
            crate::server::test_support::load_instances_from_disk_for_test("default").remove(0);
        assert!(row.lifecycle_reservation.is_none());
    }

    /// The hook runs with the launch guards given up, so another launch can reserve the
    /// session's worker meanwhile; the old code then discarded the container under it. Its
    /// own test: the hook is held open on a FIFO while the test reserves the worker.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_worker_reserved_during_the_hook_keeps_the_container() {
        let app = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::unset(&[]).and_set("SHELL", "/bin/sh");
        let (up, mut go_fifo) = held_before_start_hook(app.path());
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let old = seed_replaceable_resource(runtime.path(), &instance);
        let (state, store) = native(&instance).await;
        let id = instance.id.clone();
        let exclusion = LaunchExclusion::acquire(state.clone(), &id, false)
            .await
            .unwrap();
        let launch = tokio::spawn(ensure_container_for_session_with_request_env(
            store,
            instance,
            exclusion,
            None,
            Vec::new(),
        ));
        hook_runs(&up, &launch).await;
        let _reservation = state
            .acp_supervisor
            .reserve_spawn(
                &id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                crate::process::worker_registry::ResumeAuthority::Explicit,
            )
            .await
            .unwrap();
        std::io::Write::write_all(&mut go_fifo, b"go\n").unwrap();
        let error = launch
            .await
            .unwrap()
            .err()
            .expect("the replacement is refused");
        assert_eq!(
            error.downcast_ref::<crate::session::LifecycleReservationError>(),
            Some(&crate::session::LifecycleReservationError::Superseded),
            "{error:#}"
        );
        assert!(old.join("layer").exists());
    }

    /// A worker reserved after the ownership check but before the hook is in the owner the
    /// hook release records, so the change alone does not show it.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_worker_reserved_before_the_hook_supersedes_a_replacing_launch() {
        for replacing in [true, false] {
            let _app = crate::session::test_support::isolate_app_dir();
            let instance = sandboxed(None);
            let (state, store) = native(&instance).await;
            let id = instance.id.clone();
            let mut exclusion = LaunchExclusion::acquire(state.clone(), &id, false)
                .await
                .unwrap();
            exclusion.replacing = replacing;
            let _other = state
                .acp_supervisor
                .reserve_spawn(
                    &id,
                    crate::acp::supervisor::ResumeKind::SpawnFirst,
                    crate::process::worker_registry::ResumeAuthority::Explicit,
                )
                .await
                .unwrap();
            exclusion.release_for_hook(&id);
            let taken_back =
                tokio::task::spawn_blocking(move || exclusion.reacquire(&instance, &store))
                    .await
                    .unwrap();
            assert_eq!(taken_back.is_err(), replacing);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn only_the_launch_that_owns_a_coming_up_worker_replaces_its_container() {
        for case in ["starting", "respawning", "own"] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = &instance.sandbox_info.as_ref().unwrap().container_name;
            seed_running_resource(runtime.path(), "old", name);
            let old = runtime.path().join("resources/old");
            // Another agent's and stopped, so a launch that may touch it replaces it.
            std::fs::write(old.join("agent"), "another-tool").unwrap();
            std::fs::write(old.join("running"), "false").unwrap();
            std::fs::write(old.join("layer"), "").unwrap();
            let (state, store) = native(&instance).await;
            let id = instance.id.clone();
            let supervisor = &state.acp_supervisor;
            let reservation = if case == "respawning" {
                supervisor.test_insert_worker(&id).await;
                supervisor.test_begin_respawn(&id).await;
                None
            } else {
                Some(
                    supervisor
                        .reserve_spawn(
                            &id,
                            crate::acp::supervisor::ResumeKind::SpawnFirst,
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        )
                        .await
                        .unwrap(),
                )
            };
            let mut exclusion = LaunchExclusion::acquire(state.clone(), &id, false)
                .await
                .unwrap();
            if case == "own" {
                exclusion = exclusion.holding(reservation.as_ref().unwrap().lease().clone());
            }
            let (_, exclusion) = ensure_container_for_session(store, instance, exclusion)
                .await
                .unwrap();
            assert_eq!(exclusion.occupied(), case != "own", "{case}");
            assert_eq!(old.join("layer").exists(), case != "own", "{case}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_container_terminal_leaves_another_workers_container() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        // (the agent; the container was built for another tool, or is absent)
        for (agent, rebuild) in [
            ("running without a container", true),
            ("running", true),
            ("starting", true),
            ("starting", false),
            ("in its hook", true),
            ("in its hook", false),
        ] {
            let case = format!("{agent} rebuild={rebuild}");
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let instance = construction_instance(&project);
            let name = &instance.sandbox_info.as_ref().unwrap().container_name;
            let absent = agent == "running without a container";
            let old = runtime.path().join("resources/old");
            if !absent {
                seed_running_resource(runtime.path(), "old", name);
                if rebuild {
                    std::fs::write(old.join("agent"), "another-tool").unwrap();
                }
                std::fs::write(old.join("layer"), "").unwrap();
            }
            let (state, store) = native(&instance).await;
            let supervisor = &state.acp_supervisor;
            let (mut lease, mut in_hook) = (None, None);
            match agent {
                "running" | "running without a container" => {
                    supervisor.test_insert_worker(&instance.id).await;
                }
                "starting" => {
                    let kind = crate::acp::supervisor::ResumeKind::SpawnFirst;
                    let by = crate::process::worker_registry::ResumeAuthority::Explicit;
                    lease = Some(
                        supervisor
                            .reserve_spawn(&instance.id, kind, by)
                            .await
                            .unwrap(),
                    );
                }
                _ => {
                    let mut exclusion =
                        LaunchExclusion::acquire(state.clone(), &instance.id, false)
                            .await
                            .unwrap();
                    exclusion.release_for_hook(&instance.id);
                    in_hook = Some(exclusion);
                }
            }
            let generation = || store.storage().load().unwrap()[0].lifecycle_generation;
            let admitted = generation();

            let opened = crate::server::pane::ensure_native_container_terminal(
                &state,
                &instance.id,
                0,
                None,
                false,
                None,
            )
            .await;
            drop((lease, in_hook));
            if absent {
                let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
                let created = calls.lines().any(|line| line.starts_with("run "));
                assert!(!created, "{case}: {calls}");
            } else {
                assert!(old.join("layer").exists(), "{case}");
            }
            assert_eq!(generation(), admitted, "{case}: the launch stays valid");
            // A running container of this tool is attached to, which ends no start.
            if !rebuild {
                // The shell ends at once: the fake runtime fails `exec`.
                if let Err(error) = opened {
                    let ended = error.to_string() == "Auxiliary target is unavailable";
                    assert!(ended, "{case}: {error:#}");
                }
                let _ = store.storage().load().unwrap()[0].kill_container_terminal();
                continue;
            }
            let error = opened.expect_err("the terminal is refused");
            let refused = if agent.starts_with("running") {
                error.is::<crate::session::ContainerHeldByWorker>()
            } else {
                error.is::<crate::session::AgentStillStarting>()
            };
            assert!(refused, "{case}: {error:#}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_container_terminal_keeps_a_launch_admitted_after_its_check() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let (state, store) = native(&instance).await;
        let exclusion = LaunchExclusion::acquire(state.clone(), &instance.id, false)
            .await
            .unwrap();
        let (sandbox, exclusion) =
            ensure_container_for_session(store.clone(), instance.clone(), exclusion)
                .await
                .unwrap();
        drop(exclusion);
        let mut terminal = instance.clone();
        terminal.sandbox_info = sandbox;
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let mut lease = None;
            // The store a container terminal is opened on, which a launch does not pin.
            let native =
                NativeSessionStore::open(state.clone(), &instance.source_profile, None).unwrap();
            // `admit` runs after the caller's look at the worker and before any reservation.
            terminal
                .start_container_terminal_with_hook_in(
                    0,
                    None,
                    &native,
                    false,
                    |_, _| {
                        lease = Some(handle.block_on(state.acp_supervisor.reserve_spawn(
                            &instance.id,
                            crate::acp::supervisor::ResumeKind::SpawnFirst,
                            crate::process::worker_registry::ResumeAuthority::Automatic,
                        ))?);
                        Ok(())
                    },
                    Instance::mint_before_start_env,
                )
                .unwrap();
            let launch = validate_launch(&*store, &instance);
            terminal.kill_container_terminal().unwrap();
            launch.expect("the admitted launch is still valid");
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_wake_during_a_container_terminal_bring_up_keeps_its_launch() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        use crate::server::acp_reconciler::{trigger_resume_background, ResumeTrigger};
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let rows = vec![instance.clone()];
        crate::server::test_support::seed_instances_on_disk_for_test("default", rows.clone());
        let state = crate::server::test_support::build_test_app_state_with_launcher(
            rows,
            crate::server::test_support::succeeding_launcher(),
        );
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        // Held by the web terminal while it opens.
        let lock = state.instance_lock(&instance.id).await;
        let held = lock.clone().lock_owned().await;
        let unwaited = Arc::strong_count(&lock);
        let handle = tokio::runtime::Handle::current();
        let (mut terminal, app) = (instance.clone(), state.clone());
        let wake = tokio::task::spawn_blocking(move || {
            let native =
                NativeSessionStore::open(app.clone(), &terminal.source_profile, None).unwrap();
            let mut wake = None;
            let admit = |row: &Instance, _| {
                let (service, id) = (app.session_service.clone(), row.id.clone());
                let task = handle.spawn(async move {
                    trigger_resume_background(
                        &service,
                        &id,
                        crate::process::worker_registry::ResumeAuthority::Explicit,
                        crate::server::sandbox_login::LaunchOrigin::Interactive,
                    )
                    .await
                });
                // Until it is admitted, or waits for the terminal.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !task.is_finished() && Arc::strong_count(&lock) == unwaited {
                    assert!(std::time::Instant::now() < deadline, "the wake stalled");
                    std::thread::yield_now();
                }
                wake = Some(task);
                Ok(())
            };
            let hook = Instance::mint_before_start_env;
            terminal
                .start_container_terminal_with_hook_in(0, None, &native, false, admit, hook)
                .unwrap();
            terminal.kill_container_terminal().unwrap();
            wake.unwrap()
        })
        .await
        .unwrap();
        drop(held);
        assert!(matches!(wake.await.unwrap(), Ok(ResumeTrigger::Started)));
        let ready = state.acp_supervisor.wait_until_ready(&instance.id).await;
        ready.expect("the wake's worker comes up");
        state.acp_supervisor.detach_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_reservation_free_terminal_refuses_what_changed_under_it() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        // The container exits or vanishes around attachment (possibly with another set
        // aside), or a Stop settles or a launch-owed handoff arrives before/during its hook.
        let cases = [
            "attach",
            "exit",
            "exit-late",
            "exit-aside",
            "gone-aside",
            "gone-id",
            "gone-label",
            "name-taken",
            "name-taken-exit",
            "name-taken-label",
            "name-taken-root",
            "replaced",
            "stop",
            "hook-exit",
            "handoff",
            "hook-handoff",
        ];
        for change in cases {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let (state, store) = native(&instance).await;
            let exclusion = LaunchExclusion::acquire(state.clone(), &instance.id, false)
                .await
                .unwrap();
            let (sandbox, exclusion) =
                ensure_container_for_session(store.clone(), instance.clone(), exclusion)
                    .await
                    .unwrap();
            drop(exclusion);
            let resource = runtime.path().join("resources/built-original");
            let mut terminal = instance.clone();
            terminal.sandbox_info = sandbox;
            let aside = runtime.path().join("resources/built-aside");
            let mut aside_name = None;
            match change {
                "attach" => {}
                "exit" => std::fs::write(resource.join("stops"), "").unwrap(),
                // Exits after the attachment's own recheck, before the pane is opened.
                "exit-late" => std::fs::write(resource.join("stops"), "3").unwrap(),
                // Gone after the recheck that reads the ID next.
                "gone-id" => std::fs::write(resource.join("vanishes"), "3").unwrap(),
                // Gone before the label read.
                "gone-label" => std::fs::write(resource.join("vanishes"), "0").unwrap(),
                // The ID read finds nothing, and a new ID holds the name right after.
                "name-taken" | "name-taken-exit" => {
                    std::fs::write(resource.join("id-misses"), "").unwrap();
                    if change == "name-taken-exit" {
                        std::fs::write(resource.join("stops"), "100").unwrap();
                    }
                }
                // Admission reads the agent label once. Fail its next read, inside the
                // attachment, and reuse the name before a fallback existence probe.
                "name-taken-label" => {
                    std::fs::write(resource.join("label-misses"), "1").unwrap();
                }
                // The same for the workspace label, which is read by ID.
                "name-taken-root" => std::fs::write(resource.join("root-misses"), "").unwrap(),
                "handoff" => {
                    store
                        .storage()
                        .update(|rows, _| {
                            rows[0].terminal_handoff = Some(Box::new(
                                crate::session::test_support::launch_owed_handoff(&rows[0]),
                            ));
                            Ok(())
                        })
                        .unwrap();
                }
                "replaced" => std::fs::write(resource.join("replaced"), "").unwrap(),
                "exit-aside" | "gone-aside" => {
                    let name = &instance.sandbox_info.as_ref().unwrap().container_name;
                    // Replaced by an unsaved switch, or set aside as another agent's.
                    let prefix = if change == "exit-aside" {
                        std::fs::write(resource.join("stops"), "1").unwrap();
                        let recorded = terminal.sandbox_info.as_mut().unwrap();
                        recorded.container_id = Some("built-aside".into());
                        "old".to_string()
                    } else {
                        use sha2::{Digest, Sha256};
                        std::fs::write(resource.join("vanishes"), "1").unwrap();
                        let digest = Sha256::digest(terminal.container_agent_identity().unwrap());
                        let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
                        format!("tool-{hex}")
                    };
                    std::fs::create_dir(&aside).unwrap();
                    std::fs::write(aside.join("name"), format!("{prefix}-{name}")).unwrap();
                    std::fs::write(aside.join("running"), "false").unwrap();
                    aside_name = Some(format!("{prefix}-{name}"));
                    let row = terminal.sandbox_info.clone();
                    store
                        .storage()
                        .update(|rows, _| {
                            rows[0].sandbox_info = row;
                            Ok(())
                        })
                        .unwrap();
                }
                _ => crate::session::config::update_config(|c| {
                    c.host_hooks.before_start = vec!["true".into()];
                })
                .unwrap(),
            }
            terminal
                .sandbox_info
                .as_mut()
                .unwrap()
                .before_start_env
                .clear();
            std::fs::write(runtime.path().join("calls"), "").unwrap();
            tokio::task::spawn_blocking(move || {
                let native =
                    NativeSessionStore::open(state.clone(), &instance.source_profile, None)
                        .unwrap();
                let generation = || store.storage().load().unwrap()[0].lifecycle_generation;
                let entry = generation();
                let mut stopped = None;
                let opened = terminal.start_container_terminal_with_hook_in(
                    0,
                    None,
                    &native,
                    false,
                    |_, _| Ok(()),
                    |launch: &mut Instance, config: &crate::session::LaunchConfig| {
                        if change == "hook-exit" {
                            std::fs::write(resource.join("running"), "false")?;
                            return launch.mint_before_start_env(config);
                        }
                        if change == "hook-handoff" {
                            (&native as &dyn SessionStore).update(|rows, _| {
                                rows[0].terminal_handoff = Some(Box::new(
                                    crate::session::test_support::launch_owed_handoff(&rows[0]),
                                ));
                                Ok(())
                            })?;
                            return launch.mint_before_start_env(config);
                        }
                        // A Stop is another caller, with its own copy of the row.
                        let held = launch.clone().acquire_lifecycle_reservation(
                            &native,
                            crate::session::LifecycleOperation::Stop,
                            None,
                        )?;
                        (&native as &dyn SessionStore).update(|rows, _| {
                            rows[0].release_lifecycle_reservation_if_owned(
                                crate::session::LifecycleOperation::Stop,
                                held,
                            );
                            Ok(())
                        })?;
                        stopped = Some(held);
                        launch.mint_before_start_env(config)
                    },
                );
                if change == "attach" {
                    let (pane, _) = opened.expect(change);
                    let calls = runtime.path().join("calls");
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    let mut exec = None;
                    while exec.is_none() && std::time::Instant::now() < deadline {
                        let logged = std::fs::read_to_string(&calls).unwrap();
                        let line = logged.lines().find(|line| line.starts_with("exec "));
                        exec = line.map(str::to_string);
                        std::thread::yield_now();
                    }
                    let _ = pane.kill();
                    let name = &instance.sandbox_info.as_ref().unwrap().container_name;
                    let exec = exec.expect("the pane runs the exec");
                    let args: Vec<&str> = exec.split_whitespace().collect();
                    assert!(args.contains(&"built-original"), "{args:?}");
                    assert!(!args.contains(&name.as_str()), "{args:?}");
                    return;
                }
                let error = opened.err().expect(change);
                assert!(!terminal.has_container_terminal(), "{change}");
                let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
                assert!(
                    calls.lines().all(|line| !matches!(
                        line.split_whitespace().next(),
                        Some("start" | "stop" | "run" | "create" | "rename" | "rm" | "exec")
                    )),
                    "{change}: {calls}"
                );
                if matches!(change, "handoff" | "hook-handoff") {
                    assert_eq!(
                        error.downcast_ref::<crate::session::LifecycleReservationError>(),
                        Some(&crate::session::LifecycleReservationError::Busy(
                            crate::session::LifecycleOperation::Launch,
                        )),
                        "{change}: {error:#}"
                    );
                    assert_eq!(generation(), entry, "{change}");
                    assert_eq!(
                        std::fs::read_to_string(resource.join("running")).unwrap(),
                        "true",
                        "{change}"
                    );
                    if change == "handoff" {
                        assert!(calls.is_empty(), "{change}: {calls}");
                    }
                    assert!(store.storage().load().unwrap()[0]
                        .terminal_handoff
                        .is_some());
                } else if change != "stop" {
                    let refused = error.is::<crate::session::ContainerNotAttachable>();
                    assert!(refused, "{change}: {error:#}");
                    assert_eq!(generation(), entry, "{change}");
                    assert!(store.storage().load().unwrap()[0]
                        .terminal_handoff
                        .is_none());
                    if change.starts_with("name-taken") {
                        let reused = resource.with_file_name("built-original-reused");
                        assert!(!resource.exists(), "{change}: the original ID is gone");
                        let name = std::fs::read_to_string(reused.join("name")).unwrap();
                        assert_eq!(
                            name,
                            instance.sandbox_info.as_ref().unwrap().container_name,
                            "{change}: a different ID holds the same name"
                        );
                        let running = std::fs::read_to_string(reused.join("running")).unwrap();
                        assert_eq!(
                            running,
                            if change == "name-taken-exit" {
                                "false"
                            } else {
                                "true"
                            },
                            "{change}: the replacement was not started or stopped"
                        );
                    } else if !["gone-aside", "gone-id", "gone-label", "replaced"].contains(&change)
                    {
                        let running = std::fs::read_to_string(resource.join("running")).unwrap();
                        assert_eq!(running, "false", "{change}: not restarted");
                    }
                    if let Some(name) = aside_name {
                        let kept = std::fs::read_to_string(aside.join("name")).unwrap();
                        assert_eq!(kept, name, "{change}: still aside");
                    }
                } else {
                    assert_eq!(Some(generation()), stopped, "{change}: precondition");
                    let refused = error.is::<crate::session::LifecycleReservationError>();
                    assert!(refused, "{change}: {error:#}");
                }
            })
            .await
            .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_terminal_brings_up_no_container_for_a_worker_that_arrived_in_its_hook() {
        for stopped in [false, true] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                c.host_hooks.before_start = vec!["true".into()];
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut terminal = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(terminal.id.clone());
            if stopped {
                let name = &terminal.sandbox_info.as_ref().unwrap().container_name;
                seed_running_resource(runtime.path(), "old", name);
                std::fs::write(runtime.path().join("resources/old/running"), "false").unwrap();
            }
            let (state, _store) = native(&terminal).await;
            tokio::task::spawn_blocking(move || {
                let native =
                    NativeSessionStore::open(state.clone(), &terminal.source_profile, None)
                        .unwrap();
                let opened = terminal.start_container_terminal_with_hook_in(
                    0,
                    None,
                    &native,
                    false,
                    |_, _| Ok(()),
                    |launch: &mut Instance, config: &crate::session::LaunchConfig| {
                        launch.keep_container = true;
                        launch.mint_before_start_env(config)
                    },
                );
                let error = opened.err().expect("refused");
                let held = error.is::<crate::session::ContainerHeldByWorker>();
                assert!(held, "stopped={stopped}: {error:#}");
                let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
                let came_up = |line: &str| line.starts_with("run ") || line.starts_with("start ");
                assert!(!calls.lines().any(came_up), "stopped={stopped}: {calls}");
            })
            .await
            .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_terminal_preflight_leaves_another_workers_container() {
        use crate::session::DestinationContainerDeferred;
        // (the worker's state; the pick changed; the container)
        for (worker, swap, container) in [
            ("running", true, "other-tool"),
            ("starting", true, "other-tool"),
            ("starting", false, "other-tool"),
            ("starting", false, "exits"),
            ("starting", false, "leftover"),
            ("running", false, "leftover"),
            ("running", false, "live"),
            ("starting", false, "live"),
            ("running", false, "gone"),
            ("absent", false, "stopped"),
        ] {
            let case = format!("worker={worker} swap={swap} container={container}");
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            instance.agent_provider = swap.then(|| "bedrock".to_string());
            let name = &instance.sandbox_info.as_ref().unwrap().container_name;
            seed_running_resource(runtime.path(), "old", name);
            let old = runtime.path().join("resources/old");
            let leftover = runtime.path().join("resources/leftover");
            if container != "other-tool" {
                let identity = instance.container_agent_identity().unwrap();
                std::fs::write(old.join("agent"), identity).unwrap();
                if container == "exits" {
                    std::fs::write(old.join("stops"), "").unwrap();
                } else if container == "gone" {
                    // Gone at the workspace check's label read, then the name is held again.
                    std::fs::write(old.join("label-misses"), "0").unwrap();
                } else if container == "leftover" {
                    std::fs::create_dir(&leftover).unwrap();
                    std::fs::write(leftover.join("name"), format!("old-{name}")).unwrap();
                    std::fs::write(leftover.join("running"), "false").unwrap();
                } else if container == "stopped" {
                    std::fs::write(old.join("running"), "false").unwrap();
                }
            } else {
                std::fs::write(old.join("agent"), "another-tool").unwrap();
                std::fs::write(old.join("running"), "false").unwrap();
            }
            std::fs::write(old.join("layer"), "").unwrap();
            let (state, store) = native(&instance).await;
            let id = instance.id.clone();
            let supervisor = &state.acp_supervisor;
            let _reservation = match worker {
                "running" => {
                    supervisor.test_insert_worker(&id).await;
                    None
                }
                "starting" => Some(
                    supervisor
                        .reserve_spawn(
                            &id,
                            crate::acp::supervisor::ResumeKind::SpawnFirst,
                            crate::process::worker_registry::ResumeAuthority::Explicit,
                        )
                        .await
                        .unwrap(),
                ),
                _ => None,
            };
            let exclusion = LaunchExclusion::acquire(state.clone(), &id, false)
                .await
                .unwrap();
            instance.view = crate::session::View::Terminal;
            instance.terminal_destination_preflight = true;
            let ensured = ensure_container_for_session(store.clone(), instance, exclusion).await;
            if container == "gone" {
                let error = ensured.err().expect(&case);
                assert!(error.is::<AgentStarting>(), "{case}: {error:#}");
                let reused = runtime.path().join("resources/old-reused");
                assert!(reused.join("layer").exists(), "{case}");
                continue;
            }
            if matches!(container, "leftover" | "live" | "stopped") {
                let (sandbox, _exclusion) = ensured.expect(&case);
                assert_eq!(
                    sandbox.unwrap().container_id.as_deref(),
                    Some("old"),
                    "{case}"
                );
                assert!(old.join("layer").exists(), "{case}");
                assert_eq!(
                    std::fs::read_to_string(old.join("running")).unwrap(),
                    "true",
                    "{case}"
                );
                let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
                let mutating = |line: &&str| {
                    matches!(
                        line.split_whitespace().next(),
                        Some("start" | "stop" | "run" | "create" | "rename" | "rm")
                    )
                };
                let mutations: Vec<_> = calls.lines().filter(mutating).collect();
                if container == "stopped" {
                    assert_eq!(mutations.len(), 1, "{case}: {calls}");
                    assert!(mutations[0].starts_with("start "), "{case}: {calls}");
                } else {
                    assert!(mutations.is_empty(), "{case}: {calls}");
                }
                if container == "leftover" {
                    assert!(leftover.exists(), "{case}");
                }
                continue;
            }
            let error = ensured.err().expect("the replacement is refused");
            assert!(old.join("layer").exists(), "{case}");
            if worker == "running" {
                assert!(
                    error.is::<DestinationContainerDeferred>(),
                    "{case}: {error:#}"
                );
                let row = tokio::task::spawn_blocking(move || {
                    SessionStore::load(&*store).unwrap().remove(0)
                })
                .await
                .unwrap();
                let provider = row.sandbox_info.unwrap().provider;
                assert_eq!(provider.as_deref(), Some("bedrock"), "{case}");
            } else {
                assert!(error.is::<AgentStarting>(), "{case}: {error:#}");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_terminal_preflight_stays_reuse_only_when_its_running_worker_respawns() {
        use std::os::unix::fs::OpenOptionsExt as _;
        for case in [
            "runtime-probe",
            "hook",
            "hook-invalidated-gone",
            "hook-failed-gone",
        ] {
            let app = crate::session::test_support::isolate_app_dir();
            let _env =
                crate::session::test_support::EnvGuard::unset(&[]).and_set("SHELL", "/bin/sh");
            crate::session::config::update_config(|c| {
                c.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            instance.lifecycle_generation = 17;
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let (state, store) = native(&instance).await;
            let id = instance.id.clone();
            let exclusion = LaunchExclusion::acquire(state.clone(), &id, false)
                .await
                .unwrap();
            let (_, exclusion) = ensure_container_for_session(store.clone(), instance, exclusion)
                .await
                .unwrap();
            drop(exclusion);
            let before = store.storage().load().unwrap().remove(0);
            let resource = runtime.path().join("resources/built-original");
            let name = std::fs::read_to_string(resource.join("name")).unwrap();
            let generation = std::fs::read_to_string(resource.join("generation")).unwrap();
            std::fs::write(resource.join("layer"), "keep this layer").unwrap();
            std::fs::write(runtime.path().join("calls"), "").unwrap();
            let mut probe_up = None;
            let (up, mut go_fifo) = if case == "runtime-probe" {
                let up = resource.join("probe-up");
                let go = resource.join("probe-go");
                for fifo in [&up, &go] {
                    assert!(std::process::Command::new("mkfifo")
                        .arg(fifo)
                        .status()
                        .unwrap()
                        .success());
                }
                let open_fifo = |path: &std::path::Path| {
                    std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(path)
                        .unwrap()
                };
                probe_up = Some(open_fifo(&up));
                std::fs::write(resource.join("probe-values"), "").unwrap();
                std::fs::write(resource.join("probe-hold"), "").unwrap();
                (up, open_fifo(&go))
            } else {
                let gate = held_before_start_hook(app.path());
                if case == "hook-failed-gone" {
                    crate::session::config::update_config(|c| {
                        c.host_hooks.before_start.push("exit 17".into());
                    })
                    .unwrap();
                }
                gate
            };
            let initial_epoch = state.acp_supervisor.test_insert_worker(&id).await;
            assert_eq!(
                state.acp_supervisor.worker_owner(&id).1,
                WorkerPhase::Running
            );
            let exclusion = LaunchExclusion::acquire(state.clone(), &id, false)
                .await
                .unwrap();
            let mut terminal = before.clone();
            terminal.view = crate::session::View::Terminal;
            terminal.terminal_destination_preflight = true;
            let launch = tokio::spawn(ensure_container_for_session(
                store.clone(),
                terminal,
                exclusion,
            ));
            // Both gates are reached after worker_owner samples Running. The hook gives
            // the launch guards up, unlike the workspace's first Running inspect.
            let signalled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                if let Some(up_fifo) = &mut probe_up {
                    let mut signal = [0u8; 8];
                    loop {
                        match std::io::Read::read(up_fifo, &mut signal) {
                            Ok(n) if n > 0 => return true,
                            Ok(_) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                            Err(_) => return false,
                        }
                        if launch.is_finished() {
                            return false;
                        }
                        tokio::task::yield_now().await;
                    }
                }
                hook_runs(&up, &launch).await;
                true
            })
            .await;
            let removed = case.ends_with("-gone");
            let mut expected_generation = before.lifecycle_generation;
            if matches!(signalled, Ok(true)) {
                if case == "hook-invalidated-gone" {
                    let (store, mut row) = (store.clone(), before.clone());
                    expected_generation = tokio::task::spawn_blocking(move || {
                        let held = row
                            .acquire_lifecycle_reservation(
                                &*store,
                                crate::session::LifecycleOperation::Stop,
                                None,
                            )
                            .unwrap();
                        store
                            .storage()
                            .update(|rows, _| {
                                rows[0].release_lifecycle_reservation_if_owned(
                                    crate::session::LifecycleOperation::Stop,
                                    held,
                                );
                                Ok(())
                            })
                            .unwrap();
                        held
                    })
                    .await
                    .unwrap();
                } else if !removed {
                    state.acp_supervisor.test_begin_respawn(&id).await;
                    std::fs::write(resource.join("running"), "false").unwrap();
                }
                if removed {
                    std::fs::remove_dir_all(&resource).unwrap();
                }
            }
            let owner = state.acp_supervisor.worker_owner(&id);
            // Release even a failed handshake, so a late hook/probe cannot stay blocked.
            std::io::Write::write_all(&mut go_fifo, b"go\n").unwrap();
            assert!(
                matches!(signalled, Ok(true)),
                "{case}: the gate never signalled"
            );
            assert_eq!(
                owner.1,
                if removed {
                    WorkerPhase::Running
                } else {
                    WorkerPhase::Resuming
                }
            );
            assert_eq!(
                owner.0.as_ref().unwrap().epoch(),
                initial_epoch + u64::from(!removed)
            );
            let error = tokio::time::timeout(std::time::Duration::from_secs(10), launch)
                .await
                .expect("the preflight finishes after the gate is released")
                .unwrap()
                .err()
                .expect("the preflight is refused");
            match case {
                "hook-invalidated-gone" => assert_eq!(
                    error.downcast_ref::<crate::session::LifecycleReservationError>(),
                    Some(&crate::session::LifecycleReservationError::Superseded),
                    "{case}: {error:#}"
                ),
                "hook-failed-gone" => assert_eq!(
                    error.downcast_ref::<crate::session::BeforeStartHookError>(),
                    Some(&crate::session::BeforeStartHookError::Failed),
                    "{case}: {error:#}"
                ),
                _ => assert!(error.is::<AgentStarting>(), "{case}: {error:#}"),
            }
            assert_eq!(state.acp_supervisor.worker_owner(&id), owner, "{case}");
            if case == "runtime-probe" {
                let probes = std::fs::read_to_string(resource.join("probe-values")).unwrap();
                let mut probes = probes.lines();
                assert_eq!(probes.next(), Some("true"));
                assert_eq!(probes.next(), Some("false"));
            }
            if !removed {
                for (field, expected) in [
                    ("name", name.as_str()),
                    ("generation", generation.as_str()),
                    ("layer", "keep this layer"),
                    ("running", "false"),
                ] {
                    assert_eq!(
                        std::fs::read_to_string(resource.join(field)).unwrap(),
                        expected,
                        "{case}: {field}"
                    );
                }
            } else {
                assert!(!resource.exists(), "{case}");
            }
            let calls = std::fs::read_to_string(runtime.path().join("calls")).unwrap();
            assert!(
                calls.lines().all(|line| !matches!(
                    line.split_whitespace().next(),
                    Some("start" | "stop" | "run" | "create" | "rename" | "rm")
                )),
                "{case}: {calls}"
            );
            let after = store.storage().load().unwrap().remove(0);
            let before_sandbox = before.sandbox_info.as_ref().unwrap();
            let after_sandbox = after.sandbox_info.as_ref().unwrap();
            assert_eq!(
                before_sandbox.container_id.as_deref(),
                Some("built-original")
            );
            assert_eq!(
                after_sandbox.container_id, before_sandbox.container_id,
                "{case}"
            );
            assert_eq!(
                after_sandbox.container_name, before_sandbox.container_name,
                "{case}"
            );
            assert_eq!(after_sandbox.provider, before_sandbox.provider, "{case}");
            assert_eq!(
                after.sandbox_store_generation, before.sandbox_store_generation,
                "{case}"
            );
            assert_eq!(after.lifecycle_generation, expected_generation, "{case}");
            assert_eq!(after.view, crate::session::View::Structured, "{case}");
            assert!(after.lifecycle_reservation.is_none(), "{case}");
            assert!(after.terminal_handoff.is_none(), "{case}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_structured_launch_refuses_a_conflicting_mount_before_it_removes_or_creates() {
        for case in ["none", "another-tool", "stale-generation"] {
            for structured in [true, false] {
                let _app = crate::session::test_support::isolate_app_dir();
                crate::session::config::update_config(|config| {
                    config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                    config.sandbox.extra_volumes =
                        vec!["/nonexistent/elsewhere:/workspace/project".into()];
                })
                .unwrap();
                let (runtime, _path) = construction_runtime();
                let project = runtime.path().join("project");
                std::fs::create_dir(&project).unwrap();
                let mut instance = construction_instance(&project);
                let _hooks = ConstructionHookCleanup(instance.id.clone());
                let name = instance
                    .sandbox_info
                    .as_ref()
                    .unwrap()
                    .container_name
                    .clone();
                let old = runtime.path().join("resources/old");
                if case != "none" {
                    seed_running_resource(runtime.path(), "old", &name);
                    std::fs::write(old.join("running"), "false").unwrap();
                    match case {
                        "another-tool" => std::fs::write(old.join("agent"), "another-tool"),
                        _ => std::fs::write(old.join("generation"), "1"),
                    }
                    .unwrap();
                }
                let (_state, store) = native(&instance).await;
                if !structured {
                    instance.view = crate::session::View::Terminal;
                }
                let result = tokio::task::spawn_blocking(move || {
                    instance
                        .ensure_container_with_hook_in(
                            &*store,
                            &tokio_util::sync::CancellationToken::new(),
                            None,
                            Instance::mint_before_start_env,
                        )
                        .map(|(_, created)| created)
                })
                .await
                .unwrap();
                let label = format!("{case} structured={structured}");
                if structured {
                    let error = result.expect_err(&label).to_string();
                    assert!(error.contains("extra_volumes"), "{label}: {error}");
                    assert_eq!(old.exists(), case != "none", "{label}");
                    let created = std::fs::read_dir(runtime.path().join("resources"))
                        .unwrap()
                        .count();
                    assert_eq!(created, usize::from(case != "none"), "{label}");
                } else {
                    assert!(result.expect(&label), "{label}");
                    assert!(!old.exists(), "{label}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_pending_store_move_does_not_reap_a_container_a_structured_launch_refuses() {
        // (structured, another worker holds the container)
        for (structured, held) in [(true, false), (false, false), (false, true)] {
            let app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                config.sandbox.extra_volumes =
                    vec!["/nonexistent/elsewhere:/workspace/project".into()];
            })
            .unwrap();
            let claude = app.path().join(".claude");
            std::fs::create_dir_all(&claude).unwrap();
            std::fs::write(
                claude.join(".credentials.json"),
                crate::session::sandbox_login::claude::fixtures::credential(u64::MAX / 2),
            )
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            // The claude tool's fresh state counts as a pending store move.
            instance.tool = "claude".into();
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            assert!(instance.sandbox_store_move_pending());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "old", &name);
            let old = runtime.path().join("resources/old");
            std::fs::write(old.join("running"), "false").unwrap();
            let (_state, store) = native(&instance).await;
            if !structured {
                instance.view = crate::session::View::Terminal;
            }
            instance.keep_container = held;
            let probe = instance.clone();
            let result = tokio::task::spawn_blocking(move || {
                instance
                    .ensure_container_with_hook_in(
                        &*store,
                        &tokio_util::sync::CancellationToken::new(),
                        None,
                        Instance::mint_before_start_env,
                    )
                    .map(|(_, created)| created)
            })
            .await
            .unwrap();
            // The migration is what reaps a container, and it ends the pending state.
            assert_eq!(probe.sandbox_store_move_pending(), structured || held);
            if held {
                let error = result.expect_err("refused");
                assert!(
                    error.is::<crate::session::ContainerHeldByWorker>(),
                    "{error:#}"
                );
                assert!(old.exists(), "the held container stays");
            } else if structured {
                let error = result.expect_err("refused").to_string();
                assert!(error.contains("extra_volumes"), "{error}");
                assert!(old.exists(), "the refused launch keeps the container");
            } else {
                assert!(result.unwrap());
                assert!(!old.exists());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn a_structured_launch_checks_a_running_containers_bind_before_reusing_it() {
        // (structured, bind is the project, accepted)
        for (structured, compatible, accepted) in [
            (true, false, false),
            (true, true, true),
            (false, false, true),
        ] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let mut instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "old", &name);
            let source = if compatible {
                project.to_string_lossy().into_owned()
            } else {
                "/nonexistent/elsewhere".into()
            };
            std::fs::write(
                runtime.path().join("resources/old/mounts"),
                format!(
                    r#"[{{"Type":"bind","Source":"{source}","Destination":"/workspace/project","RW":true}}]"#
                ),
            )
            .unwrap();
            let (_state, store) = native(&instance).await;
            if !structured {
                instance.view = crate::session::View::Terminal;
            }
            let result = tokio::task::spawn_blocking(move || {
                instance
                    .ensure_container_with_hook_in(
                        &*store,
                        &tokio_util::sync::CancellationToken::new(),
                        None,
                        Instance::mint_before_start_env,
                    )
                    .map(|(_, created)| created)
            })
            .await
            .unwrap();
            let label = format!("structured={structured} compatible={compatible}");
            if accepted {
                assert!(!result.expect(&label), "{label}: reused, not created");
            } else {
                let error = result.expect_err(&label).to_string();
                assert!(error.contains("extra_volumes"), "{label}: {error}");
            }
            assert!(runtime.path().join("resources/old").exists(), "{label}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn unpublished_sandbox_cleanup_preserves_resource_ownership() {
        for case in [
            "created",
            "reused",
            "replaced",
            "replacement",
            "gone",
            "cleanup-fails",
        ] {
            let _app = crate::session::test_support::isolate_app_dir();
            crate::session::config::update_config(|config| {
                config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            })
            .unwrap();
            let (runtime, _path) = construction_runtime();
            let project = runtime.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let instance = construction_instance(&project);
            let _hooks = ConstructionHookCleanup(instance.id.clone());
            let name = instance
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_name
                .clone();
            seed_running_resource(runtime.path(), "unrelated", "another-session");
            if case == "reused" {
                seed_running_resource(runtime.path(), "built-original", &name);
            }
            let old = runtime.path().join("resources/old");
            if case == "replaced" {
                seed_running_resource(runtime.path(), "old", &name);
                std::fs::write(old.join("agent"), "another-tool").unwrap();
            }
            let (state, store) = native(&instance).await;
            let (built, container, created) = construct_for_test(store.clone(), instance).await;
            assert_eq!(created, case != "reused", "{case}");
            let id = built
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_id
                .as_deref()
                .unwrap();
            assert_eq!(id, "built-original", "{case}");
            let original = runtime.path().join("resources").join(id);
            assert!(
                original.is_dir(),
                "{case}: factory must create or reuse a live resource"
            );
            if matches!(case, "replacement" | "cleanup-fails") {
                std::fs::write(original.join("name"), format!("{name}-detached")).unwrap();
                seed_running_resource(runtime.path(), "same-name-replacement", &name);
            }
            if case == "cleanup-fails" {
                std::fs::write(runtime.path().join("deny-remove"), "").unwrap();
            }
            let superseded = store.clone();
            tokio::task::spawn_blocking(move || {
                superseded.commit(&mut |rows, _| {
                    if case == "gone" {
                        rows.clear();
                    } else {
                        rows[0].lifecycle_generation += 1;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap()
            .unwrap();
            let disk_before = std::fs::read(store.storage().sessions_path()).unwrap();
            let canonical_before = serde_json::to_value(&*state.instances.read().await).unwrap();
            let error = tokio::task::spawn_blocking(move || {
                publish_built_sandbox(&store, &built, &container, created)
            })
            .await
            .unwrap()
            .unwrap_err();
            if case == "cleanup-fails" {
                assert!(format!("{error:#}").contains("built-original"));
            } else {
                assert!(
                    error.is::<crate::session::LifecycleReservationError>()
                        || error.is::<crate::session::SessionGone>(),
                    "{case}: {error:#}"
                );
            }
            assert_eq!(
                original.is_dir(),
                matches!(case, "reused" | "cleanup-fails"),
                "{case}"
            );
            if case == "replaced" {
                assert_eq!(
                    std::fs::read_to_string(old.join("name")).unwrap(),
                    name,
                    "the unrecorded launch gives the old container back"
                );
            }
            assert!(
                runtime.path().join("resources/unrelated").is_dir(),
                "{case}"
            );
            if matches!(case, "replacement" | "cleanup-fails") {
                let replacement = runtime.path().join("resources/same-name-replacement");
                assert!(replacement.is_dir(), "{case}");
                assert_eq!(
                    std::fs::read_to_string(replacement.join("name")).unwrap(),
                    name
                );
            }
            let disk = crate::session::Storage::open_unwatched("default").unwrap();
            assert_eq!(
                std::fs::read(disk.sessions_path()).unwrap(),
                disk_before,
                "{case}"
            );
            assert_eq!(
                serde_json::to_value(&*state.instances.read().await).unwrap(),
                canonical_before,
                "{case}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn committed_sandbox_survives_canonical_adoption_failure() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (state, store) = native(&instance).await;
        let (built, container, created) = construct_for_test(store.clone(), instance).await;
        assert!(created);
        let failing_state = state.clone();
        let error = tokio::task::spawn_blocking(move || {
            crate::server::session_store::before_next_adoption_for_test(move || {
                failing_state
                    .canonical_metadata
                    .blocking_write()
                    .profiles
                    .clear();
            });
            publish_built_sandbox(&store, &built, &container, created)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            error.is::<crate::session::SessionCommitApplied>(),
            "{error:#}"
        );
        assert!(runtime.path().join("resources/built-original").is_dir());
        let disk = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(
            disk[0]
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_id
                .as_deref(),
            Some("built-original")
        );
        assert!(state.instances.read().await[0]
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_id
            .is_none());
        assert!(matches!(
            *state.canonical_health.read().await,
            crate::daemon::RuntimeHealth::Degraded { .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    async fn unpublished_sandbox_does_not_cross_a_replaced_physical_profile() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let (runtime, _path) = construction_runtime();
        let project = runtime.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let instance = construction_instance(&project);
        let _hooks = ConstructionHookCleanup(instance.id.clone());
        let (state, store) = native(&instance).await;
        let (built, container, created) = construct_for_test(store.clone(), instance).await;
        assert!(created);
        let profile = store
            .storage()
            .sessions_path()
            .parent()
            .unwrap()
            .to_path_buf();
        let detached = profile.with_file_name("detached-default");
        std::fs::rename(&profile, &detached).unwrap();
        let replacement = crate::session::Storage::new_unwatched("default").unwrap();
        replacement
            .update(|rows, _| {
                rows.push(Instance::new("replacement profile", "/tmp/replacement"));
                Ok(())
            })
            .unwrap();
        let replacement_before = std::fs::read(replacement.sessions_path()).unwrap();
        let detached_before = std::fs::read(detached.join("sessions.json")).unwrap();
        let error = tokio::task::spawn_blocking(move || {
            publish_built_sandbox(&store, &built, &container, created)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert!(
            !error.is::<crate::session::SessionCommitApplied>(),
            "{error:#}"
        );
        assert!(runtime.path().join("resources/built-original").is_dir());
        assert_eq!(
            std::fs::read(replacement.sessions_path()).unwrap(),
            replacement_before
        );
        assert_eq!(
            std::fs::read(detached.join("sessions.json")).unwrap(),
            detached_before
        );
        assert!(state.instances.read().await[0]
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_id
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_rebuild_invalidates_snapshots_read_before_it() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let old = sandboxed(None);
        let (state, store) = native(&old).await;
        let epoch = state.mutation_epoch.load(Ordering::SeqCst);
        let mut rebuilt = old.clone();
        let sandbox = rebuilt.sandbox_info.as_mut().unwrap();
        sandbox.provider = Some("vertex".into());
        sandbox.container_id = Some("new-container".into());
        sandbox.container_workdir = Some("/new-workdir".into());
        tokio::task::spawn_blocking(move || record_built_sandbox(&store, &rebuilt))
            .await
            .unwrap()
            .unwrap();
        crate::server::test_support::reload_disk_snapshot_at_epoch_for_test(
            &state,
            vec![old],
            epoch,
        )
        .await;
        let rows = state.instances.read().await;
        let sandbox = rows[0].sandbox_info.as_ref().unwrap();
        assert_eq!(sandbox.provider.as_deref(), Some("vertex"));
        assert_eq!(sandbox.container_id.as_deref(), Some("new-container"));
        assert_eq!(sandbox.container_workdir.as_deref(), Some("/new-workdir"));
        let disk = crate::server::test_support::load_instances_from_disk_for_test("default");
        assert_eq!(
            disk[0]
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_id
                .as_deref(),
            Some("new-container")
        );
        assert_eq!(
            disk[0]
                .sandbox_info
                .as_ref()
                .unwrap()
                .container_workdir
                .as_deref(),
            Some("/new-workdir")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_pick_is_recorded_on_disk_before_the_container_is_planned() {
        let _tmp = crate::session::test_support::isolate_app_dir();
        let mut instance = sandboxed(None);
        let (_state, store) = native(&instance).await;
        tokio::task::spawn_blocking(move || {
            record_provider_pick(&mut instance, &*store).unwrap();
            let disk = store.load().unwrap();
            let sandbox = disk[0].sandbox_info.as_ref().unwrap();
            assert_eq!(sandbox.provider.as_deref(), Some("vertex"));
        })
        .await
        .unwrap();
    }

    /// Two overlapping admissions of one session, through the real launch guards (profile
    /// namespace, prompt submission, instance lock). The first runs a healthy hook with its
    /// guards released; the second takes them and waits for the first's resolution. When
    /// the hook finishes, the first must get its guards back without waiting on the second,
    /// which is waiting on the first's slot: both are admitted, on one hook run, with no
    /// wait for the slot to time out. Synchronized by two FIFOs (the hook is up, the hook
    /// may finish) and the slot's waiter count, never by sleeping. The test holds both
    /// FIFOs open read-write and nonblocking, so no thread can block on a missing peer
    /// and every wait is bounded by a deadline.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn overlapping_admissions_run_one_hook_without_a_lock_order_cycle() {
        let app_dir = crate::session::test_support::isolate_app_dir();
        let (_runtime, _calls) =
            crate::session::test_support::failing_container_runtime(app_dir.path());
        let _env = crate::session::test_support::EnvGuard::unset(&[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ])
        .and_set("SHELL", "/bin/sh");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential =
                crate::session::config::SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let root = app_dir.path().join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), "{}").unwrap();
        let project = app_dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (counter, up, go) = (
            app_dir.path().join("hook-runs"),
            app_dir.path().join("hook-up"),
            app_dir.path().join("hook-go"),
        );
        for fifo in [&up, &go] {
            assert!(std::process::Command::new("mkfifo")
                .arg(fifo)
                .status()
                .unwrap()
                .success());
        }
        // Read-write keeps each FIFO open without a peer: the hook's open never blocks and
        // written bytes persist until read.
        let open_fifo = |path: &std::path::Path| {
            use std::os::unix::fs::OpenOptionsExt as _;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .unwrap()
        };
        let (mut up_fifo, mut go_fifo) = (open_fifo(&up), open_fifo(&go));
        let quoted = |path: &std::path::Path| {
            crate::session::environment::shell_escape(&path.to_string_lossy())
        };
        let hook = format!(
            "echo run >> {}; echo up > {}; read go < {}; echo ANTHROPIC_API_KEY=sk-hook",
            quoted(&counter),
            quoted(&up),
            quoted(&go),
        );
        crate::session::config::update_config(|c| c.host_hooks.before_start = vec![hook]).unwrap();
        let mut instance = sandboxed(None);
        instance.project_path = project.to_string_lossy().into_owned();
        instance.tool = "claude".into();
        instance.agent_name = Some("claude".into());
        instance.agent_provider = None;
        let id = instance.id.clone();
        let (state, store) = native(&instance).await;

        // A bound for a failing run: a wait for the slot gives up after the hook deadline
        // plus a margin, which would otherwise be the production two minutes.
        let admit = |exclusion: LaunchExclusion| {
            let (store, mut instance) = (store.clone(), instance.clone());
            tokio::task::spawn_blocking(move || {
                let _deadline =
                    crate::session::HookTimeoutScope::new(std::time::Duration::from_secs(10));
                let mut exclusion = exclusion;
                admit_sandbox_launch_blocking(
                    &store,
                    &mut instance,
                    &mut exclusion,
                    (None, None),
                    &[],
                )
                .map(|()| exclusion)
            })
        };

        let first = LaunchExclusion::acquire(state.clone(), &id, true)
            .await
            .unwrap();
        let first = admit(first);
        // The hook is running: the first admission released its guards for it.
        let up_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut signal = [0u8; 8];
        loop {
            match std::io::Read::read(&mut up_fifo, &mut signal) {
                Ok(n) if n > 0 => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("reading the hook signal: {e}"),
            }
            if first.is_finished() {
                panic!(
                    "the first admission ended before the hook signalled: {:?}",
                    first.await.unwrap().map(|_| ())
                );
            }
            assert!(
                std::time::Instant::now() < up_deadline,
                "the first admission never ran the hook"
            );
            tokio::task::yield_now().await;
        }
        let second = LaunchExclusion::acquire(state.clone(), &id, true)
            .await
            .unwrap();
        let second = admit(second);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::session::before_start_slot_waiters(&id) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the second admission never waited for the slot"
            );
            tokio::task::yield_now().await;
        }
        std::io::Write::write_all(&mut go_fifo, b"go\n").unwrap();

        // The second finishes on the first's resolution; its guards go back before the
        // first (which may be queued for them) is awaited.
        let second = second.await.unwrap();
        let second_ok = second.is_ok();
        let second_error = second.as_ref().err().map(|e| format!("{e:#}"));
        drop(second);
        let first = first.await.unwrap();
        assert!(first.is_ok(), "first admission: {:?}", first.err());
        assert!(second_ok, "second admission: {second_error:?}");
        drop(first);
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap().lines().count(),
            1,
            "one hook run between the two admissions"
        );
    }
}
