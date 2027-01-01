//! Container-backed sessions: config, workdir, and the environment minted
//! before start.
//!
//! # Sandbox login admission
//!
//! This is the one place for the invariants of admitting a sandbox launch that needs the
//! agent's sandbox login (`sandbox.shared_credential = "separate_login"`).
//!
//! - The gate counts the launch's real auth route. A configured `host_hooks.before_start`
//!   hook may produce one, so the hook runs lazily: only when the cheap decision would refuse
//!   and the hook has no usable resolution yet. An empty result is a result.
//! - A resolution belongs to the session, not to a copy of its row: one slot per session id
//!   (`BEFORE_START_SLOTS`), whose lock is the resolution guard. Concurrent callers and the
//!   come-up run the hook once between them. A wait for the lock is bounded by the hook
//!   deadline plus a margin ([`BeforeStartHookError::Busy`]), so a hook must not call back
//!   into the daemon about its own session while it is admitted.
//! - One lock order: the locks a launch holds (launch exclusion, title, lifecycle,
//!   transition and content-admission locks) come first, the slot second. A caller may wait
//!   for the slot holding them, but never waits for one of them holding the slot. A hook run
//!   therefore gives its caller's locks up inside the slot and takes them back only after the
//!   slot is released ([`BeforeStartHook`]: `run`, then `restore`), re-validating the launch
//!   (deletion, generation) then; the resolution is already published by that time.
//! - A resolution is fresh for [`BEFORE_START_RESOLUTION_MAX_AGE`] and for the inputs its
//!   hook ran on (the fingerprint: commands, project, profile, tool and the environment the
//!   hook is given). Anything else is dropped and overwritten when found.
//!   The come-up consumes it; an already-running container attaches with it without
//!   consuming it, and forwards that fresh resolution rather than an older row cache.
//! - A come-up gates the environment it comes up with again, consumed or minted, with the
//!   admission's agent and request environment kept on the row ([`LaunchAdmission`]), before
//!   any destructive step. Replacing a running container is a come-up too.
//! - A restart resolves the hook first, before the title and lifecycle locks and before it
//!   stops or discards anything, wanting [`RESTART_RESOLUTION_MARGIN`] of life left. Under the
//!   locks it re-checks strictly and runs no hook.
//! - The secret lives in memory only. Deleting, trashing or archiving the session, or
//!   removing the hook, scrubs the slot ([`forget_before_start_resolution`]), and a
//!   resolver that finds the tombstone drops its result. Copies the launch makes are dropped
//!   with their owners, not scrubbed.
//! - Hook errors are [`BeforeStartHookError`]: fixed words, never the command or output.

use super::resume::RecreateContainerCustody;
use super::types::ParkedSandboxContainer;
use super::*;
use crate::containers::aside::{plainly, Aside, ContainerSlots, SlotExecutable, NOT_STOPPED};
use crate::containers::error::DockerError;
use crate::session::sandbox_login::LaunchAuth;
use crate::session::{SessionStore, Storage};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftContainerCheck {
    Start,
    Replace,
}

/// `local://podman` names no store: whether the one `left` saved is not the one `now` saved.
fn in_other_store(left: &crate::session::SandboxPin, now: &crate::session::SandboxPin) -> bool {
    left.store
        .as_ref()
        .is_some_and(|saved| now.store.as_ref().is_none_or(|now| !saved.is_same(now)))
}

/// Apple IDs are names and local Podman IDs belong to a store; neither identifies a guest on
/// a different route/store. Docker and remote Podman IDs survive endpoint aliases.
fn same_guest(left: &crate::session::SandboxPin, now: &crate::session::SandboxPin) -> bool {
    left.container_id == now.container_id
        && left.runtime.kind == now.runtime.kind
        && !in_other_store(left, now)
        && (now.runtime.endpoint != "local://podman"
            || matches!((&left.store, &now.store), (Some(saved), Some(now)) if saved.is_same(now)))
        && (now.runtime.kind != crate::session::ContainerRuntimeName::AppleContainer
            || left.runtime == now.runtime)
}

fn local_podman_store_match(
    pin: &crate::session::SandboxPin,
    store_here: Option<&containers::PodmanStore>,
) -> Option<bool> {
    let saved = pin.store.as_ref().filter(|store| store.has_identity())?;
    let now = store_here.filter(|store| store.has_identity())?;
    Some(saved.is_same(now))
}

fn pin_matches_runtime(
    pin: &crate::session::SandboxPin,
    here: &containers::RuntimeExecutionSnapshot,
    store_here: Option<&containers::PodmanStore>,
) -> bool {
    pin.runtime.kind == here.kind
        && (here.kind != crate::session::ContainerRuntimeName::AppleContainer
            || pin.runtime == *here)
        && (here.endpoint != "local://podman"
            || local_podman_store_match(pin, store_here) == Some(true))
}

fn observe_sandbox_runtime() -> Result<containers::RuntimeExecutionSnapshot> {
    containers::RuntimeExecutionSnapshot::capture(&containers::get_container_runtime()).context(
        "AoE could not tell which container engine it is set to use, so it removed no \
         container. Check that the engine is running, then try again.",
    )
}

const UNCHECKED_CONTAINERS: &str =
    "AoE could not check which container this session has, so it removed none. Check that the \
     container engine is running, then try again.";

fn unverified_podman_store(name: &str, id: Option<&str>) -> DockerError {
    let id = id.map_or_else(String::new, |id| format!(" (ID {id})"));
    DockerError::ContainerKept(format!(
        "AoE could not verify the local Podman store for sandbox container {name}{id}, \
         so it kept it. Check the configured Podman storage and restore a verifiable route \
         before retrying. Do not remove the container by name alone"
    ))
}

/// Matching an observed immutable ID across aliases is safe only within the same kind of
/// store. A remote Podman endpoint cannot prove it is the recorded local store, or vice versa.
fn recreate_pin_matches_runtime(
    pin: &crate::session::SandboxPin,
    route: &containers::RuntimeExecutionSnapshot,
    store: Option<&containers::PodmanStore>,
) -> bool {
    (pin.runtime.endpoint == "local://podman") == (route.endpoint == "local://podman")
        && pin_matches_runtime(pin, route, store)
}

fn recreate_identity_changed() -> anyhow::Error {
    DockerError::ContainerKept(
        "The sandbox runtime route or container identity changed during Recreate, so AoE \
         kept the sandbox records. Check the runtime and try again"
            .into(),
    )
    .into()
}

fn two_kept_containers(usual: &str, aside: &str) -> anyhow::Error {
    DockerError::ContainerKept(format!(
        "This session has two sandbox containers, {usual} and {aside}, and AoE kept both. \
         Remove the one you do not need, then try again"
    ))
    .into()
}

const IDENTITY_PUBLISHER_DEPENDENCY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(2);

/// Whether the image carries what a shell hook publisher runs on. A shell hook is the
/// `aoe hooks` script, so the image needs `sh` and `jq`.
fn hook_runtime_available(container: &containers::DockerContainer) -> bool {
    let check = vec![
        "sh".to_string(),
        "-c".to_string(),
        "command -v sh >/dev/null 2>&1 && command -v jq >/dev/null 2>&1".to_string(),
    ];
    let argv = container.build_exec_argv("", &check);
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let available = matches!(
        crate::process::run_with_timeout(
            &mut command,
            IDENTITY_PUBLISHER_DEPENDENCY_TIMEOUT,
        ),
        Ok(Some(output)) if output.status.success()
    );
    if !available {
        tracing::warn!(
            target: "hooks.install",
            container = %container.name,
            "sandbox shell hooks need sh and jq to publish session identity; install both in the custom image"
        );
    }
    available
}

fn identity_publisher_mount_matches(
    container: &containers::DockerContainer,
    config: &crate::containers::ContainerConfig,
) -> Result<bool> {
    Ok(container.mount_fingerprint_matches(config)? == Some(true))
}

/// How long a resolved `host_hooks.before_start` environment stays good for the next
/// container come-up. A session held longer re-runs the hook, so it never starts on a stale
/// minted token.
pub(crate) const BEFORE_START_RESOLUTION_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(300);

/// The `host_hooks.before_start` environment resolved for a session's next come-up. Secret:
/// kept in memory only, never stored, logged or sent anywhere. Copies of it (the row's cache,
/// the gate's environment, the container's run environment) are short-lived values the
/// process drops with their owners; only the slot's copy is overwritten on removal.
struct ResolvedBeforeStart {
    env: Vec<(String, String)>,
    at: std::time::Instant,
    /// Of the hook's inputs ([`Instance::hook_fingerprint`]), so a changed hook, profile or
    /// project never reuses an older env.
    fingerprint: u64,
}

impl ResolvedBeforeStart {
    /// Fresh for the hook with `fingerprint`, with at least `margin` of its life left.
    fn fresh_for(&self, fingerprint: u64, margin: std::time::Duration) -> bool {
        self.fingerprint == fingerprint
            && self.at.elapsed() + margin < BEFORE_START_RESOLUTION_MAX_AGE
    }
}

/// A session's resolution state. `forgotten` is the tombstone of a slot whose session was
/// deleted while a resolver held it: whoever finds it set drops its result and starts over
/// on the session's next slot.
#[derive(Default)]
struct Slot {
    forgotten: std::sync::atomic::AtomicBool,
    state: std::sync::Mutex<Option<ResolvedBeforeStart>>,
    /// Callers that found the lock held and began to wait, for a test to observe.
    #[cfg(any(test, debug_assertions))]
    waiters: std::sync::atomic::AtomicUsize,
}

type ResolutionSlot = std::sync::Arc<Slot>;

/// One slot per session id, shared by every copy of the row and every caller in the process:
/// the resolution is the session's, not a copy's, so concurrent pre-checks and the come-up
/// run the hook once between them. Holding a slot's lock is the resolution guard.
static BEFORE_START_SLOTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, ResolutionSlot>>,
> = std::sync::LazyLock::new(Default::default);

fn resolution_slot(session_id: &str) -> ResolutionSlot {
    let mut slots = BEFORE_START_SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::sync::Arc::clone(slots.entry(session_id.to_string()).or_default())
}

/// How many callers found the session's slot held and began to wait for it, for a test.
#[cfg(any(test, debug_assertions))]
pub fn before_start_slot_waiters(session_id: &str) -> usize {
    resolution_slot(session_id)
        .waiters
        .load(std::sync::atomic::Ordering::SeqCst)
}

/// Drops (and overwrites) a resolution found stale: expired, or made for other hook inputs.
fn drop_if_stale(state: &mut Option<ResolvedBeforeStart>, fingerprint: u64) {
    if state
        .as_ref()
        .is_some_and(|resolved| !resolved.fresh_for(fingerprint, std::time::Duration::ZERO))
    {
        if let Some(mut stale) = state.take() {
            scrub(&mut stale.env);
        }
    }
}

/// A switch's pre-flight found a running container built for another tool: the live
/// Structured runner's. The destination's replaces it only after retirement.
#[derive(Debug, thiserror::Error)]
#[error("the sandbox container of the running agent cannot be replaced before the switch")]
pub struct DestinationContainerDeferred;

/// What the sandbox login admission of a launch ran with, kept on the row for the come-up
/// of that launch. The request's environment may hold a key: it is never printed.
#[derive(Clone)]
pub struct LaunchAdmission {
    agent: Option<String>,
    /// The provider of a switch the row does not name yet.
    provider: Option<String>,
    request_env: Vec<(String, String)>,
}

impl std::fmt::Debug for LaunchAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchAdmission")
            .field("agent", &self.agent)
            .field("provider", &self.provider)
            .field(
                "request_env",
                &format_args!("<{} redacted>", self.request_env.len()),
            )
            .finish()
    }
}

/// How long one resolution of the `host_hooks.before_start` hooks (all of its commands
/// together) may take when the caller set no hook deadline of its own (a bounded restart or
/// recovery installs one). The run is cut off and its process tree killed at the deadline,
/// so a hook that never exits cannot hold the session's resolution slot, a blocking thread
/// or an HTTP request for ever. A process that daemonizes or reparents itself escapes the
/// kill.
const BEFORE_START_HOOK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a restart wants a resolution to stay fresh: it re-checks strictly under the
/// locks, and the admission that follows its destructive steps must not find the resolution
/// expired.
const RESTART_RESOLUTION_MARGIN: std::time::Duration = std::time::Duration::from_secs(60);

/// How long past the hook's own deadline a caller waits for the session's slot, held by
/// another caller's hook run, before it gives up with [`BeforeStartHookError::Busy`].
fn slot_wait_margin() -> std::time::Duration {
    if crate::test_mode::on() {
        std::time::Duration::from_millis(100)
    } else {
        std::time::Duration::from_secs(5)
    }
}

fn before_start_hook_timeout() -> std::time::Duration {
    crate::session::recovery::current_hook_timeout().unwrap_or(BEFORE_START_HOOK_TIMEOUT)
}

/// Why the `host_hooks.before_start` hook produced no environment for a launch, in words that
/// are safe to show a client: never the command, the hook's output or its environment (which
/// may carry tokens). The server logs only the class and the exit status or timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BeforeStartHookError {
    #[error("the before_start hook failed")]
    Failed,
    #[error("the before_start hook timed out")]
    TimedOut,
    #[error("the before_start hook could not be started")]
    NotStarted,
    /// Another caller's run of the hook for this session did not finish in time. A hook
    /// that calls back into the daemon about its own session during admission ends here.
    #[error("the before_start hook is still running for this session")]
    Busy,
}

/// How a launch runs the `host_hooks.before_start` hook for its session's slot. A caller
/// that holds locks of its own (the launch exclusion, the lifecycle locks) gives them up
/// around the hook in [`run`](Self::run), which runs with the slot held, and takes them back
/// in [`restore`](Self::restore), which runs after the slot is released: a lock is never
/// waited for with the slot held (see the module doc). `restore` is called after every
/// locked use of the slot (`with_session_slot`), whether or not `run` ran, so it takes back only what `run` gave up. A plain
/// closure is a hook that holds nothing.
pub trait BeforeStartHook {
    fn run(&mut self, instance: &mut Instance, config: &crate::session::LaunchConfig)
        -> Result<()>;

    fn restore(&mut self, _instance: &mut Instance) -> Result<()> {
        Ok(())
    }
}

impl<F> BeforeStartHook for F
where
    F: FnMut(&mut Instance, &crate::session::LaunchConfig) -> Result<()>,
{
    fn run(
        &mut self,
        instance: &mut Instance,
        config: &crate::session::LaunchConfig,
    ) -> Result<()> {
        self(instance, config)
    }
}

/// A [`BeforeStartHook`] made of the two steps and the state they share (the locks the
/// caller gave up and takes back).
pub struct Releasing<S, Run, Restore> {
    state: S,
    run: Run,
    restore: Restore,
}

impl<S, Run, Restore> Releasing<S, Run, Restore>
where
    Run: FnMut(&mut S, &mut Instance, &crate::session::LaunchConfig) -> Result<()>,
    Restore: FnMut(&mut S, &mut Instance) -> Result<()>,
{
    pub fn new(state: S, run: Run, restore: Restore) -> Self {
        Self {
            state,
            run,
            restore,
        }
    }
}

impl<S, Run, Restore> BeforeStartHook for Releasing<S, Run, Restore>
where
    Run: FnMut(&mut S, &mut Instance, &crate::session::LaunchConfig) -> Result<()>,
    Restore: FnMut(&mut S, &mut Instance) -> Result<()>,
{
    fn run(
        &mut self,
        instance: &mut Instance,
        config: &crate::session::LaunchConfig,
    ) -> Result<()> {
        (self.run)(&mut self.state, instance, config)
    }

    fn restore(&mut self, instance: &mut Instance) -> Result<()> {
        (self.restore)(&mut self.state, instance)
    }
}

/// Takes the slot's lock, waiting at most the hook deadline plus a margin for a run in
/// progress. A timed-out wait leaves the slot as it is.
fn lock_slot(
    slot: &Slot,
) -> Result<std::sync::MutexGuard<'_, Option<ResolvedBeforeStart>>, BeforeStartHookError> {
    let deadline = std::time::Instant::now() + before_start_hook_timeout() + slot_wait_margin();
    #[cfg(any(test, debug_assertions))]
    let mut counted = false;
    loop {
        match slot.state.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) =>
            {
                #[cfg(any(test, debug_assertions))]
                if !std::mem::replace(&mut counted, true) {
                    slot.waiters
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                target: "session.profile",
                "timed out waiting for another before_start hook run of this session"
            );
            return Err(BeforeStartHookError::Busy);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Overwrites the values in place before they are dropped (best effort: copies made
/// elsewhere are not reachable from here).
fn scrub(env: &mut [(String, String)]) {
    for (key, value) in env {
        for text in [key, value] {
            let len = text.len();
            text.replace_range(.., &"\0".repeat(len));
        }
    }
}

/// Forgets a session's resolved hook environment (the session was deleted, trashed or
/// archived, or has no hook configured any more), so a secret nothing will consume does not
/// stay in memory. A resolver that holds the slot meanwhile finds its tombstone and drops
/// what it resolved instead of storing it.
pub fn forget_before_start_resolution(session_id: &str) {
    let slot = BEFORE_START_SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session_id);
    if let Some(slot) = slot {
        slot.forgotten
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut state) = slot.state.try_lock() {
            if let Some(mut resolved) = state.take() {
                scrub(&mut resolved.env);
            }
        }
    }
}

impl Instance {
    /// Resolve the effective `environment` list for this session's profile,
    /// falling back to the global list when the profile has no override.
    pub(super) fn profile_host_environment(&self) -> Vec<String> {
        let profile = self.effective_profile();
        crate::session::config::profile_config::resolve_config_or_warn(&profile).environment
    }

    pub(super) fn resolved_host_environment_from(
        &self,
        profile_environment: Vec<String>,
    ) -> Vec<String> {
        let mut environment = crate::session::environment::drop_shadowed_host_entries(
            profile_environment,
            &self.pending_host_env,
        );
        environment.extend(self.pending_host_env.iter().map(|(key, value)| {
            if value.starts_with('$') {
                format!("{key}=${value}")
            } else {
                format!("{key}={value}")
            }
        }));
        environment
    }

    /// Whether the next container launch must isolate the sandbox's shared store.
    pub fn sandbox_store_move_pending(&self) -> bool {
        self.is_sandboxed()
            && !crate::migrations::v033_isolate_sandbox_content::instance_ready(self)
                .unwrap_or(false)
    }

    fn move_sandbox_store_in(
        &self,
        store: &dyn SessionStore,
        container: &DockerContainer,
    ) -> Result<bool> {
        if container.is_running()? {
            return Ok(false);
        }
        store
            .migrate_sandbox_store(&self.id, container.runtime())
            .map_err(|error| {
                if error.is::<crate::session::NativeStoreUnavailable>()
                    || error.is::<LifecycleReservationError>()
                    || error.is::<crate::migrations::SandboxMigrationError>()
                {
                    error
                } else {
                    error.context(crate::migrations::SandboxMigrationError::Failed)
                }
            })?;
        Ok(true)
    }

    /// The name is the stable handle; a stored ID goes stale when the
    /// container is recreated outside this session's launch path.
    fn refresh_container_id(&mut self, container: &containers::DockerContainer) -> Result<()> {
        if let Some(sandbox) = self.sandbox_info.as_mut() {
            let id = container.id()?;
            // The container's own record, read by the ID stored beside it.
            sandbox.workspace_root_identity = container.workspace_root_identity(&id)?;
            sandbox.container_id = Some(id);
        }
        Ok(())
    }

    /// Whether this launch's identity publisher needs the shell hook runtime in the image.
    /// A shell hook publishes through the `aoe hooks` script, while a plugin's extension
    /// writes the sidecar itself, so only the former needs `sh` and `jq`.
    fn identity_publisher_needs_hook_runtime(&self) -> bool {
        self.resolved_capture_backend()
            .and_then(crate::agents::SessionCaptureBackend::identity_publisher)
            .is_none()
    }

    /// What a launch records as its identity publisher: the hook directory is mounted, the
    /// launch keeps the agent's own hooks, and the image carries the runtime a shell hook
    /// publisher needs (`image_has_hook_runtime`, asked only when it applies).
    fn identity_publisher_launched_from(
        &self,
        installed: bool,
        mount_matches: bool,
        image_has_hook_runtime: impl FnOnce() -> bool,
    ) -> bool {
        installed
            && mount_matches
            && self.hook_session_publisher_allowed_by_argv()
            && (!self.identity_publisher_needs_hook_runtime() || image_has_hook_runtime())
    }

    fn finish_container_reuse(
        &mut self,
        store: &dyn SessionStore,
        container: &mut containers::DockerContainer,
        config: &crate::containers::ContainerConfig,
        command: &str,
        session_config: &crate::session::config::SessionConfig,
        launch_generation: Option<u64>,
    ) -> Result<()> {
        self.identity_publisher_launched = self.identity_publisher_launched_from(
            config.identity_publisher_installed,
            identity_publisher_mount_matches(container, config)?,
            || hook_runtime_available(container),
        );
        self.reconcile_container_workdir(container);
        container_config::ensure_folder_trust_config_for_active_agent(
            &self.tool,
            Some(command),
            session_config,
            &self.id,
            &self.container_workdir(),
            self.is_yolo_mode(),
        )?;
        let recorded_id = |this: &Self| {
            (this.sandbox_info.as_ref()).and_then(|sandbox| sandbox.container_id.clone())
        };
        // A Terminal launch owns what it reuses. Any other one keeps naming the old container
        // until the agent switch that replaced it is saved.
        if launch_generation.is_some()
            || !container.leave_unsaved(
                recorded_id(self).as_deref(),
                self.unsaved_container.as_deref(),
            )?
        {
            self.refresh_container_id(container)?;
            if let Some(id) = recorded_id(self) {
                self.record_sandbox_pin(container.pin(&id, self.sandbox_pin.as_ref(), None));
                self.forget_left_container_after_start(store, container);
            }
        }
        Ok(())
    }

    pub fn get_container_for_instance(&mut self) -> Result<containers::DockerContainer> {
        self.get_container_until_cancelled(&tokio_util::sync::CancellationToken::new())
    }

    /// [`Self::get_container_for_instance`] that stops before each costly step, and
    /// kills an image pull, once `cancel` fires.
    pub fn get_container_until_cancelled(
        &mut self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<containers::DockerContainer> {
        let storage = Storage::new(&self.effective_profile(), self.resolve_file_watch())?;
        self.ensure_container_with_hook_in(&storage, cancel, None, Self::mint_before_start_env)
            .map(|(container, _)| container)
    }

    /// A Structured session refuses to replace or create a container whose
    /// workspace mount is not the project; a Terminal session does not.
    pub fn ensure_container_with_hook_in(
        &mut self,
        store: &dyn SessionStore,
        cancel: &tokio_util::sync::CancellationToken,
        launch_generation: Option<u64>,
        run_hook: impl BeforeStartHook,
    ) -> Result<(containers::DockerContainer, bool)> {
        // Any other caller (a paired shell, a create hook) may find the agent running in it.
        let agent_launch = launch_generation.is_some();
        // Read first: the launch may reload the row.
        let structured = self.is_structured();
        let (container, created) = self.ensure_container_guarded(
            store,
            cancel,
            launch_generation,
            run_hook,
            agent_launch,
            None,
        )?;
        // A structured launch still has to record the container, and a Terminal one to run its
        // `on_launch` hooks and create its pane.
        // A reserved launch records its actual outcome at settlement, including reuse: until
        // the pane or Structured worker is published a failed launch must not retire a returned
        // guest's protection. Keep the built metadata across the reload after its hooks.
        match launch_generation {
            Some(generation) => {
                self.unsettled_container = Some(Box::new(UnsettledContainer {
                    container: container.clone(),
                    created,
                    generation,
                    sandbox: self.sandbox_info.clone(),
                    pin: self.sandbox_pin.clone(),
                }));
            }
            _ if !structured => {
                container.settle_aside();
                if !container.has_aside() || matches!(container.is_running(), Ok(true)) {
                    self.save_built_container(store, launch_generation)?;
                }
            }
            _ if !container.has_aside() => {
                self.save_built_container(store, launch_generation)?;
            }
            _ => {}
        }
        Ok((container, created))
    }

    /// The post-hook reload reads durable metadata, which still names the previous guest.
    /// Restore only the checked launch's local view before preparing its command/workdir.
    pub(super) fn restore_staged_sandbox(&mut self, generation: u64) -> Result<()> {
        if let Some(staged) = self.unsettled_container.as_ref() {
            anyhow::ensure!(
                staged.generation == generation,
                LifecycleReservationError::Superseded
            );
            self.sandbox_info.clone_from(&staged.sandbox);
        }
        Ok(())
    }

    /// Called under the launch locks only after the generation-fenced ready commit publishes
    /// this guest and its pin together. This does no second metadata write.
    pub fn settle_published_sandbox(&mut self) {
        if let Some(staged) = self.unsettled_container.take() {
            staged.container.settle_aside();
        }
    }

    pub(super) fn save_built_container(
        &self,
        store: &dyn SessionStore,
        launch_generation: Option<u64>,
    ) -> Result<()> {
        let Some(built) = self.sandbox_info.as_ref() else {
            return Ok(());
        };
        store.update(|rows, _| {
            let row = rows.iter_mut().find(|row| {
                row.id == self.id
                    && match launch_generation {
                        Some(generation) => row
                            .lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                        None => row.lifecycle_generation == self.lifecycle_generation,
                    }
            });
            let row = row.ok_or(LifecycleReservationError::Superseded)?;
            let sandbox = row
                .sandbox_info
                .as_mut()
                .ok_or(LifecycleReservationError::Superseded)?;
            sandbox.container_id.clone_from(&built.container_id);
            sandbox
                .container_workdir
                .clone_from(&built.container_workdir);
            sandbox.workspace_root_identity = built.workspace_root_identity;
            row.record_sandbox_pin(self.sandbox_pin.clone());
            Ok(())
        })
    }

    /// [`Self::ensure_container_with_hook_in`] for a structured agent's launch, which holds
    /// its own guards and no launch generation. The caller settles a replaced container once
    /// it recorded the new one. A container created for `switch` gets it as its label.
    pub fn ensure_structured_agent_container_in(
        &mut self,
        store: &dyn SessionStore,
        run_hook: impl BeforeStartHook,
        switch: Option<&str>,
    ) -> Result<(containers::DockerContainer, bool)> {
        let cancel = tokio_util::sync::CancellationToken::new();
        self.ensure_container_guarded(store, &cancel, None, run_hook, true, switch)
    }

    /// Names the container a start runs in. The one it ran in before is left behind when that is
    /// another container on another endpoint. A left one on this endpoint may be set aside next
    /// to it, so keep its exact ID until a launch actually reuses it or proves it gone.
    pub fn record_sandbox_pin(&mut self, pin: Option<crate::session::SandboxPin>) {
        let before = std::mem::replace(&mut self.sandbox_pin, pin);
        if let Some(now) = &self.sandbox_pin {
            let elsewhere = |left: &crate::session::SandboxPin| {
                !same_guest(left, now)
                    && (!left.runtime.same_endpoint(&now.runtime)
                        || in_other_store(left, now)
                        || now.runtime.kind == crate::session::ContainerRuntimeName::AppleContainer
                            && left.runtime != now.runtime)
            };
            (self.left_sandbox_pins).retain(|left| !same_guest(left, now));
            if let Some(mut before) = before.filter(elsewhere) {
                before.parked_for_warning.clear();
                self.left_sandbox_pins.push(before);
                self.left_container_count += 1;
            }
        }
    }

    pub(super) fn left_container_ids(&self) -> Result<Vec<String>> {
        if self.left_sandbox_pins.is_empty() {
            return Ok(Vec::new());
        }
        let runtime = containers::get_container_runtime();
        let here = (runtime.kind == containers::RuntimeKind::AppleContainer)
            .then(|| containers::RuntimeExecutionSnapshot::capture(&runtime))
            .transpose()?;
        Ok((self.left_sandbox_pins.iter())
            .filter(|left| here.as_ref().is_none_or(|here| left.runtime == *here))
            .map(|left| left.container_id.clone())
            .collect())
    }

    fn forget_left_container_after_start(
        &mut self,
        store: &dyn SessionStore,
        container: &containers::DockerContainer,
    ) {
        if let Err(error) =
            self.forget_left_container_here(store, container, LeftContainerCheck::Start)
        {
            tracing::warn!(target: "containers.runtime", session = %self.id, error = %format_args!("{error:#}"),
                "could not check for a left sandbox container");
        }
    }

    /// Forgets the container that an earlier start left on the configured endpoint, or that
    /// `container` is, under any of its names, when another address of that engine reached it.
    /// One set aside next to another stays listed.
    pub(super) fn forget_left_container_here(
        &mut self,
        store: &dyn SessionStore,
        container: &containers::DockerContainer,
        check: LeftContainerCheck,
    ) -> Result<()> {
        if self.left_sandbox_pins.is_empty() {
            if let Some(pin) = &mut self.sandbox_pin {
                pin.parked_for_warning.clear();
            }
            return Ok(());
        }
        let ContainerSlots { usual, asides } =
            container.every_container().context(UNCHECKED_CONTAINERS)?;
        let here = observe_sandbox_runtime()?;
        let store_here = here.podman_store();
        let identity_here =
            |pin: &crate::session::SandboxPin| pin_matches_runtime(pin, &here, store_here.as_ref());
        // Docker and Podman IDs identify a guest across aliases. Apple IDs are names.
        let verified = self
            .sandbox_pin
            .as_ref()
            .filter(|pin| usual.as_ref() == Some(&pin.container_id) && identity_here(pin));
        let missing: Vec<_> = verified
            .into_iter()
            .flat_map(|pin| &pin.parked_for_warning)
            .filter(|parked| crate::session::worktree_edit::confirmed_gone(container, &parked.id))
            .map(|parked| parked.id.as_str())
            .collect();
        // `local://podman` names no store: only the saved one can say what is gone.
        let reaches = |left: &crate::session::SandboxPin| {
            left.runtime.same_endpoint(&here) && identity_here(left)
        };
        // No launch outcome is known here. Only authoritative absence retires protection;
        // record_sandbox_pin retires the exact guest when a launch actually reuses it.
        let gone: Vec<_> = self
            .left_sandbox_pins
            .iter()
            .filter(|left| {
                usual.as_ref() != Some(&left.container_id)
                    && !asides.iter().any(|(_, id)| *id == left.container_id)
                    && ((identity_here(left) && missing.contains(&left.container_id.as_str()))
                        || (reaches(left)
                            && crate::session::worktree_edit::confirmed_gone(
                                container,
                                &left.container_id,
                            )))
            })
            .cloned()
            .collect();
        let stays =
            |left: &crate::session::SandboxPin| !gone.iter().any(|gone| same_guest(gone, left));
        if !self.left_sandbox_pins.iter().all(stays) {
            self.left_sandbox_pins.retain(stays);
            store.update(|rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == self.id) {
                    row.left_sandbox_pins.retain(stays);
                }
                Ok(())
            })?;
        }
        if check == LeftContainerCheck::Start {
            if let Some(pin) = &mut self.sandbox_pin {
                pin.parked_for_warning.clear();
                if usual.as_ref() == Some(&pin.container_id) {
                    pin.parked_for_warning.extend(
                        asides
                            .iter()
                            .filter(|(_, id)| container.keep.contains(id))
                            .map(|(name, id)| ParkedSandboxContainer {
                                id: id.clone(),
                                name: name.clone(),
                            }),
                    );
                }
            }
        }
        Ok(())
    }

    /// The name of a left container that is set aside.
    fn parked_left_container<'a>(&self, asides: &'a [(String, String)]) -> Option<&'a str> {
        (self.left_sandbox_pins.iter()).find_map(|left| {
            (asides.iter())
                .find(|(_, id)| *id == left.container_id)
                .map(|(name, _)| name.as_str())
        })
    }

    pub(super) fn verify_recreate_slots(&self, before: &RecreateContainerCustody) -> Result<()> {
        anyhow::ensure!(
            self.is_sandboxed() && self.observe_recreate_slots()? == *before,
            recreate_identity_changed(),
        );
        Ok(())
    }

    pub(super) fn observe_recreate_slots(&self) -> Result<RecreateContainerCustody> {
        let container = DockerContainer::from_session_id(&self.id);
        let unchecked = |error: anyhow::Error| {
            tracing::warn!(target: "containers.runtime", session = %self.id, %error,
                "could not verify the sandbox slots for Recreate");
            DockerError::ContainerKept(UNCHECKED_CONTAINERS.into())
        };
        let configured = containers::RuntimeExecutionSnapshot::capture(container.runtime())
            .map_err(unchecked)?;
        let executable =
            SlotExecutable::read(&configured).map_err(|error| unchecked(error.into()))?;
        let (route, store) = if configured.endpoint == "local://podman" {
            configured.clone().for_slot_mutation().map_err(|error| {
                // The unfrozen store may only furnish diagnostics, never absence or permission.
                let id = configured.slot_id(&container.name).ok().flatten();
                tracing::warn!(target: "containers.runtime", session = %self.id, %error,
                    "could not freeze the local Podman store for Recreate");
                unverified_podman_store(&container.name, id.as_deref())
            })?
        } else {
            (configured, None)
        };
        let slots = route
            .container_slots(&container.name)
            .map_err(|error| unchecked(error.into()))?;
        let parked = self.parked_left_container(&slots.asides);
        let spared = match (slots.usual.as_deref(), parked) {
            (Some(_), Some(name)) => return Err(two_kept_containers(&container.name, name)),
            (Some(id), None) => {
                self.check_recreate_returned(&container, id, &route, store.as_ref())?
            }
            (None, parked) => parked.is_some(),
        };
        let active = self.sandbox_pin.as_ref();
        if route.endpoint == "local://podman"
            && active.is_some_and(|pin| {
                pin.runtime.same_endpoint(&route)
                    && local_podman_store_match(pin, store.as_ref()).is_none()
            })
        {
            return Err(unverified_podman_store(&container.name, slots.usual.as_deref()).into());
        }
        if let Some(pin) = active.filter(|pin| {
            pin.runtime.same_endpoint(&route)
                && recreate_pin_matches_runtime(pin, &route, store.as_ref())
                && !slots.ids().any(|id| id == pin.container_id)
        }) {
            // A different usual-name guest does not prove that the saved ID is gone. Do not
            // start over it and publish another pin on this endpoint either.
            if slots.usual.is_some() || !matches!(route.slot_id(&pin.container_id), Ok(None)) {
                return Err(recreate_identity_changed());
            }
        }
        anyhow::ensure!(executable.matches(&route), recreate_identity_changed());
        Ok(RecreateContainerCustody {
            name: container.name,
            route,
            executable,
            store,
            slots,
            spared,
            active: active.cloned(),
        })
    }

    /// Whether Recreate must spare the usual-name guest and let launch decide what to reuse.
    fn check_recreate_returned(
        &self,
        container: &DockerContainer,
        id: &str,
        here: &containers::RuntimeExecutionSnapshot,
        store_here: Option<&containers::PodmanStore>,
    ) -> Result<bool> {
        // Returning is not reuse: provider inputs, hooks or mounts may still replace this guest.
        // Keep its exact ID until a launch actually takes it back or proves it gone.
        let candidates = || {
            self.left_sandbox_pins
                .iter()
                .filter(|left| left.container_id == id && left.runtime.kind == here.kind)
        };
        if here.kind == crate::session::ContainerRuntimeName::AppleContainer
            && candidates()
                .chain(
                    self.sandbox_pin
                        .as_ref()
                        .into_iter()
                        .filter(|pin| pin.container_id == id && pin.runtime.kind == here.kind),
                )
                .any(|pin| pin.runtime != *here)
        {
            return Err(DockerError::ContainerKept(format!(
                "AoE could not verify that Apple Container's current route identifies the saved \
                 sandbox container {id}, so it kept it. Restore the saved runtime route or \
                 verify and recover the named container manually before retrying"
            ))
            .into());
        }
        if candidates().any(|left| recreate_pin_matches_runtime(left, here, store_here)) {
            if self.is_structured() {
                let inspected = here.inspect_slot(id).context(UNCHECKED_CONTAINERS)?;
                let inspected = inspected
                    .as_ref()
                    .filter(|inspected| inspected.id == id)
                    .context(UNCHECKED_CONTAINERS)?;
                self.ensure_inspected_workspace_is_project(
                    container,
                    inspected,
                    Some((here, store_here)),
                )?;
            }
            return Ok(true);
        }
        // A matching ID in a local Podman store is not evidence of a different guest unless
        // both stores are known and differ. Unknown must not become consent to discard by name.
        if here.endpoint == "local://podman"
            && candidates().any(|left| local_podman_store_match(left, store_here).is_none())
        {
            return Err(unverified_podman_store(&container.name, Some(id)).into());
        }
        Ok(false)
    }

    pub(super) fn discard_recreate_slots(
        &mut self,
        store: &dyn SessionStore,
        checked: &RecreateContainerCustody,
    ) -> Result<()> {
        let RecreateContainerCustody {
            name,
            route,
            executable,
            store: podman_store,
            slots,
            spared,
            active,
        } = checked;
        let still_same_client = || executable.matches(route);
        anyhow::ensure!(still_same_client(), recreate_identity_changed());
        let same_identity = |pin: &crate::session::SandboxPin| {
            recreate_pin_matches_runtime(pin, route, podman_store.as_ref())
        };
        let exact_absence = |id: &str| {
            still_same_client() && matches!(route.slot_id(id), Ok(None)) && still_same_client()
        };
        let seen = |id: &str| slots.ids().any(|seen| seen == id);
        let verified_active = active
            .as_ref()
            .filter(|pin| slots.usual.as_ref() == Some(&pin.container_id) && same_identity(pin));
        // If a left guest was observed, its ID still protects it even if a later probe says
        // it is absent. Across aliases, the active guest's observed park record links it here.
        let gone: Vec<_> = self
            .left_sandbox_pins
            .iter()
            .filter(|left| {
                same_identity(left)
                    && !seen(&left.container_id)
                    && (left.runtime.same_endpoint(route)
                        || verified_active.is_some_and(|pin| {
                            pin.parked_for_warning
                                .iter()
                                .any(|parked| parked.id == left.container_id)
                        }))
                    && exact_absence(&left.container_id)
            })
            .cloned()
            .collect();
        let stays = |pin: &crate::session::SandboxPin| !gone.contains(pin);
        if !gone.is_empty() {
            store.update(|rows, _| {
                if let Some(row) = rows.iter_mut().find(|row| row.id == self.id) {
                    row.left_sandbox_pins.retain(stays);
                }
                Ok(())
            })?;
            self.left_sandbox_pins.retain(stays);
        }
        if *spared {
            return Ok(());
        }
        let clear_pin = active.as_ref().filter(|pin| same_identity(pin));
        // Only a proved empty usual slot on the saved endpoint can attest absence of an
        // unobserved active guest. A different occupant is not that evidence.
        let absent_pin = clear_pin.filter(|pin| {
            slots.usual.is_none() && !seen(&pin.container_id) && pin.runtime.same_endpoint(route)
        });
        let mut removed_pin = absent_pin.is_some_and(|pin| exact_absence(&pin.container_id));
        if absent_pin.is_some() && !removed_pin {
            return Err(recreate_identity_changed());
        }
        let removed = slots.ids().try_for_each(|id| -> Result<()> {
            if route.kind == crate::session::ContainerRuntimeName::AppleContainer {
                anyhow::ensure!(
                    still_same_client() && route.slot_id(name)?.as_deref() == Some(id),
                    recreate_identity_changed(),
                );
            }
            anyhow::ensure!(still_same_client(), recreate_identity_changed());
            route.remove_slot(id, true).with_context(|| format!(
                "failed to remove the selected sandbox container (ID {id}); check the runtime before retrying"
            ))?;
            if clear_pin.is_some_and(|pin| pin.container_id == id) {
                if !exact_absence(id) {
                    return Err(recreate_identity_changed());
                }
                removed_pin = true;
            }
            Ok(())
        });
        // Retire only the exact durable pin, even when removal of a later aside failed.
        if removed_pin {
            store.update(|rows, _| {
                if let Some(row) = rows
                    .iter_mut()
                    .find(|row| row.id == self.id && row.sandbox_pin == *active)
                {
                    row.forget_sandbox_pin();
                }
                Ok(())
            })?;
            if self.sandbox_pin == *active {
                self.forget_sandbox_pin();
            }
        }
        removed
    }

    /// What to tell the user while this session has left containers.
    pub fn left_container_warning(&self) -> Option<String> {
        let now = self.sandbox_pin.as_ref();
        let mut places = Vec::new();
        let mut parked = Vec::new();
        let mut unnamed_here = false;
        let mut other_storage = false;
        for left in &self.left_sandbox_pins {
            let observed = now.and_then(|now| {
                now.parked_for_warning
                    .iter()
                    .find(|parked| parked.id == left.container_id)
            });
            if let Some(observed) = observed {
                parked.push(format!("\"{}\"", observed.name));
            } else if now.is_some_and(|now| {
                left.runtime.same_endpoint(&now.runtime) && !in_other_store(left, now)
            }) {
                unnamed_here = true;
            } else {
                let local = left.runtime.endpoint.starts_with("local://");
                let storage = (left.store.as_ref())
                    .filter(|_| now.is_some_and(|now| left.runtime.same_endpoint(&now.runtime)))
                    .map(|store| format!(" with storage in {}", store.graph_root));
                other_storage |= storage.is_some();
                places.push(format!(
                    "{}{}{} (container ID {})",
                    if local { "local " } else { "" },
                    left.runtime.place(),
                    storage.unwrap_or_default(),
                    left.container_id
                ));
            }
        }
        let elsewhere = match places.as_slice() {
            [] => None,
            [place] => Some((
                format!("its old one was built on {place}"),
                if other_storage {
                    "that storage"
                } else {
                    "that address"
                },
            )),
            _ => Some((
                format!("its old ones were built on {}", places.join(" and ")),
                "one of those addresses",
            )),
        }
        .map(|(built, again)| {
            format!(
                "This session now runs in another sandbox container: {built}, which AoE no \
                 longer uses. The old container may still be running there, and holds any \
                 files saved outside the mounted folders. To go back to it, set AoE to use \
                 {again} again, then restart this session. If you don't need it, remove it there \
                 by its container ID."
            )
        });
        let set_aside = match parked.as_slice() {
            [] if !unnamed_here => None,
            [] => Some("under an unverified name".to_owned()),
            _ => Some(format!(
                "under the name{} {}",
                if parked.len() == 1 { "" } else { "s" },
                parked.join(" and ")
            )),
        }
        .map(|names| {
            let (container, they, them) = if parked.len() > 1 {
                ("earlier sandbox containers", "They hold", "them")
            } else {
                ("an earlier sandbox container", "It holds", "it")
            };
            let action = if parked.is_empty() {
                "AoE could not verify its name. Check the container engine before removing anything.".to_owned()
            } else {
                format!("If you don't need {them}, remove {them}, then restart this session.")
            };
            format!(
                "AoE kept {container} of this session next to the one it uses now, {names}. \
                 {they} any files saved outside the mounted folders. {action}"
            )
        });
        match (elsewhere, set_aside) {
            (Some(elsewhere), Some(set_aside)) => Some(format!("{elsewhere} {set_aside}")),
            (elsewhere, set_aside) => elsewhere.or(set_aside),
        }
    }

    /// `agent_launch` starts the agent, so a running container that does not hold its
    /// provider inputs is replaced; without it a running container is always reused.
    fn ensure_container_guarded(
        &mut self,
        store: &dyn SessionStore,
        cancel: &tokio_util::sync::CancellationToken,
        launch_generation: Option<u64>,
        mut run_hook: impl BeforeStartHook,
        agent_launch: bool,
        switch: Option<&str>,
    ) -> Result<(containers::DockerContainer, bool)> {
        let acp_workspace_guard = self.is_structured();
        let launch_config = store.launch_configuration(self.repo_config_path())?;
        let global_config = &launch_config.global;
        let profile_config = &launch_config.profile;
        let checkpoint = || {
            store.check_available()?;
            if cancel.is_cancelled() {
                anyhow::bail!("sandbox start cancelled");
            }
            Ok(())
        };
        // Owned, because the pull below reads it after `self` is borrowed
        // mutably again by the reconciliation steps in between.
        let image = self
            .sandbox_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Cannot ensure container for non-sandboxed session"))?
            .image
            .clone();
        let mut container = DockerContainer::new(
            &self.id,
            &image,
            global_config.sandbox.container_runtime.into(),
        );
        let recorded = self
            .sandbox_info
            .as_ref()
            .and_then(|sandbox| sandbox.container_id.clone());
        container.keep = self.left_container_ids()?;
        container.recover_aside(recorded.as_deref())?;
        // Nothing runs in the container of a switch that was cut off.
        if (container.has_aside() || self.unsaved_container.is_some())
            && self.is_structured()
            && !container.is_running()?
        {
            container.undo_unsaved(recorded.as_deref(), self.unsaved_container.as_deref())?;
            container.recover_aside(recorded.as_deref())?;
        }
        // The image a new container runs: the automatic one may fall back to its minor tag.
        // Pulls only a missing one, aborting when the start is cancelled. A create that asks for
        // the latest image force-pulls earlier, before its hooks.
        let mut resolved_image: Option<String> = None;
        let mut replacement_image = || -> Result<String> {
            checkpoint()?;
            if let Some(resolved) = &resolved_image {
                return Ok(resolved.clone());
            }
            let resolved =
                containers::ContainerRuntime::from(global_config.sandbox.container_runtime)
                    .ensure_image(
                        &image,
                        launch_config.sandbox().picks_automatic_image(&image),
                        cancel,
                    )?;
            checkpoint()?;
            Ok(resolved_image.insert(resolved).clone())
        };
        // The move sets a stopped container aside, of the current store generation too.
        if self.sandbox_store_move_pending() && container.exists()? && !container.is_running()? {
            container.ensure_replaceable()?;
        }
        // A come-up resolves its `before_start` environment, and gates on it again if it has
        // to mint, before any destructive step below (store move, container removal, image
        // pull): a refusal then leaves everything as it was. A running container comes up
        // nothing and leaves the session's resolution alone. A launch without an admission, such
        // as a paired terminal's, resolves it here only if a store move may set its container
        // aside.
        self.before_start_minted_for_launch = false;
        let admitted = self.launch_admission.is_some();
        if !launch_config.profile.host_hooks.before_start.is_empty()
            && (admitted || self.sandbox_store_move_pending() && container.exists()?)
            && !container.is_running()?
        {
            if let (false, Some(generation)) = (admitted, launch_generation) {
                self.set_launch_owner(store, generation, None)?;
            }
            self.ensure_before_start_env(true, &launch_config, &mut run_hook)?;
            self.before_start_minted_for_launch = true;
        }
        // Migration takes the transition lock exclusively, before the shared guard below.
        if self.sandbox_store_move_pending() {
            // Refuse a conflicting mount and get the new image before the move.
            if container.exists()? && !container.is_running()? {
                if acp_workspace_guard {
                    self.ensure_planned_mount_is_project(&launch_config)?;
                }
                replacement_image()?;
            }
            if self.move_sandbox_store_in(store, &container)? {
                container.recover_aside(None)?;
                self.reconcile_from_store(store)?;
            }
        }
        let mut launch_locks = launch_generation
            .map(|generation| self.reacquire_launch_locks_after_hooks(store, generation, Ok(())))
            .transpose()?;
        self.warn_legacy_agent_config_mounts(profile_config);
        let mut transition_lock = self.container_transition_lock()?;
        // Decided on the disk row, as below.
        if container.has_aside() && !container.exists()? && self.try_reconcile_from_store(store)? {
            container.take_back_built_for(self.container_agent_identity()?)?;
        }
        // A container built for another agent mounts that agent's config.
        // Decide on the disk row and a resolved profile: a stale in-memory copy
        // or a defaulted config would remove a valid container. A failed reload
        // still permits reuse, never removal.
        let mut other_tool = false;
        if container.exists()? {
            let reloaded = self.try_reconcile_from_store(store);
            if self.built_for_other_tool(&container)? {
                reloaded.context(
                    "cannot confirm the session's tool before removing its sandbox container",
                )?;
                if self.terminal_destination_preflight && container.is_running()? {
                    return Err(DestinationContainerDeferred.into());
                }
                container.ensure_replaceable()?;
                if acp_workspace_guard {
                    self.ensure_planned_mount_is_project(&launch_config)?;
                }
                other_tool = true;
            } else if let Err(error) = reloaded {
                tracing::warn!(
                    target: "session.store",
                    session = %self.id,
                    error = %format_args!("{error:#}"),
                    "failed to reload disk state before reusing the sandbox container; using in-memory value"
                );
            }
        }
        // After every reload above, which may have replaced the tool.
        let command = self.get_tool_command().into_owned();
        // Fence native content around runtime effects, not reentrant hooks. Refuses a row
        // whose store move is pending, so no container is reused for one.
        let mut content_admission =
            Some(crate::migrations::v033_isolate_sandbox_content::admit_fresh_instance(self)?);
        // Every lock is given up around the hook and taken back once the slot is free, after
        // the caller's own locks (which `run_hook` restores first): launch locks, content
        // admission, transition lock.
        let mut scoped_hook = Releasing::new(
            (
                &mut run_hook,
                &mut launch_locks,
                &mut transition_lock,
                &mut content_admission,
                false,
                false,
            ),
            |(inner, launch_locks, transition, admission, released, failed), instance, config| {
                if let Some(generation) = launch_generation {
                    instance.set_launch_owner(store, generation, None)?;
                }
                drop(admission.take());
                drop(transition.take());
                drop(launch_locks.take());
                *released = true;
                let result = inner.run(instance, config);
                *failed = result.is_err();
                result
            },
            |(inner, launch_locks, transition, admission, released, failed), instance| {
                let restored = inner.restore(instance);
                if !std::mem::take(released) {
                    return restored;
                }
                **launch_locks = launch_generation
                    .map(|generation| {
                        instance.reacquire_launch_locks_after_hooks(store, generation, Ok(()))
                    })
                    .transpose()?;
                restored?;
                // `settled` returns the hook's own error.
                if *failed {
                    return Ok(());
                }
                checkpoint()?;
                **admission = Some(
                    crate::migrations::v033_isolate_sandbox_content::admit_fresh_instance(
                        instance,
                    )?,
                );
                **transition = instance.container_transition_lock()?;
                store.check_available()
            },
        );

        // `Some` replaces the existing container, and holds whether it may be running.
        let mut replace = None;
        if other_tool {
            self.ensure_before_start_env(true, &launch_config, &mut scoped_hook)?;
            // Decided again: the hook gives the locks up and may reload the row.
            if container.exists()? && self.built_for_other_tool(&container)? {
                tracing::info!(
                    target: "containers.runtime",
                    session = %self.id,
                    "replacing sandbox container built for another tool"
                );
                replace = Some(true);
            }
        }
        if replace.is_none() && container.is_running()? {
            if acp_workspace_guard {
                self.ensure_container_mounts_project(&container)?;
            }
            if self.sandbox_store_generation >= container_config::CURRENT_SANDBOX_STORE_GENERATION
                && Self::on_older_store(&container)?
            {
                anyhow::bail!(
                    "running sandbox {} uses a legacy store generation; stop it before relaunch",
                    self.id
                );
            }
            let unfilled = (self.sandbox_info.as_ref())
                .is_some_and(|sandbox| sandbox.before_start_env.is_empty());
            if agent_launch && unfilled {
                // Into the slot, so a replacement below comes up with this run.
                let fresh = std::time::Duration::ZERO;
                self.resolve_before_start_in_slot(&launch_config, fresh, &mut scoped_hook)?;
            }
            // Already up: not a come-up, so don't re-mint. Fill lazily only if a
            // fresh process attached to a running container with no values yet.
            self.ensure_before_start_env(false, &launch_config, &mut scoped_hook)?;
            // Still rotating the copy in its store.
            if self.predates_shared_credential(&container, &command, &profile_config.session)? {
                anyhow::bail!(
                    "running sandbox {} predates the shared credential file; stop it, then relaunch to rebuild it",
                    self.id
                );
            }
            // Not a come-up: the credential file stays with the containers'
            // own rotation, and is only seeded when it holds none.
            let fold = container_config::CredentialFold::SeedOnly;
            container_config::refresh_agent_configs_for_instance(
                profile_config,
                &self.id,
                &self.tool,
                Some(command.as_str()),
                fold,
                (
                    global_config.skills.auto_propagate,
                    Path::new(&self.container_workdir()),
                ),
            );
            let mut config = self.build_container_config_with(&launch_config, fold)?;
            let mut reused = !agent_launch || container.provider_inputs_match(&config)?;
            if !reused {
                if self.terminal_destination_preflight {
                    return Err(DestinationContainerDeferred.into());
                }
                // Decided again on the hook values a replacement comes up with, which the
                // admission's gate may refuse before anything is removed.
                self.ensure_before_start_env(true, &launch_config, &mut scoped_hook)?;
                config = self.build_container_config_with(&launch_config, fold)?;
                reused = container.provider_inputs_match(&config)?;
            }
            if reused {
                self.finish_container_reuse(
                    store,
                    &mut container,
                    &config,
                    &command,
                    &profile_config.session,
                    launch_generation,
                )?;
                return Ok((container, false));
            }
            container.ensure_replaceable()?;
            if acp_workspace_guard {
                self.ensure_config_mounts_project(&config)?;
            }
            replace = Some(true);
        }

        if self.sandbox_store_generation < container_config::CURRENT_SANDBOX_STORE_GENERATION {
            anyhow::bail!(
                "sandbox store transition is pending for {}; stop the other sandboxed sessions sharing this agent's store, then relaunch it or run `aoe migrate`",
                self.id
            );
        }

        if replace.is_none() && container.exists()? {
            if Self::on_older_store(&container)? {
                container.ensure_replaceable()?;
            }
            // A stopped container is restarted or replaced, a come-up either way: refresh so a
            // short-lived token is re-minted, and a refusal keeps the container.
            self.ensure_before_start_env(true, &launch_config, &mut scoped_hook)?;
            if Self::on_older_store(&container)? {
                if acp_workspace_guard {
                    self.ensure_planned_mount_is_project(&launch_config)?;
                }
                replace = Some(false);
            } else {
                container_config::refresh_agent_configs_for_instance(
                    profile_config,
                    &self.id,
                    &self.tool,
                    Some(command.as_str()),
                    container_config::CredentialFold::Freshest,
                    (
                        global_config.skills.auto_propagate,
                        Path::new(&self.container_workdir()),
                    ),
                );
                let config = self.build_container_config(&launch_config)?;
                // Built before its agent shared a credential file, so it
                // mounts only the store, whose copy the come-up no longer
                // refreshes; or holding other provider inputs.
                // The provider inputs come first: an unknown one keeps the container whatever
                // the rest says.
                if !container.provider_inputs_match(&config)?
                    || container.shared_credential_mounts_match(&config)? == Some(false)
                {
                    container.ensure_replaceable()?;
                    if acp_workspace_guard {
                        self.ensure_config_mounts_project(&config)?;
                    }
                    replace = Some(false);
                } else {
                    if acp_workspace_guard {
                        self.ensure_container_mounts_project(&container)?;
                    }
                    container_config::place_shadowed_credential_mountpoints(&config);
                    checkpoint()?;
                    // Revoke before the start: its mounts are the old ones, and a
                    // failed revocation must stop the reuse before anything runs.
                    // The workdir comes from `docker inspect`, which needs no running
                    // container.
                    self.reconcile_container_workdir(&container);
                    container_config::ensure_folder_trust_config_for_active_agent(
                        &self.tool,
                        Some(command.as_str()),
                        &profile_config.session,
                        &self.id,
                        &self.container_workdir(),
                        self.is_yolo_mode(),
                    )?;
                    container.start()?;
                    container.ensure_up_over_aside()?;
                    self.finish_container_reuse(
                        store,
                        &mut container,
                        &config,
                        &command,
                        &profile_config.session,
                        launch_generation,
                    )?;
                    return Ok((container, false));
                }
            }
        }

        let used_image = replacement_image()?;
        if replace.is_some() {
            container.ensure_replaceable()?;
        }
        // Before the config below seeds credentials that the old container could still rotate,
        // and because it holds the published ports.
        if replace == Some(true) && container.is_running()? {
            container.stop().map_err(plainly(NOT_STOPPED))?;
        }
        // Record what the container actually runs.
        if used_image != image {
            if let Some(sandbox) = self.sandbox_info.as_mut() {
                sandbox.image = used_image.clone();
            }
            container.image.clone_from(&used_image);
        }

        // Mint before building the container config so the docker-run env also
        // carries the values (leak-safe via the inherit path in run_create).
        // A container being replaced was minted for above.
        if replace.is_none() {
            self.ensure_before_start_env(true, &launch_config, &mut scoped_hook)?;
        }
        // A `before_start` hook may have reloaded the row, which records the
        // requested image again.
        if let Some(sandbox) = self.sandbox_info.as_mut() {
            sandbox.image = used_image;
        }
        // No earlier container runs with a trust record this launch cannot clear.
        container_config::discard_staged_declared_trust(
            &self.tool,
            Some(command.as_str()),
            &profile_config.session,
            &self.id,
        );
        let mut config = self.build_container_config(&launch_config)?;
        // The profile `spawn_prepared_launch` gives `scope_prefix_for`, so the
        // container lands in its session's slice.
        config.cgroup_parent =
            crate::process::systemd::slice_for(store.storage().profile(), &self.id);
        if acp_workspace_guard {
            self.ensure_config_mounts_project(&config)?;
        }
        // Still the workdir the *previous* container was created with; the pin below
        // is what moves it forward.
        let stranded = container_config::stranded_named_ignore_volumes(
            &config,
            &self.id,
            self.sandbox_info
                .as_ref()
                .and_then(|sandbox| sandbox.container_workdir.as_deref()),
        );
        checkpoint()?;
        // A replaced container holds them until it is gone.
        container.stranded_volumes = Some((self.id.clone(), stranded));
        if replace.is_none() {
            container.reclaim_stranded_volumes();
        }
        container_config::place_shadowed_credential_mountpoints(&config);
        checkpoint()?;
        // Held across create so the inode cannot be freed and reused meanwhile.
        let root_before = Self::open_workspace_root(&config);
        config.workspace_root_identity = root_before.as_ref().map(|(_, identity)| *identity);
        config.provider_sources = container.sources_at_create(&config);
        config.switch = switch.map(str::to_owned);
        // Everything that can fail without touching the old container is above.
        if replace.is_some() {
            container.set_aside(&Aside::Replaced)?;
        }
        let (container_id, created) = container.create_replacing(&config)?;
        // A timed-out create can return a container already there, built from
        // another config: its label, not this config's identity, describes it.
        if !created {
            config.workspace_root_identity = container.workspace_root_identity(&container_id)?;
        }
        self.identity_publisher_launched = self.identity_publisher_launched_from(
            config.identity_publisher_installed,
            true,
            || hook_runtime_available(&container),
        );

        self.record_sandbox_pin(container.pin(&container_id, None, Some(&config)));
        self.forget_left_container_after_start(store, &container);
        if let Some(ref mut sandbox) = self.sandbox_info {
            sandbox.container_id = Some(container_id);
            // Pin the workdir to exactly what the container was built with, so
            // later `docker exec -w` can never drift from it (#2414).
            sandbox.container_workdir = Some(config.working_dir.clone());
            sandbox.workspace_root_identity = config.workspace_root_identity;
            if sandbox.workspace_root_identity.is_none() {
                tracing::warn!(
                    target: "containers.runtime",
                    path = %self.project_path,
                    "project root unreadable at container creation; ACP fs root left unchecked"
                );
            }
        }

        Ok((container, created))
    }

    /// The mount that covers the workdir (the longest container path), with the
    /// workdir relative to it.
    fn workspace_mount<'a>(
        volumes: &'a [crate::containers::container_interface::VolumeMount],
        workdir: &'a Path,
    ) -> Option<(
        &'a crate::containers::container_interface::VolumeMount,
        &'a Path,
    )> {
        volumes
            .iter()
            .filter_map(|volume| {
                let relative = workdir.strip_prefix(&volume.container_path).ok()?;
                Some((volume, relative))
            })
            .max_by_key(|(volume, _)| volume.container_path.len())
    }

    /// Where the workdir is mounted from on the host.
    fn workspace_mount_source(
        volumes: &[crate::containers::container_interface::VolumeMount],
        workdir: &str,
    ) -> Option<std::path::PathBuf> {
        let (volume, relative) = Self::workspace_mount(volumes, Path::new(workdir))?;
        Some(Path::new(&volume.host_path).join(relative))
    }

    /// The workdir as the container config mounts it, with its identity: the mount
    /// source walked to the workdir, so the mount and the identity share one
    /// resolution. A root ACP does not pin then fails its check; `None` only when
    /// no mount covers the workdir or it cannot be read.
    fn open_workspace_root(
        config: &crate::containers::ContainerConfig,
    ) -> Option<(
        crate::session::AnchoredDir,
        crate::session::DirectoryIdentity,
    )> {
        let (volume, relative) =
            Self::workspace_mount(&config.volumes, Path::new(&config.working_dir))?;
        let source = Path::new(&volume.host_path);
        let mount = crate::session::AnchoredDir::open_traversal(source).ok()?;
        let dir = if relative.as_os_str().is_empty() {
            mount
        } else {
            mount.child(relative).ok()?
        };
        let identity = dir.directory_identity().ok()?;
        Some((dir, identity))
    }

    /// Store-scoped `try_reconcile_from_disk`: `Ok(false)` when the row is
    /// gone from disk (nothing to decide against), `Err` on a storage
    /// failure so a corrupt registry fails the launch instead of removing
    /// a container the in-memory row misdescribes.
    fn try_reconcile_from_store(&mut self, store: &dyn SessionStore) -> Result<bool> {
        match self.reconcile_from_store(store) {
            Ok(()) => Ok(true),
            Err(error)
                if error.downcast_ref::<LifecycleReservationError>()
                    == Some(&LifecycleReservationError::Superseded) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// What a container built for the session now would be labelled with.
    pub fn container_agent_identity(&self) -> Result<String> {
        container_config::container_agent_identity(
            &self.tool,
            Some(&self.get_tool_command()),
            &self.source_profile,
        )
        .context("cannot resolve the session's agent to check its sandbox container")
    }

    /// Refuses a switch to this row's agent, before anything is stopped, when the runtime
    /// cannot keep the container of the agent the session has now.
    pub fn ensure_agent_can_change(&self) -> Result<()> {
        if self.is_sandboxed() {
            let mut container = DockerContainer::from_session_id(&self.id);
            container.keep = self.left_container_ids()?;
            // The restart removes the container of a switch that was cut off.
            if !container.is_unsaved(self.unsaved_container.as_deref())? {
                container.ensure_agent_can_change(&self.container_agent_identity()?)?;
            }
        }
        Ok(())
    }

    /// The container mounts the config of another tool than the session's.
    fn built_for_other_tool(&self, container: &DockerContainer) -> Result<bool> {
        Ok(container.agent_tool_matches(&self.container_agent_identity()?)? == Some(false))
    }

    /// The container mounts a store of an earlier layout.
    fn on_older_store(container: &DockerContainer) -> Result<bool> {
        Ok(container.sandbox_store_generation_matches()? == Some(false))
    }

    /// Refuses a Structured switch to `agent` or `provider`, before anything is stopped, when its
    /// launch would have to replace the container and the runtime cannot keep it, or when AoE
    /// cannot tell. The launch decides again. It plans the container as a launch into a running
    /// one does, and runs no hook: with a `before_start` hook, whose values may settle it, only
    /// the launch decides.
    pub fn ensure_switch_keeps_container(&self, agent: &str, provider: Option<&str>) -> Result<()> {
        let config = crate::session::storage::local_launch_configuration(
            &self.effective_profile(),
            self.repo_config_path(),
        );
        if !config.profile.host_hooks.before_start.is_empty() || self.sandbox_store_move_pending() {
            return Ok(());
        }
        let mut switched = self.clone();
        switched.launch_admission = Some(LaunchAdmission {
            agent: Some(agent.to_owned()),
            provider: None,
            request_env: Vec::new(),
        });
        if let Some(provider) = provider {
            switched.agent_provider = Some(provider.to_owned());
        }
        let Some(sandbox) = switched.sandbox_info.as_mut().filter(|s| s.enabled) else {
            return Ok(());
        };
        sandbox.provider.clone_from(&switched.agent_provider);
        let runtime = config.global.sandbox.container_runtime.into();
        let mut container = DockerContainer::new(&self.id, &sandbox.image, runtime);
        container.keep = self.left_container_ids()?;
        // The launch removes the container of a switch that was cut off.
        if !container.exists()? || container.is_unsaved(self.unsaved_container.as_deref())? {
            return Ok(());
        }
        let fold = container_config::CredentialFold::SeedOnly;
        let plan = switched.build_container_config_with(&config, fold)?;
        // What the launch replaces whatever the provider inputs are, known or not.
        let replaced = self.built_for_other_tool(&container)?
            || (!container.is_running()? && Self::on_older_store(&container)?);
        if replaced || !container.provider_inputs_match(&plan)? {
            container.ensure_switch_can_replace(provider.map_or("agent", |_| "provider"))?;
        }
        Ok(())
    }

    /// Whether the session's container was created before its agent shared a
    /// credential file, so the copy in its store is a token chain the
    /// container is still rotating. Read from the create-time label rather
    /// than from the config, since building the config folds that copy in.
    pub fn predates_shared_credential(
        &self,
        container: &DockerContainer,
        command: &str,
        session_config: &crate::session::config::SessionConfig,
    ) -> Result<bool> {
        if !container_config::agent_shares_credential_file(
            session_config,
            &self.tool,
            Some(command),
        ) {
            return Ok(false);
        }
        Ok(container.carries_shared_credential_label()? == Some(false))
    }

    /// Refuses a sandbox launch in `separate_login` mode while the shared credential its
    /// agent needs holds none, before any container or agent starts. The agent's login
    /// integration says whether this launch uses that credential at all: another auth
    /// route, such as a cloud provider pick or an API key, does not. An unreadable file
    /// counts as holding none. Keyed on `tool`, as the container's agent config mounts are,
    /// so another agent run in a `tool = "claude"` session is gated too.
    ///
    /// This is the hold decision only: a launch the active runtime cannot log in at all
    /// ([`SandboxLoginUnsupported`]) is never held, see [`Self::ensure_sandbox_launchable_for`].
    #[cfg(any(test, debug_assertions))]
    pub fn ensure_sandbox_login(&self) -> Result<(), SandboxLoginRequired> {
        self.ensure_sandbox_login_for(None, &[])
    }

    /// The hold decision of [`Self::ensure_sandbox_login`] on `config`, for the launch of the
    /// stored agent: reads only what the session already holds (its fresh hook resolution,
    /// never a hook run), so a poller can ask for every held session. `repo_session` is the
    /// profile and repository `session` settings a poller resolved once for many sessions.
    pub fn ensure_sandbox_login_with(
        &self,
        config: &crate::session::LaunchConfig,
        repo_session: Option<&crate::session::config::SessionConfig>,
    ) -> Result<(), SandboxLoginRequired> {
        let hook_env = self.trusted_before_start_env(config, std::time::Duration::ZERO);
        match self.sandbox_login_gate_with(config, repo_session, None, &[], hook_env) {
            Some((container_config::LoginGate::LoginRequired, target)) => {
                Err(self.login_required(&target))
            }
            _ => Ok(()),
        }
    }

    /// The launch configuration the files on disk give this row, for a test that decides on
    /// what a settings file says.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn test_launch_config(&self) -> crate::session::LaunchConfig {
        crate::session::storage::local_launch_configuration(
            &self.effective_profile(),
            Path::new(&self.project_path),
        )
    }

    /// The store of this row's profile on disk, for a test of the admission.
    #[cfg(test)]
    pub(crate) fn test_store(&self) -> Storage {
        Storage::open_unwatched(&self.effective_profile()).expect("open the profile's store")
    }

    #[cfg(test)]
    pub(crate) fn test_launchable(&mut self) -> anyhow::Result<()> {
        let store = self.test_store();
        self.ensure_sandbox_launchable(&store)
    }

    #[cfg(test)]
    pub(crate) fn test_launchable_for(
        &mut self,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
    ) -> anyhow::Result<()> {
        let store = self.test_store();
        self.ensure_sandbox_launchable_for(
            &store,
            (launch_agent, None),
            request_env,
            &mut Self::mint_before_start_env,
        )
    }

    #[cfg(test)]
    pub(crate) fn test_launchable_strict(&self) -> anyhow::Result<()> {
        self.ensure_sandbox_launchable_strict(&self.test_store())
    }

    #[cfg(test)]
    fn test_ensure_before_start_env(&mut self, force: bool) -> Result<()> {
        let config = self.test_launch_config();
        self.ensure_before_start_env(force, &config, &mut Self::mint_before_start_env)
    }

    /// [`Self::ensure_sandbox_login`] for a launch that carries a request's `provider_env`,
    /// which the launch forwards into the sandbox and so counts as its auth route, and the
    /// agent the request selected. `launch_agent` is the agent the launch will run; its
    /// adapter's allowlist decides which host variables cross, so it is what admission
    /// reads, and `None` is the stored agent. Both are read for this decision only, never
    /// stored; a launch without the request (a respawn, the reconciler) is admitted on what
    /// is stored.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn ensure_sandbox_login_for(
        &self,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
    ) -> Result<(), SandboxLoginRequired> {
        match self.sandbox_login_gate(launch_agent, request_env) {
            Some((container_config::LoginGate::LoginRequired, target)) => {
                Err(self.login_required(&target))
            }
            _ => Ok(()),
        }
    }

    /// The whole admission of a sandbox launch (see the module doc): the hold decision of
    /// `Self::ensure_sandbox_login_for` and the refusal of a login the runtime cannot
    /// perform ([`SandboxLoginUnsupported`]). The error downcasts to one of the two, or is a
    /// [`BeforeStartHookError`]. The target agent, the provider of a switch the row does not name
    /// yet, and the request environment stay on the row for the come-up of the same launch.
    pub fn ensure_sandbox_launchable_for(
        &mut self,
        store: &dyn SessionStore,
        (launch_agent, provider): (Option<&str>, Option<&str>),
        request_env: &[(String, String)],
        run_hook: &mut impl BeforeStartHook,
    ) -> anyhow::Result<()> {
        let config = store.launch_configuration(Path::new(&self.project_path))?;
        self.launch_admission = Some(LaunchAdmission {
            agent: launch_agent.map(str::to_string),
            provider: provider.map(str::to_string),
            request_env: request_env.to_vec(),
        });
        let gate = self.resolve_before_start_if_refused(
            Some(store),
            &config,
            launch_agent,
            request_env,
            std::time::Duration::ZERO,
            run_hook,
        )?;
        self.admission_result(gate)
    }

    /// The gate decision for this launch, resolving the `before_start` environment first when
    /// the cheap decision refuses and a configured hook has no resolution with `margin` of
    /// life left (see the module doc). The row is reconciled from `reconcile_from` first, so
    /// the hook sees the row the launch will run (`None` when the row already is that row, as
    /// a restart's with its settings applied), and the decision is taken on the environment
    /// just resolved.
    fn resolve_before_start_if_refused(
        &mut self,
        reconcile_from: Option<&dyn SessionStore>,
        config: &crate::session::LaunchConfig,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
        margin: std::time::Duration,
        run_hook: &mut impl BeforeStartHook,
    ) -> anyhow::Result<Option<(container_config::LoginGate, container_config::LoginTarget)>> {
        let refused = |gate: &Option<(container_config::LoginGate, _)>| {
            matches!(
                gate,
                Some((
                    container_config::LoginGate::LoginRequired
                        | container_config::LoginGate::Unsupported,
                    _
                ))
            )
        };
        let mut gate = self.sandbox_login_gate_with(
            config,
            None,
            launch_agent,
            request_env,
            self.trusted_before_start_env(config, margin),
        );
        if refused(&gate) && self.before_start_hook_pending(config, margin) {
            // The hook's environment is built from the reconciled row, and the reconciled
            // row may decide differently before any hook is needed.
            if let Some(Err(error)) =
                reconcile_from.map(|store| self.try_reconcile_from_store(store))
            {
                tracing::warn!(
                    target: "session.store",
                    session = %self.id,
                    error = %format_args!("{error:#}"),
                    "failed to reload disk state before resolving the before_start hook; using in-memory value"
                );
            }
            gate = self.sandbox_login_gate_with(
                config,
                None,
                launch_agent,
                request_env,
                self.trusted_before_start_env(config, margin),
            );
            if refused(&gate) && self.before_start_hook_pending(config, margin) {
                let resolved = self.resolve_before_start_in_slot(config, margin, run_hook)?;
                gate =
                    self.sandbox_login_gate_with(config, None, launch_agent, request_env, resolved);
            }
        }
        Ok(gate)
    }

    /// The admission's decision on what the session holds right now, running no hook and
    /// deferring nothing: a launch the cheap decision refuses is refused, whether its hook
    /// was never resolved, its resolution expired, would expire within a restart's safety
    /// margin, or a concurrent come-up consumed it. A restart re-checks with this under the
    /// lifecycle locks, immediately before it stops or discards anything (hooks may call
    /// `aoe` on the session, so none runs there).
    pub fn ensure_sandbox_launchable_strict(&self, store: &dyn SessionStore) -> anyhow::Result<()> {
        let config = store.launch_configuration(Path::new(&self.project_path))?;
        let gate = self.sandbox_login_gate_with(
            &config,
            None,
            None,
            &[],
            self.trusted_before_start_env(&config, RESTART_RESOLUTION_MARGIN),
        );
        self.admission_result(gate)
    }

    /// The restart's early resolution, before any lock is taken: like the admission, but a
    /// resolution that would expire within the restart's safety margin counts as unresolved.
    /// `reconcile` reloads the row from `store` first; a caller that has applied the restart's
    /// settings to a row it reconciled itself passes `false`, so the reload cannot undo them.
    pub fn resolve_before_start_for_restart(
        &mut self,
        store: &dyn SessionStore,
        reconcile: bool,
    ) -> anyhow::Result<()> {
        let config = store.launch_configuration(Path::new(&self.project_path))?;
        self.resolve_before_start_if_refused(
            reconcile.then_some(store),
            &config,
            None,
            &[],
            RESTART_RESOLUTION_MARGIN,
            &mut Self::mint_before_start_env,
        )
        .map(|_| ())
    }

    /// The refusal a gate decision stands for, as the admission reports it.
    fn admission_result(
        &self,
        gate: Option<(container_config::LoginGate, container_config::LoginTarget)>,
    ) -> anyhow::Result<()> {
        match gate {
            Some((container_config::LoginGate::LoginRequired, target)) => {
                Err(self.login_required(&target).into())
            }
            Some((container_config::LoginGate::Unsupported, _)) => {
                Err(SandboxLoginUnsupported.into())
            }
            _ => Ok(()),
        }
    }

    /// The hook environment the gate may count as an auth route: the session's resolved
    /// resolution with at least `margin` of life left, or nothing. A cache an earlier come-up
    /// left on the row is not trusted, and a stale resolution found here is dropped. Never
    /// blocks: a resolution in flight counts as none yet.
    fn trusted_before_start_env(
        &self,
        config: &crate::session::LaunchConfig,
        margin: std::time::Duration,
    ) -> Vec<(String, String)> {
        let commands = &config.profile.host_hooks.before_start;
        if commands.is_empty() {
            return Vec::new();
        }
        let fingerprint = self.hook_fingerprint(config);
        let slot = resolution_slot(&self.id);
        let mut state = match slot.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Vec::new(),
        };
        drop_if_stale(&mut state, fingerprint);
        state
            .as_ref()
            .filter(|resolved| resolved.fresh_for(fingerprint, margin))
            .map(|resolved| resolved.env.clone())
            .unwrap_or_default()
    }

    /// Identity of what the `before_start` hook runs on: its commands and the environment
    /// [`mint_before_start_env`](Self::mint_before_start_env) gives it, taken from the same
    /// sources (`lifecycle_env_vars`, which reads the `origin` remote, and the session's host
    /// environment). Values are hashed, never kept. A resolution made for other inputs is not
    /// this launch's. Reads the remote, so callers compute it before taking the slot lock.
    fn hook_fingerprint(&self, config: &crate::session::LaunchConfig) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        config.profile.host_hooks.before_start.hash(&mut hasher);
        crate::session::config::repo_config::lifecycle_env_vars(self).hash(&mut hasher);
        if let Some(sandbox) = &self.sandbox_info {
            crate::session::environment::session_host_env_pairs(
                &config.profile.sandbox.environment,
                &config.sandbox().environment,
                sandbox,
            )
            .hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Whether a configured `host_hooks.before_start` hook has not run for this launch yet
    /// (or its resolution has less than `margin` left), so its environment could still
    /// change a refusal.
    fn before_start_hook_pending(
        &self,
        config: &crate::session::LaunchConfig,
        margin: std::time::Duration,
    ) -> bool {
        let commands = &config.profile.host_hooks.before_start;
        if self.sandbox_info.is_none() || commands.is_empty() {
            return false;
        }
        let fingerprint = self.hook_fingerprint(config);
        let slot = resolution_slot(&self.id);
        let mut state = match slot.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            // In flight: resolving waits for it and finds its result.
            Err(std::sync::TryLockError::WouldBlock) => return true,
        };
        drop_if_stale(&mut state, fingerprint);
        !state
            .as_ref()
            .is_some_and(|resolved| resolved.fresh_for(fingerprint, margin))
    }

    /// Runs `body` on the session's slot with its lock held, which is the resolution guard.
    /// The wait is bounded; a slot whose session was deleted meanwhile (its tombstone is set)
    /// is left for the session's next one.
    fn with_session_slot<R>(
        &mut self,
        body: impl FnOnce(&mut Self, &mut Option<ResolvedBeforeStart>, &Slot) -> Result<R>,
    ) -> Result<R> {
        let mut body = Some(body);
        for _ in 0..3 {
            let slot = resolution_slot(&self.id);
            let mut state = lock_slot(&slot)?;
            if slot.forgotten.load(std::sync::atomic::Ordering::SeqCst) {
                continue;
            }
            if let Some(body) = body.take() {
                return body(self, &mut state, &slot);
            }
        }
        Err(BeforeStartHookError::Busy.into())
    }

    /// Resolves the session's `before_start` environment into its slot and returns it. The
    /// slot's lock is held across the check and the hook run, so a caller that finds the slot
    /// resolved takes that result and runs nothing. One deadline bounds the whole run
    /// ([`BEFORE_START_HOOK_TIMEOUT`], or the caller's own); a timeout leaves the slot
    /// unresolved for a retry.
    fn resolve_before_start_in_slot(
        &mut self,
        config: &crate::session::LaunchConfig,
        margin: std::time::Duration,
        run_hook: &mut impl BeforeStartHook,
    ) -> Result<Vec<(String, String)>> {
        let commands = &config.profile.host_hooks.before_start;
        if commands.is_empty() {
            forget_before_start_resolution(&self.id);
            return Ok(Vec::new());
        }
        let fingerprint = self.hook_fingerprint(config);
        let resolved = self.with_session_slot(|this, state, slot| {
            drop_if_stale(state, fingerprint);
            if let Some(resolved) = state
                .as_ref()
                .filter(|resolved| resolved.fresh_for(fingerprint, margin))
            {
                let env = resolved.env.clone();
                if let Some(sandbox) = this.sandbox_info.as_mut() {
                    sandbox.before_start_env.clone_from(&env);
                }
                return Ok(env);
            }
            run_hook.run(this, config)?;
            let env = this
                .sandbox_info
                .as_ref()
                .map(|sandbox| sandbox.before_start_env.clone())
                .unwrap_or_default();
            // The session was deleted while the hook ran: its result is not kept.
            if !slot.forgotten.load(std::sync::atomic::Ordering::SeqCst) {
                if let Some(mut replaced) = state.take() {
                    scrub(&mut replaced.env);
                }
                *state = Some(ResolvedBeforeStart {
                    env: env.clone(),
                    at: std::time::Instant::now(),
                    fingerprint,
                });
            }
            Ok(env)
        });
        self.settled(run_hook, resolved)
    }

    /// Ends a use of the session's slot, whose guard the caller has released: lets `hook`
    /// take back what it gave up for the hook run, which re-validates the launch. A failure
    /// of that wins over `result`, as the launch it was meant for is no longer this one.
    fn settled<T>(&mut self, hook: &mut impl BeforeStartHook, result: Result<T>) -> Result<T> {
        hook.restore(self)?;
        result
    }

    /// Ages the session's resolution past its limit, for a test of the expiry.
    #[cfg(test)]
    fn expire_before_start_resolution(&self) {
        let slot = resolution_slot(&self.id);
        let mut state = slot
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(resolved) = state.as_mut() {
            resolved.at = std::time::Instant::now()
                .checked_sub(BEFORE_START_RESOLUTION_MAX_AGE * 2)
                .expect("an instant that far back");
        }
    }

    /// Whether the session's slot still holds a resolution, for a test.
    #[cfg(test)]
    fn holds_before_start_resolution(&self) -> bool {
        resolution_slot(&self.id)
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// The refusal for a launch gated on `target`, with the recovery that releases this
    /// launch ([`container_config::login_required_for`]).
    fn login_required(&self, target: &container_config::LoginTarget) -> SandboxLoginRequired {
        container_config::login_required_for(
            &self.effective_profile(),
            &self.tool,
            Some(self.command.as_str()).filter(|c| !c.is_empty()),
            target,
        )
    }

    /// What a login for this session's launch is: the refusal its sandbox launch would get
    /// from the gate, with the recovery that runs the same login. Resolves the file the
    /// gate waits on (the session's profile, tool and own command), whether or not it
    /// holds a login now; `None` when the tool declares no sandbox login.
    pub fn sandbox_login_request(&self) -> Option<SandboxLoginRequired> {
        let profile = self.effective_profile();
        let session_command = Some(self.command.as_str()).filter(|c| !c.is_empty());
        let target =
            container_config::login_target_with_command(&profile, &self.tool, session_command)?;
        Some(self.login_required(&target))
    }

    /// [`Self::ensure_sandbox_launchable_for`] for a launch without a request.
    pub fn ensure_sandbox_launchable(&mut self, store: &dyn SessionStore) -> anyhow::Result<()> {
        self.ensure_sandbox_launchable_for(
            store,
            (None, None),
            &[],
            &mut Self::mint_before_start_env,
        )
    }

    /// The gate decision for this launch with the target it is gated on; `None` when the
    /// session is not sandboxed or its agent has no sandbox login.
    #[cfg(any(test, debug_assertions))]
    fn sandbox_login_gate(
        &self,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
    ) -> Option<(container_config::LoginGate, container_config::LoginTarget)> {
        let config = self.test_launch_config();
        self.sandbox_login_gate_with(
            &config,
            None,
            launch_agent,
            request_env,
            self.trusted_before_start_env(&config, std::time::Duration::ZERO),
        )
    }

    /// [`Self::sandbox_login_gate`] on an explicit `before_start` environment: the one a
    /// come-up has just minted, which is not resolved in any slot.
    fn sandbox_login_gate_with(
        &self,
        config: &crate::session::LaunchConfig,
        repo_session: Option<&crate::session::config::SessionConfig>,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
        hook_env: Vec<(String, String)>,
    ) -> Option<(container_config::LoginGate, container_config::LoginTarget)> {
        if !self.is_sandboxed() {
            return None;
        }
        let profile = self.effective_profile();
        let mode = config.profile.sandbox.shared_credential;
        // The same resolution `aoe sandbox login` runs, with this session's command, so the
        // file the gate waits for is the one the login writes. The agent identity comes from
        // the profile's settings alone, as the container mount resolves the agent it mounts
        // (`build_container_config`): an agent only the repository's settings declare gets no
        // shared credential mount, so gating on its file would hold the session for a login
        // the sandbox never reads. Only the env route below follows the repository too,
        // because the launch reads profile and repository for its adapter's allowlist.
        let target = match repo_session {
            Some(_) => container_config::login_target_with_session(
                &config.profile.session,
                &self.tool,
                Some(&self.command),
            ),
            None => container_config::login_target_with_command(
                &profile,
                &self.tool,
                Some(&self.command),
            ),
        }?;
        let gate = container_config::login_gate(
            mode,
            containers::get_container_runtime().kind,
            target.login,
            &self.launch_auth(
                config,
                &profile,
                repo_session,
                launch_agent,
                request_env,
                hook_env,
            ),
            || {
                container_config::read_shared_credential(&target.credential).unwrap_or_else(|e| {
                tracing::warn!(target: "session.profile", session = %self.id, "Failed to read the shared credential: {e:#}");
                None
            })
            },
        );
        Some((gate, target))
    }

    /// The auth route this launch runs with: the sandbox environment for the session's own
    /// provider pick, or the one it switches to, which its container may not reflect yet.
    fn launch_auth(
        &self,
        launch_config: &crate::session::LaunchConfig,
        profile: &str,
        repo_session: Option<&crate::session::config::SessionConfig>,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
        hook_env: Vec<(String, String)>,
    ) -> LaunchAuth {
        let Some(sandbox) = self.sandbox_info.as_ref() else {
            return LaunchAuth::default();
        };
        // Only a resolved, fresh hook environment counts as an auth route: a cache an earlier
        // come-up left on the row says nothing about what the hook emits now.
        let sandbox = SandboxInfo {
            provider: self
                .switch_provider()
                .or(self.agent_provider.as_deref())
                .map(str::to_string),
            before_start_env: hook_env,
            ..sandbox.clone()
        };
        let structured = self.view == View::Structured;
        // A structured launch resolves profile and repository settings, so admission does too.
        let resolved;
        let session = match (structured, repo_session) {
            (false, _) => &launch_config.profile.session,
            (true, Some(session)) => session,
            (true, None) => {
                resolved = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                    profile,
                    std::path::Path::new(&self.project_path),
                )
                .session;
                &resolved
            }
        };
        // The agent the spawn runs: the admitted one, else the spawn's own pick.
        let structured_agent = structured.then(|| match launch_agent {
            Some(agent) => agent.to_string(),
            None => crate::acp::agent_registry::pick_acp_agent_name_with_default(
                &crate::acp::AgentRegistry::with_defaults(),
                session,
                launch_config.profile.acp.resolved_default_agent(),
                &self.tool,
                self.agent_name.as_deref(),
            ),
        });
        let structured_agent = structured_agent.as_deref();
        let tool_command = self.get_tool_command();
        let profile_session = &launch_config.profile.session;
        let providers = match structured_agent {
            Some(agent) => crate::plugin::agent_integration::launch_agent_providers(
                agent,
                None,
                session,
                crate::acp::agent_registry::granting_acp_agent_name(
                    &crate::acp::AgentRegistry::with_defaults(),
                    session,
                    launch_config.profile.acp.resolved_default_agent(),
                    profile_session,
                    &self.tool,
                    agent,
                )
                .as_deref(),
                profile_session,
            ),
            None => crate::plugin::agent_integration::launch_agent_providers(
                &self.tool,
                Some(&tool_command),
                session,
                Some(&self.tool),
                profile_session,
            ),
        };
        let mut env = crate::session::environment::collect_environment(
            launch_config.sandbox(),
            &sandbox,
            &providers,
        );
        // A structured launch also forwards the request's `provider_env` and the adapter's
        // allowlisted host variables (an API key or token the daemon has set), after the
        // sandbox environment has claimed its own; the launch's own resolution decides which
        // of them cross, so this sees what the launch will run with.
        if let Some(agent) = structured_agent {
            env = crate::acp::launch_env::effective_launch_env(agent, session, &env, request_env);
        }
        LaunchAuth::from_env(&env)
    }

    fn ensure_container_hook_mount_source(&self) {
        if let Err(error) = crate::hooks::ensure_instance_dir_path(&self.id) {
            tracing::warn!(
                target: "session.profile",
                "Failed to prepare hook directory before container launch: {error:#}"
            );
        }
    }

    /// Pin [`SandboxInfo::container_workdir`] to a live container's own
    /// `Config.WorkingDir`, which is what its mounts were built for. Covers a
    /// session that predates the field and one whose pin names a path the
    /// container never mounted (#4806), and keeps a later host-side
    /// git-linkage break from drifting [`Self::container_workdir`] (#2414).
    /// A runtime that can't report it leaves the pin. Not persisted here;
    /// the next start reconciles again.
    fn reconcile_container_workdir(&mut self, container: &containers::DockerContainer) {
        self.adopt_container_workdir(container.working_dir());
    }

    pub(super) fn adopt_container_workdir(&mut self, live: Option<String>) {
        if let (Some(workdir), Some(sandbox)) = (live, self.sandbox_info.as_mut()) {
            sandbox.container_workdir = Some(workdir);
        }
    }

    /// Adopts the workdir of this session's live container without persisting it.
    pub fn adopt_live_container_workdir(&mut self) {
        self.reconcile_container_workdir(&containers::DockerContainer::from_session_id(&self.id));
    }

    /// Get the container working directory for this instance.
    /// The working directory a `docker exec` into this session's sandbox must
    /// chdir to. Pinned to what the container was actually created with
    /// ([`SandboxInfo::container_workdir`]): set at create time from
    /// `ContainerConfig::working_dir` and backfilled from a live container for
    /// sessions that predate the field.
    ///
    /// Recomputing it live from `compute_volume_paths` is unsafe, which is what
    /// #2414 hit: that helper resolves the worktree's git linkage, and once the
    /// container is up that linkage can break on the host (e.g. the worktree's
    /// admin entry under `<main>/.git/worktrees/<name>` is pruned). When it
    /// can't resolve, `compute_volume_paths` silently collapses to
    /// `/workspace/<basename>` (a path the container never mounted), and the
    /// exec dies with `chdir to cwd ("/workspace/<name>") ... no such file or
    /// directory`. A recorded `WorkspaceInfo` is a third source: it replays the
    /// repos the workspace was created with instead of rediscovering the git
    /// linkage, so it cannot collapse that way either. The live computation
    /// survives only as a fallback for a session with neither a pin nor a
    /// recorded workspace, where there is nothing to replay.
    pub fn container_workdir(&self) -> String {
        container_config::container_workdir_for(
            &self.project_path,
            self.sandbox_info
                .as_ref()
                .and_then(|info| info.container_workdir.as_deref()),
            self.workspace_info.as_ref(),
        )
    }

    /// Warn once per preparation, not per rebuild.
    fn warn_legacy_agent_config_mounts(&self, config: &crate::session::Config) {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let Some(directory) = config.session.agent_config_dir_for(&self.tool, &home) else {
            return;
        };
        if let Some(entry) = config.sandbox.extra_volumes.iter().find(|entry| {
            entry
                .split_once(':')
                .is_some_and(|(source, _)| Path::new(source).starts_with(&directory))
        }) {
            tracing::warn!(
                target: "session.profile",
                agent = %self.tool,
                agent_config_dir = %directory.display(),
                extra_volume = %entry,
                "sandbox.extra_volumes includes a source in the declared agent_config_dir tree; \
                 manual agent-config mounts may bypass per-session isolation and staged folder trust. \
                 Remove manual agent-config mounts and, inside the sandbox, preserve AoE-provided config-dir variables"
            );
        }
    }

    pub(super) fn build_container_config(
        &self,
        config: &crate::session::LaunchConfig,
    ) -> Result<crate::containers::ContainerConfig> {
        self.build_container_config_with(config, container_config::CredentialFold::Freshest)
    }

    #[cfg(test)]
    pub(super) fn build_container_config_for_test(
        &self,
    ) -> Result<crate::containers::ContainerConfig> {
        let config = crate::session::storage::local_launch_configuration(
            &self.effective_profile(),
            self.repo_config_path(),
        );
        self.build_container_config(&config)
    }

    fn admitted_agent(&self) -> Option<&str> {
        self.launch_admission
            .as_ref()
            .and_then(|a| a.agent.as_deref())
    }

    /// The providers every plan of this session's launch applies (container, exec
    /// environment, ACP spawn), under this row's profile and repository settings. A
    /// Structured session takes the grant of the agent it runs, the admitted one else the one
    /// a spawn picks, and keeps an empty grant empty; any other view takes the tool's own.
    pub(super) fn launch_providers(
        &self,
        profile: &crate::session::Config,
    ) -> Vec<aoe_plugin_api::agent_integration::AgentProvider> {
        let merged = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &self.effective_profile(),
            self.repo_config_path(),
        );
        if self.view != View::Structured {
            return crate::plugin::agent_integration::launch_agent_providers(
                &self.tool,
                Some(&self.get_tool_command()),
                &merged.session,
                Some(&self.tool),
                &profile.session,
            );
        }
        let registry = crate::acp::AgentRegistry::with_defaults();
        let agent = match self.admitted_agent() {
            Some(admitted) => admitted.to_string(),
            None => crate::acp::agent_registry::pick_acp_agent_name_with_default(
                &registry,
                &merged.session,
                merged.acp.resolved_default_agent(),
                &self.tool,
                self.agent_name.as_deref(),
            ),
        };
        crate::plugin::agent_integration::acp_launch_providers(
            &registry,
            &agent,
            &self.tool,
            &merged,
            &profile.session,
        )
    }

    fn switch_provider(&self) -> Option<&str> {
        self.launch_admission.as_ref()?.provider.as_deref()
    }

    /// Plans the container for the provider of an admitted switch. Again after each reload of
    /// the row, which still names the old one.
    pub fn apply_switch_provider(&mut self) {
        let planned = self.switch_provider().map(str::to_string);
        if let (Some(provider), Some(sandbox)) = (planned, &mut self.sandbox_info) {
            sandbox.provider = Some(provider);
        }
    }

    /// Forgets an admission for a switch to `target` that the row never adopted, so a container
    /// built later follows the stored agent again. Another launch's admission is kept.
    pub fn forget_switch_admission(&mut self, target: &str) {
        if self.admitted_agent() == Some(target) && self.agent_name.as_deref() != Some(target) {
            self.launch_admission = None;
        }
    }

    /// [`Self::build_container_config`] with `fold` deciding what the build
    /// may put in the credential file the agent's sandboxes share.
    fn build_container_config_with(
        &self,
        config: &crate::session::LaunchConfig,
        fold: container_config::CredentialFold,
    ) -> Result<crate::containers::ContainerConfig> {
        self.ensure_container_hook_mount_source();

        let sandbox = self
            .sandbox_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("sandbox_info missing for sandboxed session"))?;
        let selected_agent = if config.profile.session.merge_hooks_into_selected_agent {
            self.resolved_agent_in(&config.profile.session)
                .and_then(|a| a.sidecar_hooks.as_ref())
                .and_then(|s| s.selected_agent_hooks.as_ref())
                .and_then(|sel| {
                    crate::agents::parse_selected_agent(&self.selected_agent_args(), sel.flag)
                })
        } else {
            None
        };

        let providers = self.launch_providers(&config.profile);
        container_config::build_container_config(
            &self.project_path,
            sandbox,
            container_config::ContainerAgentSelection::new(
                &self.tool,
                Some(&self.get_tool_command()),
            )
            .with_providers(&providers)
            .with_selected_agent(selected_agent.as_deref())
            .with_credential_fold(fold),
            container_config::SandboxYolo {
                enabled: self.is_yolo_mode(),
            },
            &self.id,
            self.workspace_info.as_ref(),
            config,
        )
    }

    /// ACP opens the project directory, so a workspace mount that `extra_volumes`
    /// points elsewhere can never match, and recreating with the same configuration
    /// fails the same way. Checked before any container is touched, from the mounts of
    /// a running container (always reused), or else the config a create or replacement
    /// would use (`replacing`, another agent's tool, a changed store generation, or a
    /// pending store move on a stopped container), by path: an override whose source is
    /// absent or unreadable still counts. An unknown mount (a legacy or unlabeled
    /// container) is not a conflict. A stopped container nothing here replaces depends
    /// on the built config (shared credentials), so
    /// [`Self::ensure_container_with_hook_in`] checks it where it reuses, removes or
    /// creates, so a refusal changes nothing.
    pub fn ensure_workspace_mount_is_project(
        &self,
        store: &dyn SessionStore,
        replacing: bool,
    ) -> Result<()> {
        let launch_config = store.launch_configuration(self.repo_config_path())?;
        let sandbox = self
            .sandbox_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("sandbox_info missing for sandboxed session"))?;
        let container = DockerContainer::new(
            &self.id,
            &sandbox.image,
            launch_config.global.sandbox.container_runtime.into(),
        );
        let exists = container.exists()?;
        // A replacement discards the old container, so its planned mount decides.
        let replaced = replacing
            || (exists
                && ((self.sandbox_store_move_pending() && !container.is_running()?)
                    || container.agent_tool_matches(&self.container_agent_identity()?)?
                        == Some(false)
                    || (!container.is_running()?
                        && container.sandbox_store_generation_matches()? == Some(false))));
        // A stopped container nothing above replaces may still be replaced for its
        // shared credential, so the launch checks its mounts where it decides.
        if exists && !replaced && !container.is_running()? {
            return Ok(());
        }
        let inspected = if exists && !replaced {
            container.inspect()?
        } else {
            None
        };
        match inspected {
            Some(inspected) => {
                self.ensure_inspected_workspace_is_project(&container, &inspected, None)
            }
            None => self.ensure_planned_mount_is_project(&launch_config),
        }
    }

    /// Where the workspace would be mounted by a create. Prepares nothing.
    fn planned_workspace_source(
        &self,
        launch_config: &crate::session::LaunchConfig,
    ) -> Result<Option<std::path::PathBuf>> {
        let (volumes, working_dir) = container_config::planned_workspace_mounts(
            &self.project_path,
            self.workspace_info.as_ref(),
            &launch_config.sandbox().extra_volumes,
        )?;
        Ok(Self::workspace_mount_source(&volumes, &working_dir))
    }

    fn ensure_planned_mount_is_project(
        &self,
        launch_config: &crate::session::LaunchConfig,
    ) -> Result<()> {
        self.ensure_mount_source_is_project(self.planned_workspace_source(launch_config)?)
    }

    /// A reused container keeps its own mounts, so those are what must be the project.
    fn ensure_container_mounts_project(&self, container: &DockerContainer) -> Result<()> {
        if let Some(inspected) = container.inspect()? {
            self.ensure_inspected_workspace_is_project(container, &inspected, None)?;
        }
        Ok(())
    }

    fn ensure_inspected_workspace_is_project(
        &self,
        container: &DockerContainer,
        inspected: &containers::InspectedContainer,
        returned: Option<(
            &containers::RuntimeExecutionSnapshot,
            Option<&containers::PodmanStore>,
        )>,
    ) -> Result<()> {
        let mounted = if let Some((route, _)) = returned {
            let fallback;
            let workdir = if let Some(workdir) = inspected.working_dir.as_deref() {
                workdir
            } else {
                fallback = route
                    .slot_workdir(&inspected.id)
                    .unwrap_or_else(|| self.container_workdir());
                &fallback
            };
            Self::workspace_mount_source(&inspected.bind_mounts, workdir)
        } else {
            self.inspected_workspace_source(container, inspected)
        };
        let Some(mounted) = mounted else {
            return Ok(());
        };
        let project = Path::new(&self.project_path);
        if Self::same_workspace_source(&mounted, project) {
            return Ok(());
        }
        // Recreate already established custody. Ordinary Start only needs this extra route
        // check when an actual mount mismatch could trap a retained guest.
        let recovery = |here: &containers::RuntimeExecutionSnapshot,
                        store: Option<&containers::PodmanStore>| {
            let place = match store {
                Some(store) => format!("{} with storage in {}", here.place(), store.graph_root),
                None => here.place(),
            };
            DockerError::ContainerKept(format!(
                "AoE kept the returned sandbox container {} (ID {}) on {place}. Its workspace \
                 is mounted from {} instead of {}. Back up files saved outside its mounted \
                 folders, then use the runtime's own commands on that same engine and store \
                 to stop and remove that exact container, and start the session again. Removing \
                 it deletes those files",
                container.name,
                inspected.id,
                mounted.display(),
                project.display(),
            ))
        };
        if let Some((here, store)) = returned {
            return Err(recovery(here, store).into());
        }
        let candidates = || {
            self.left_sandbox_pins
                .iter()
                .filter(|left| left.container_id == inspected.id)
        };
        if candidates().next().is_some() {
            if let Ok(here) = observe_sandbox_runtime() {
                let store = here.podman_store();
                if candidates().any(|left| pin_matches_runtime(left, &here, store.as_ref())) {
                    return Err(recovery(&here, store.as_ref()).into());
                }
            }
        }
        Err(Self::workspace_mount_mismatch(project, &mounted))
    }

    /// Where an existing container mounts the workspace, at the workdir it runs with.
    fn inspected_workspace_source(
        &self,
        container: &DockerContainer,
        inspected: &containers::InspectedContainer,
    ) -> Option<std::path::PathBuf> {
        if let Some(workdir) = inspected.working_dir.as_deref() {
            return Self::workspace_mount_source(&inspected.bind_mounts, workdir);
        }
        let workdir = container
            .working_dir()
            .unwrap_or_else(|| self.container_workdir());
        Self::workspace_mount_source(&inspected.bind_mounts, &workdir)
    }

    /// [`Self::ensure_workspace_mount_is_project`] for a config already built.
    fn ensure_config_mounts_project(
        &self,
        config: &crate::containers::ContainerConfig,
    ) -> Result<()> {
        self.ensure_mount_source_is_project(Self::workspace_mount_source(
            &config.volumes,
            &config.working_dir,
        ))
    }

    fn ensure_mount_source_is_project(&self, mounted: Option<std::path::PathBuf>) -> Result<()> {
        let Some(mounted) = mounted else {
            return Ok(());
        };
        let project = Path::new(&self.project_path);
        if !Self::same_workspace_source(&mounted, project) {
            return Err(Self::workspace_mount_mismatch(project, &mounted));
        }
        Ok(())
    }

    fn workspace_mount_mismatch(project: &Path, mounted: &Path) -> anyhow::Error {
        anyhow::anyhow!(
            "the workspace {} is mounted from {} instead (check `extra_volumes`); \
             correct it first, since recreating the container with the same mount fails the same way",
            project.display(),
            mounted.display(),
        )
    }

    fn same_workspace_source(mounted: &Path, project: &Path) -> bool {
        let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        resolved(mounted) == resolved(project)
    }

    fn container_transition_lock(&self) -> Result<Option<crate::session::storage::StorageFlock>> {
        if self.sandbox_store_generation >= container_config::CURRENT_SANDBOX_STORE_GENERATION {
            return Ok(None);
        }
        crate::session::acquire_storage_shared_flock(
            &crate::session::get_app_dir()?,
            crate::migrations::v027_isolate_sandbox_stores::LOCK,
        )
        .map(Some)
    }

    /// Mint host-only hooks on come-up, or backfill an existing container once, into
    /// `sandbox_info.before_start_env`, from where
    /// [`crate::session::environment::collect_environment`] injects them into the
    /// container environment on every surface (docker run, the tmux `docker
    /// exec` launch, and the structured-view worker).
    ///
    /// `force` is a container come-up (create or restart): it consumes the resolution the
    /// admission left in the session's slot, or mints and gates again (see the module doc).
    /// Without it the container is already running and the slot is not consumed (see
    /// [`Self::backfill_before_start_env`]). A hook failure is propagated, so the container
    /// does not come up without the values the agent depends on. Hooks are resolved from
    /// profile/global config only, never from the repo.
    fn ensure_before_start_env(
        &mut self,
        force: bool,
        config: &crate::session::LaunchConfig,
        run_hook: &mut impl BeforeStartHook,
    ) -> Result<()> {
        if self.sandbox_info.is_none() {
            return Ok(());
        }
        let commands = &config.profile.host_hooks.before_start;
        if commands.is_empty() {
            forget_before_start_resolution(&self.id);
            return self.mint_before_start_env(config);
        }
        if !force {
            return self.backfill_before_start_env(config, run_hook);
        }
        // Already resolved for this launch, ahead of its destructive steps.
        if std::mem::take(&mut self.before_start_minted_for_launch) {
            return Ok(());
        }
        self.come_up_before_start_env(config, run_hook)
    }

    /// The values of an already-running container's row. A fresh resolution replaces what
    /// the row holds (the admission admitted the launch on it; the slot is not consumed, no
    /// container comes up). Without one, a row that has values keeps them, and one that has
    /// none runs the hooks once.
    fn backfill_before_start_env(
        &mut self,
        config: &crate::session::LaunchConfig,
        run_hook: &mut impl BeforeStartHook,
    ) -> Result<()> {
        let fingerprint = self.hook_fingerprint(config);
        if self
            .sandbox_info
            .as_ref()
            .is_some_and(|s| !s.before_start_env.is_empty())
        {
            // Never waits on a hook run in flight: the row already has values to attach with.
            let slot = resolution_slot(&self.id);
            let state = match slot.state.try_lock() {
                Ok(state) => state,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
            };
            if let (Some(resolved), Some(sandbox)) = (
                state
                    .as_ref()
                    .filter(|r| r.fresh_for(fingerprint, std::time::Duration::ZERO)),
                self.sandbox_info.as_mut(),
            ) {
                sandbox.before_start_env.clone_from(&resolved.env);
            }
            return Ok(());
        }
        let backfilled = self.with_session_slot(|this, state, _| {
            drop_if_stale(state, fingerprint);
            if let Some(resolved) = state
                .as_ref()
                .filter(|r| r.fresh_for(fingerprint, std::time::Duration::ZERO))
            {
                if let Some(sandbox) = this.sandbox_info.as_mut() {
                    sandbox.before_start_env.clone_from(&resolved.env);
                }
                return Ok(());
            }
            run_hook.run(this, config)
        });
        self.settled(run_hook, backfilled)
    }

    /// The come-up's values: the consumed resolution or a mint, gated again either way, since
    /// a resolution a pre-flight left may postdate the admission.
    fn come_up_before_start_env(
        &mut self,
        config: &crate::session::LaunchConfig,
        run_hook: &mut impl BeforeStartHook,
    ) -> Result<()> {
        let fingerprint = self.hook_fingerprint(config);
        let come_up = self.with_session_slot(|this, state, _| {
            match state.take() {
                Some(mut resolved)
                    if resolved.fresh_for(fingerprint, std::time::Duration::ZERO) =>
                {
                    if let Some(sandbox) = this.sandbox_info.as_mut() {
                        sandbox.before_start_env.clone_from(&resolved.env);
                    }
                    scrub(&mut resolved.env);
                }
                stale => {
                    if let Some(mut stale) = stale {
                        scrub(&mut stale.env);
                    }
                    run_hook.run(this, config)?;
                }
            }
            let env = this
                .sandbox_info
                .as_ref()
                .map(|sandbox| sandbox.before_start_env.clone())
                .unwrap_or_default();
            this.gate_before_start_env(config, env)
        });
        self.settled(run_hook, come_up)
    }

    /// The admission's gate on `env`, with the agent and request environment the launch was
    /// admitted with; a launch without an admission is not gated.
    fn gate_before_start_env(
        &self,
        config: &crate::session::LaunchConfig,
        env: Vec<(String, String)>,
    ) -> Result<()> {
        let Some(admission) = self.launch_admission.as_ref() else {
            return Ok(());
        };
        let gate = self.sandbox_login_gate_with(
            config,
            None,
            admission.agent.as_deref(),
            &admission.request_env,
            env,
        );
        self.admission_result(gate)
    }

    /// Runs the configured `before_start` hooks now, all commands under one deadline
    /// (`BEFORE_START_HOOK_TIMEOUT` or the caller's own, the time left for each command),
    /// and caches their environment (clearing it when none is configured). The one mint
    /// behind both the container come-up and the admission's resolution; a failure leaves
    /// the cache as it was and is a [`BeforeStartHookError`]: its words never carry the
    /// command or the hook's output.
    pub fn mint_before_start_env(&mut self, config: &crate::session::LaunchConfig) -> Result<()> {
        if self.sandbox_info.is_none() {
            return Ok(());
        }
        let commands = &config.profile.host_hooks.before_start;
        if commands.is_empty() {
            if let Some(sb) = self.sandbox_info.as_mut() {
                sb.before_start_env.clear();
            }
            return Ok(());
        }
        let hook_env = crate::session::config::repo_config::lifecycle_env_vars(self);
        let project_path = PathBuf::from(&self.project_path);
        // Repository-contributed values must not enter the host hook environment.
        let session_env = self
            .sandbox_info
            .as_ref()
            .map(|sb| {
                crate::session::environment::session_host_env_pairs(
                    &config.profile.sandbox.environment,
                    &config.sandbox().environment,
                    sb,
                )
            })
            .unwrap_or_default();
        let deadline = std::time::Instant::now() + before_start_hook_timeout();
        let mut minted: Vec<(String, String)> = Vec::new();
        for command in commands {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(self
                    .log_before_start_failure(BeforeStartHookError::TimedOut, None)
                    .into());
            }
            let _bounded = crate::session::HookTimeoutScope::new(remaining);
            let pairs = crate::session::config::repo_config::run_before_start_hooks(
                std::slice::from_ref(command),
                &project_path,
                &hook_env,
                &session_env,
            )
            .map_err(|error| self.classify_before_start_failure(&error))?;
            for (key, value) in pairs {
                minted.retain(|(existing, _)| existing != &key);
                minted.push((key, value));
            }
        }
        if let Some(sb) = self.sandbox_info.as_mut() {
            sb.before_start_env = minted;
        }
        Ok(())
    }

    /// The host environment the agent process will actually see: the static
    /// profile `environment` list with every `before_session`-minted key
    /// dropped, then the minted pairs appended. This is the same precedence
    /// `build_launch_command` applies to the pane, so anything that has to
    /// agree with the launched agent about a variable's value must read it
    /// here rather than from `profile_host_environment` alone.
    ///
    /// Minted pairs are `#[serde(skip)]` runtime state, so outside a launch
    /// (a poller repair, a daemon-side read of a stored row) this degrades to
    /// the profile list. That is the best available answer: the minted values
    /// are deliberately not persisted because they may be short-lived secrets.
    pub(crate) fn resolved_host_environment(&self) -> Vec<String> {
        self.resolved_host_environment_from(self.profile_host_environment())
    }

    /// The client-safe class of a failed hook run; the server logs it with the exit status or
    /// the timeout, never the command or the hook's output.
    fn classify_before_start_failure(&self, error: &anyhow::Error) -> BeforeStartHookError {
        use crate::session::config::repo_config::{HookExit, HookTimeout};
        let timeout = error.chain().find_map(|c| c.downcast_ref::<HookTimeout>());
        let exit = error.chain().find_map(|c| c.downcast_ref::<HookExit>());
        let class = if timeout.is_some() {
            BeforeStartHookError::TimedOut
        } else if exit.is_some() {
            BeforeStartHookError::Failed
        } else {
            BeforeStartHookError::NotStarted
        };
        self.log_before_start_failure(class, exit.and_then(|e| e.code))
    }

    fn log_before_start_failure(
        &self,
        class: BeforeStartHookError,
        exit_status: Option<i32>,
    ) -> BeforeStartHookError {
        tracing::warn!(
            target: "session.profile",
            session = %self.id,
            class = ?class,
            exit_status = ?exit_status,
            "host before_start hook produced no environment"
        );
        class
    }

    /// Mint the `host_hooks.before_session` environment for a host
    /// (non-sandboxed) session launch.
    ///
    /// Host launches mint fresh values; sandboxed launches use before_start instead.
    pub(super) fn mint_host_session_env(
        &mut self,
        config: &crate::session::config::Config,
    ) -> Result<()> {
        self.pending_host_env.clear();
        if self.is_sandboxed() {
            return Ok(());
        }
        let commands = &config.host_hooks.before_session;
        if commands.is_empty() {
            return Ok(());
        }
        let hook_env = crate::session::config::repo_config::lifecycle_env_vars(self);
        self.pending_host_env = crate::session::config::repo_config::run_before_session_hooks(
            commands,
            Path::new(&self.project_path),
            &hook_env,
            &[],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::SharedCredentialMode;

    #[cfg(unix)]
    #[test]
    fn each_departure_from_an_endpoint_counts() {
        let dir = tempfile::tempdir().unwrap();
        let mut instance = Instance::new("t", "/tmp/p");
        // (endpoint and container of the start, departures so far)
        for (at, count) in [("a", 0), ("a", 0), ("b", 1), ("b", 1), ("a", 2), ("b", 3)] {
            let (mut pin, _) =
                crate::session::test_support::fake_sandbox_pin(dir.path(), at, 0, "");
            pin.runtime.endpoint = format!("fake://{at}");
            instance.record_sandbox_pin(Some(pin));
            assert_eq!(instance.left_container_count, count, "{at}");
        }
    }

    /// `local://podman` names no store, so only the saved one can give up a left container.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_left_container_stays_until_its_own_podman_store_answers() {
        use std::os::unix::fs::PermissionsExt as _;
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Podman
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        // `current` picks the store, as an edited storage.conf would. A file is a container:
        // its name, holding its ID.
        let script = format!(
            "#!/bin/sh\ncd '{}'\nstore=$(cat current)\n\
             [ \"$1\" != --remote=false ] || shift\n\
             if [ \"$1\" = --root ]; then store=$2; shift 6; fi\n\
             for target do :; done\ncase \"$*\" in \
             *ServiceIsRemote*) echo false;; *GraphRoot*) [ ! -e mute ] && \
             printf '%s\\nrun\\noverlay\\n{{}}\\n' $store;; ps*) ls $store;; *agent-tool*) ;; \
             *) cat $store/$target 2>/dev/null || {{ echo 'no such container' >&2; exit 1; }};; \
             esac\n",
            root.path().display()
        );
        let podman = root.path().join("podman");
        std::fs::write(&podman, script).unwrap();
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::path_prepended(root.path())
            .and_unset(&["CONTAINERS_STORAGE_CONF"]);

        let mut row = sandboxed_instance("claude");
        let container = DockerContainer::from_session_id(&row.id);
        let runtime = crate::containers::RuntimeExecutionSnapshot::capture(
            &crate::containers::get_container_runtime(),
        )
        .unwrap();
        let pin = |store: &str, id: &str| crate::session::SandboxPin {
            runtime: runtime.clone(),
            container_id: id.into(),
            store: Some(crate::containers::PodmanStore {
                graph_root: store.into(),
                run_root: "run".into(),
                driver: "overlay".into(),
                options: Vec::new(),
            }),
            parked_for_warning: Vec::new(),
        };
        for (store, id) in [("a", "guest-a"), ("b", "guest-b")] {
            std::fs::create_dir(root.path().join(store)).unwrap();
            std::fs::write(root.path().join(store).join(&container.name), id).unwrap();
        }
        // Left while the session ran elsewhere, and now back on a local Podman.
        row.sandbox_pin = Some(pin("b", "guest-b"));
        row.left_sandbox_pins = vec![pin("a", "guest-a")];

        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        std::fs::write(root.path().join("current"), "b").unwrap();
        row.forget_left_container_here(&storage, &container, LeftContainerCheck::Start)
            .unwrap();
        assert_eq!(row.left_sandbox_pins, [pin("a", "guest-a")]);
        // None means no local store can be pinned, so Recreate must refuse even when the
        // unbound probe sees a different guest.
        for (current, mute, result) in [
            ("b", false, Some(false)),
            ("b", true, None),
            ("a", true, None),
            ("a", false, Some(true)),
        ] {
            std::fs::write(root.path().join("current"), current).unwrap();
            let _ = std::fs::remove_file(root.path().join("mute"));
            if mute {
                std::fs::write(root.path().join("mute"), "").unwrap();
            }
            let case = format!("{current} mute={mute}");
            let checked = row.observe_recreate_slots();
            if let Some(spares) = result {
                assert_eq!(checked.unwrap().spared, spares, "{case}");
            } else {
                assert!(
                    checked
                        .unwrap_err()
                        .to_string()
                        .contains("could not verify"),
                    "{case}"
                );
            }
            assert_eq!(row.left_sandbox_pins, [pin("a", "guest-a")], "{case}");
        }

        // Actual successful reuse, not Recreate alone, retires the left guest's protection.
        row.record_sandbox_pin(Some(pin("a", "guest-a")));
        assert_eq!(row.left_sandbox_pins, [pin("b", "guest-b")]);
        // A start in another store leaves the container behind, and says where.
        row.record_sandbox_pin(Some(pin("b", "guest-b")));
        assert_eq!(row.left_sandbox_pins, [pin("a", "guest-a")]);
        let warning = row.left_container_warning().unwrap();
        assert!(
            warning.contains("storage in a (container ID guest-a)"),
            "{warning}"
        );
        // One with no saved store is not said to be built elsewhere.
        row.left_sandbox_pins[0].store = None;
        let warning = row.left_container_warning().unwrap();
        assert!(!warning.contains("built on"), "{warning}");

        // The same textual ID can belong to another store. Absence in a must not retire b.
        std::fs::write(root.path().join("current"), "a").unwrap();
        let other_store = pin("b", "same-id");
        row.left_sandbox_pins = vec![pin("a", "same-id"), other_store.clone()];
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        std::fs::remove_file(root.path().join("a").join(&container.name)).unwrap();
        let observed = row.observe_recreate_slots().unwrap();
        row.discard_recreate_slots(&storage, &observed).unwrap();
        assert_eq!(
            row.left_sandbox_pins.as_slice(),
            std::slice::from_ref(&other_store)
        );
        assert_eq!(storage.load().unwrap()[0].left_sandbox_pins, [other_store]);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn absence_on_one_apple_route_does_not_retire_the_same_name_on_another() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (_path, _containers) =
            crate::session::test_support::container_files_runtime(root.path(), ":");
        let mut row = sandboxed_instance("claude");
        let container = DockerContainer::from_session_id(&row.id);
        let (mut absent, _) =
            crate::session::test_support::fake_sandbox_pin(root.path(), &container.name, 0, "");
        absent.runtime =
            containers::RuntimeExecutionSnapshot::capture(&containers::get_container_runtime())
                .unwrap();
        let mut other_route = absent.clone();
        other_route.runtime.program = root.path().join("other-route/container");
        row.left_sandbox_pins = vec![absent, other_route.clone()];
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let observed = row.observe_recreate_slots().unwrap();
        row.discard_recreate_slots(&storage, &observed).unwrap();
        assert_eq!(
            row.left_sandbox_pins.as_slice(),
            std::slice::from_ref(&other_route)
        );
        assert_eq!(storage.load().unwrap()[0].left_sandbox_pins, [other_route]);
    }

    #[test]
    #[serial_test::serial]
    fn an_apple_name_on_another_recorded_route_is_not_reuse() {
        let _app = crate::session::test_support::isolate_app_dir();
        let root = tempfile::tempdir().unwrap();
        let (mut returned, _) =
            crate::session::test_support::fake_sandbox_pin(root.path(), "same-name", 0, "");
        returned.runtime.kind = crate::session::ContainerRuntimeName::AppleContainer;
        returned.runtime.endpoint = "local://container".into();
        let mut current = returned.clone();
        current.runtime.program = root.path().join("another-container-runtime");
        let mut row = sandboxed_instance("claude");
        row.left_sandbox_pins = vec![returned.clone()];
        row.record_sandbox_pin(Some(current));
        assert_eq!(row.left_sandbox_pins, [returned]);
    }

    #[test]
    #[serial_test::serial]
    fn a_reload_keeps_the_admitted_agent_for_the_container_providers() {
        let _app = crate::session::test_support::isolate_app_dir();
        let mut stored = sandboxed_instance("claude");
        stored.view = View::Structured;
        let mut profile = crate::session::Config::default();
        let detect_as = &mut profile.session.agent_detect_as;
        detect_as.insert("work-claude".into(), "claude".into());
        crate::session::config::update_config(|c| c.session = profile.session.clone()).unwrap();
        let granted = |inst: &Instance| {
            let providers = inst.launch_providers(&profile);
            providers.iter().any(|p| !p.forward.is_empty())
        };
        // Without a stored agent, the one a spawn picks: here the base it inherits. A tool
        // the profile serves with no ACP agent gets no grant, not the default agent's.
        stored.tool = "work-claude".to_string();
        assert!(granted(&stored));
        stored.tool = "work-other".to_string();
        assert!(!granted(&stored));
        stored.agent_name = Some("codex".to_string());
        assert!(!granted(&stored));
        let mut switching = stored.clone();
        switching.launch_admission = Some(LaunchAdmission {
            agent: Some("claude".to_string()),
            provider: None,
            request_env: Vec::new(),
        });
        // A reload replaces the row with the stored one, still naming the outgoing agent.
        stored.inherit_runtime(switching, true);
        assert_eq!(stored.agent_name.as_deref(), Some("codex"));
        assert!(granted(&stored));
        // #7726: a failed switch gives the container back to the stored agent.
        stored.forget_switch_admission("claude");
        assert!(!granted(&stored));
    }

    /// #7723: a switch's container gets the providers of the agent it was admitted for.
    #[test]
    #[serial_test::serial]
    fn a_switch_builds_its_container_for_the_target_agents_provider() {
        const ADC: &str = ".config/gcloud/application_default_credentials.json";
        let app = crate::session::test_support::isolate_app_dir();
        std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
        let home = dirs::home_dir().unwrap();
        std::fs::create_dir_all(home.join(".config/gcloud")).unwrap();
        std::fs::write(home.join(ADC), "{}").unwrap();
        let project = app.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        for (stored, target, mounted) in [("codex", "claude", true), ("claude", "codex", false)] {
            let mut inst = sandboxed_instance("claude");
            inst.project_path = project.to_string_lossy().into_owned();
            inst.view = View::Structured;
            inst.agent_name = Some(stored.to_string());
            inst.sandbox_info.as_mut().unwrap().provider = Some("vertex".to_string());
            inst.launch_admission = Some(LaunchAdmission {
                agent: Some(target.to_string()),
                provider: None,
                request_env: Vec::new(),
            });
            let config = inst.build_container_config_for_test().unwrap();
            let adc = format!("{}/{ADC}", container_config::CONTAINER_HOME);
            let mount = config.volumes.iter().any(|v| v.container_path == adc);
            assert_eq!(mount, mounted, "{stored} -> {target}");
            // A launch of the outgoing agent refuses the container built for the target.
            inst.forget_switch_admission(target);
            let outgoing = inst.build_container_config_for_test().unwrap();
            assert!(
                !outgoing.reuses_container_of(&config),
                "{stored} -> {target}"
            );
        }
        // Without a pick, any launch reuses a container only with what the target gets under
        // the host flag now.
        // `cred` is what GOOGLE_APPLICATION_CREDENTIALS names for the target's build.
        let reused_with = |stored: &str,
                           target: &str,
                           built_flag: bool,
                           flag: bool,
                           cred: Option<&std::path::Path>| {
            let set_flag = |on: bool| {
                if on {
                    std::env::set_var("CLAUDE_CODE_USE_VERTEX", "1")
                } else {
                    std::env::remove_var("CLAUDE_CODE_USE_VERTEX")
                }
            };
            let mut inst = sandboxed_instance("claude");
            inst.project_path = project.to_string_lossy().into_owned();
            inst.view = View::Structured;
            inst.agent_name = Some(stored.to_string());
            set_flag(built_flag);
            let built = inst.build_container_config_for_test().unwrap();
            inst.launch_admission = Some(LaunchAdmission {
                agent: Some(target.to_string()),
                provider: None,
                request_env: Vec::new(),
            });
            set_flag(flag);
            if let Some(cred) = cred {
                std::env::set_var("GOOGLE_APPLICATION_CREDENTIALS", cred);
            }
            let accepted = inst.build_container_config_for_test().unwrap();
            set_flag(false);
            std::env::remove_var("GOOGLE_APPLICATION_CREDENTIALS");
            accepted.reuses_container_of(&built)
        };
        let reused = |stored: &str, target: &str, built_flag: bool, flag: bool| {
            reused_with(stored, target, built_flag, flag, None)
        };
        for (stored, target, built_flag, flag, kept) in [
            ("codex", "claude", true, true, false),
            ("codex", "claude", false, false, true),
            ("claude", "codex", true, true, false),
            ("claude", "claude", true, false, false),
            // A resume, restart or view enable keeps it when nothing effective changed.
            ("claude", "claude", true, true, true),
            ("claude", "claude", false, false, true),
        ] {
            let case = format!("{stored} -> {target}, flag {built_flag} -> {flag}");
            assert_eq!(reused(stored, target, built_flag, flag), kept, "{case}");
        }
        // A custom agent inherits Claude's mount and forwarded keys through the profile's
        // `agent_detect_as`, never through a repository's, which still routes it.
        std::fs::create_dir_all(project.join(".agent-of-empires")).unwrap();
        std::fs::write(
            project.join(".agent-of-empires/config.toml"),
            "[session]\nagent_detect_as = { work-claude = \"claude\" }\n",
        )
        .unwrap();
        let mut inst = sandboxed_instance("claude");
        inst.project_path = project.to_string_lossy().into_owned();
        inst.view = View::Structured;
        inst.agent_name = Some("work-claude".to_string());
        inst.sandbox_info.as_mut().unwrap().provider = Some("vertex".to_string());
        let adc = format!("{}/{ADC}", container_config::CONTAINER_HOME);
        std::env::set_var("ANTHROPIC_VERTEX_PROJECT_ID", "proj");
        let name = inst.effective_profile();
        let granted = || {
            let config = inst.build_container_config_for_test().unwrap();
            let profile = crate::session::config::profile_config::resolve_config_or_warn(&name);
            let merged = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                &name, &project,
            );
            let providers = crate::plugin::agent_integration::acp_launch_providers(
                &crate::acp::AgentRegistry::with_defaults(),
                "work-claude",
                &inst.tool,
                &merged,
                &profile.session,
            );
            let sandbox = inst.sandbox_info.as_ref().unwrap();
            let env = crate::session::environment::collect_environment(
                &profile.sandbox,
                sandbox,
                &providers,
            );
            let has = |key: &str| env.iter().any(|e| e.key() == key);
            assert!(has("CLAUDE_CODE_USE_VERTEX"), "{env:?}");
            let mounted = config.volumes.iter().any(|v| v.container_path == adc);
            (mounted, has("ANTHROPIC_VERTEX_PROJECT_ID"))
        };
        assert_eq!(granted(), (false, false), "repository");
        crate::session::config::update_config(|c| {
            let detect_as = &mut c.session.agent_detect_as;
            detect_as.insert("work-claude".to_string(), "claude".to_string())
        })
        .unwrap();
        assert_eq!(granted(), (true, true), "profile");
        // A switch to an agent with the same grants keeps the container.
        assert!(reused("claude", "work-claude", true, true), "same grants");
        // The variable naming the file the mount binds keeps the container, another file
        // replaces it.
        let other_key = app.path().join("key.json");
        std::fs::write(&other_key, "{}").unwrap();
        for (cred, kept) in [
            (
                home.join(".config//gcloud/application_default_credentials.json"),
                true,
            ),
            (other_key, false),
        ] {
            let kept_now = reused_with("claude", "work-claude", true, true, Some(&cred));
            assert_eq!(kept_now, kept, "{}", cred.display());
        }

        // The repository routes `work-codex` to Claude, the profile to Codex: the launch runs
        // Claude but takes Codex's grants, even with the host flag set.
        std::fs::write(
            project.join(".agent-of-empires/config.toml"),
            "[session]\nagent_detect_as = { work-codex = \"claude\" }\n",
        )
        .unwrap();
        crate::session::config::update_config(|c| {
            let detect_as = &mut c.session.agent_detect_as;
            detect_as.insert("work-codex".to_string(), "codex".to_string())
        })
        .unwrap();
        std::env::set_var("CLAUDE_CODE_USE_VERTEX", "1");
        let registry = crate::acp::AgentRegistry::with_defaults();
        let merged =
            crate::session::config::repo_config::resolve_config_with_repo_or_warn(&name, &project);
        let profile = crate::session::config::profile_config::resolve_config_or_warn(&name);
        let agent = crate::acp::pick_acp_agent_name(
            &registry,
            &merged.session,
            &merged.acp,
            "work-codex",
            None,
        );
        assert_eq!(agent, "claude");
        inst.tool = "work-codex".to_string();
        inst.agent_name = None;
        inst.sandbox_info.as_mut().unwrap().provider = None;
        let mounted = |inst: &Instance| {
            let config = inst.build_container_config_for_test().unwrap();
            config.volumes.iter().any(|v| v.container_path == adc)
        };
        // A create builds for the stored row; a resume, restart or view enable admits the
        // agent the spawn picks.
        assert!(!mounted(&inst), "create");
        inst.launch_admission = Some(LaunchAdmission {
            agent: Some(agent.clone()),
            provider: None,
            request_env: Vec::new(),
        });
        assert!(!mounted(&inst), "resume");
        let providers = crate::plugin::agent_integration::acp_launch_providers(
            &registry,
            &agent,
            &inst.tool,
            &merged,
            &profile.session,
        );
        let env = crate::session::environment::collect_environment(
            &profile.sandbox,
            inst.sandbox_info.as_ref().unwrap(),
            &providers,
        );
        assert!(
            !env.iter().any(|e| e.key() == "ANTHROPIC_VERTEX_PROJECT_ID"),
            "{env:?}"
        );
        // Without the repository's route, the same admission is an explicit switch to Claude.
        std::fs::write(project.join(".agent-of-empires/config.toml"), "").unwrap();
        assert!(mounted(&inst), "explicit switch");

        // A launch only the repository routes to Claude gets no grant, which sandbox
        // preparation keeps rather than taking the grant of the tool's command (`claude`); the
        // container and the exec environment read the same grant either way.
        std::fs::write(
            project.join(".agent-of-empires/config.toml"),
            "[session]\nagent_detect_as = { work-other = \"claude\" }\n",
        )
        .unwrap();
        inst.tool = "work-other".to_string();
        inst.command = "claude".to_string();
        inst.launch_admission = None;
        inst.sandbox_info.as_mut().unwrap().provider = Some("vertex".to_string());
        for granted in [false, true] {
            if granted {
                crate::session::config::update_config(|c| {
                    let detect_as = &mut c.session.agent_detect_as;
                    detect_as.insert("work-other".to_string(), "claude".to_string())
                })
                .unwrap();
            }
            let config = inst.build_container_config_for_test().unwrap();
            let merged = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                &name, &project,
            );
            let exec = inst
                .sandbox_launch_environment(None, None, &name, None, &merged, &[])
                .unwrap()
                .env;
            const KEY: &str = "ANTHROPIC_VERTEX_PROJECT_ID";
            let plans = (
                config.volumes.iter().any(|v| v.container_path == adc),
                config.environment.iter().any(|e| e.key() == KEY),
                exec.iter().any(|(key, _)| key == KEY),
            );
            assert_eq!(plans, (granted, granted, granted), "granted {granted}");
        }
        std::env::remove_var("CLAUDE_CODE_USE_VERTEX");
        std::env::remove_var("ANTHROPIC_VERTEX_PROJECT_ID");
    }

    fn sandboxed_instance(tool: &str) -> Instance {
        let mut inst = Instance::new("login gate", "/tmp/aoe-login-gate");
        inst.tool = tool.to_string();
        inst.sandbox_info = Some(SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-login-gate".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        inst
    }

    fn set_shared_credential_mode(mode: SharedCredentialMode) {
        crate::session::config::update_config(|c| c.sandbox.shared_credential = mode).unwrap();
    }

    /// Writes `content` to the shared Claude credential under `home`.
    fn write_shared_credential(home: &std::path::Path, content: &str) {
        let root = home.join(".claude").join("sandbox-v2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".credentials.json"), content).unwrap();
    }

    fn usable_credential() -> String {
        let expires_at = crate::time::Timestamp::now().as_millis() + 3_600_000;
        crate::session::sandbox_login::claude::fixtures::usable(expires_at as u64)
    }

    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_gate_instance_requires_login_in_separate_login() {
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        set_shared_credential_mode(SharedCredentialMode::SeparateLogin);
        let claude = sandboxed_instance("claude");

        assert_eq!(
            claude.ensure_sandbox_login(),
            Err(crate::session::test_support::login_required_under(
                "claude",
                home.path()
            )),
            "no file"
        );
        write_shared_credential(home.path(), "{}");
        assert_eq!(
            claude.ensure_sandbox_login(),
            Err(crate::session::test_support::login_required_under(
                "claude",
                home.path()
            ))
        );
        write_shared_credential(home.path(), &usable_credential());
        assert_eq!(claude.ensure_sandbox_login(), Ok(()));

        #[cfg(unix)]
        if !nix::unistd::geteuid().is_root() {
            use std::os::unix::fs::PermissionsExt;
            let shared = home.path().join(".claude/sandbox-v2/.credentials.json");
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = claude.ensure_sandbox_login();
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(
                unreadable,
                Err(crate::session::test_support::login_required_under(
                    "claude",
                    home.path()
                )),
                "unreadable file"
            );
        }

        write_shared_credential(home.path(), "{}");
        let mut host = sandboxed_instance("claude");
        host.sandbox_info = None;
        assert_eq!(host.ensure_sandbox_login(), Ok(()));
    }

    /// A launch on another auth route (a cloud provider pick, an API key or token in the
    /// sandbox environment) never reads the shared OAuth login, so an empty file does not
    /// hold it; an OAuth-dependent launch with the same file stays held.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_gate_holds_only_launches_that_use_the_shared_login() {
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let _env = crate::session::test_support::EnvGuard::unset(&[
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
        ]);
        set_shared_credential_mode(SharedCredentialMode::SeparateLogin);
        write_shared_credential(home.path(), "{}");

        // (provider pick, sandbox environment, held)
        let cases: [(Option<&str>, &[&str], bool); 8] = [
            (None, &[], true),
            (Some("api"), &[], true),
            (Some("bedrock"), &[], false),
            (Some("vertex"), &[], false),
            (None, &["ANTHROPIC_API_KEY=sk-test"], false),
            (Some("api"), &["CLAUDE_CODE_OAUTH_TOKEN=token"], false),
            (None, &["ANTHROPIC_AUTH_TOKEN=token"], false),
            (None, &["UNRELATED=1"], true),
        ];
        for (provider, env, held) in cases {
            let mut inst = sandboxed_instance("claude");
            inst.agent_provider = provider.map(str::to_string);
            if let Some(sandbox) = inst.sandbox_info.as_mut() {
                sandbox.extra_env = Some(env.iter().map(|e| e.to_string()).collect());
            }
            assert_eq!(
                inst.ensure_sandbox_login().is_err(),
                held,
                "{provider:?} {env:?}"
            );
        }

        // The pick on the session decides, not the provider its container was built for.
        let mut stale = sandboxed_instance("claude");
        stale.agent_provider = Some("bedrock".to_string());
        if let Some(sandbox) = stale.sandbox_info.as_mut() {
            sandbox.provider = Some("api".to_string());
        }
        assert_eq!(stale.ensure_sandbox_login(), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn before_start_releases_content_admission_and_rechecks_roots() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        #[derive(Debug, thiserror::Error)]
        #[error("controlled hook refusal")]
        struct HookRefusal;

        #[derive(Clone, Copy, Debug)]
        enum HookOutcome {
            Pass,
            Refuse,
            ReplaceRoot,
        }

        let root = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let _env = crate::session::test_support::EnvGuard::unset(&["DOCKER_CONTEXT"])
            .and_set("DOCKER_HOST", "unix:///var/run/docker.sock");
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
            config.host_hooks.before_start = vec!["true".into()];
        })?;
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin)?;
        let effect = root.path().join("container-started");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             'image inspect'*) exit 0;;\n\
             *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;;\n\
             run\\ *|create\\ *|start\\ *) touch '{}'; echo 'permission denied' >&2; exit 1;;\n\
             esac\nexit 0\n",
            effect.display()
        );
        for runtime in ["docker", "podman", "container"] {
            let path = bin.join(runtime);
            std::fs::write(&path, &script)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        let project = root.path().join("project");
        std::fs::create_dir(&project)?;
        let app = crate::session::get_app_dir()?;
        let store = Storage::new_unwatched("default")?;
        for reserved in [false, true] {
            for outcome in [
                HookOutcome::Pass,
                HookOutcome::Refuse,
                HookOutcome::ReplaceRoot,
            ] {
                if effect.exists() {
                    std::fs::remove_file(&effect)?;
                }
                let mut instance = Instance::new("hook admission", project.to_str().unwrap());
                instance.tool = "codex".into();
                instance.command = "codex".into();
                instance.source_profile = store.profile().into();
                instance.sandbox_info = Some(super::super::test_helpers::test_sandbox(
                    "hook-admission",
                    None,
                ));
                super::super::test_helpers::admit_sandbox_fixture(&instance);
                let generation = if reserved {
                    Some(instance.try_acquire_lifecycle_reservation(
                        LifecycleOperation::Launch,
                        Instance::LIFECYCLE_RESERVATION_TTL,
                        Timestamp::now(),
                    )?)
                } else {
                    None
                };
                store.update(|rows, _| {
                    *rows = vec![instance.clone()];
                    Ok(())
                })?;
                let content_root =
                    crate::migrations::v033_isolate_sandbox_content::instance_roots(&instance)?
                        .remove(0)
                        .path;
                let retained_root = root.path().join(format!("retained-{}", instance.id));
                let sentinel = content_root.join("unproven.jsonl");
                let mut entered = false;
                let mut exclusive_available = false;
                let error = instance
                    .ensure_container_with_hook_in(
                        &store,
                        &tokio_util::sync::CancellationToken::new(),
                        generation,
                        |_: &mut Instance, _: &crate::session::LaunchConfig| {
                            entered = true;
                            let reservation = store.load()?.remove(0).lifecycle_reservation;
                            assert!(reservation.is_none_or(|held| held.owner.is_none()));
                            let exclusive = crate::session::try_acquire_storage_flock(
                                &app,
                                crate::migrations::v027_isolate_sandbox_stores::LOCK,
                            )?;
                            exclusive_available = exclusive.is_some();
                            drop(exclusive);
                            match outcome {
                                HookOutcome::Pass => Ok(()),
                                HookOutcome::Refuse => Err(HookRefusal.into()),
                                HookOutcome::ReplaceRoot => {
                                    std::fs::rename(&content_root, &retained_root)?;
                                    std::fs::create_dir(&content_root)?;
                                    std::fs::write(&sentinel, b"unproven conversation")?;
                                    Ok(())
                                }
                            }
                        },
                    )
                    .err()
                    .context("fake runtime must refuse bring-up")?;
                let case = format!("reserved={reserved}, {outcome:?}: {error:#}");
                assert!(entered, "{case}");
                assert!(
                    exclusive_available,
                    "before_start retained content exclusion: {case}"
                );
                match outcome {
                    HookOutcome::Pass => assert!(effect.exists(), "{case}"),
                    HookOutcome::Refuse => {
                        assert!(error.is::<HookRefusal>(), "{case}");
                        assert!(!effect.exists(), "{case}");
                    }
                    HookOutcome::ReplaceRoot => {
                        assert!(
                            matches!(
                                error.downcast_ref::<crate::migrations::SandboxMigrationError>(),
                                Some(crate::migrations::SandboxMigrationError::Deferred)
                            ),
                            "{case}"
                        );
                        assert!(!effect.exists(), "{case}");
                        assert_eq!(std::fs::read(&sentinel)?, b"unproven conversation");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn superseded_launch_never_brings_up_a_container() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })?;
        crate::session::config::update_config(|config| config.systemd.enabled = false)?;
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin)?;
        let effect = root.path().join("container-started");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             'image inspect'*) exit 0;;\n\
             *inspect*) echo 'Error: No such container (container not found)' >&2; exit 1;;\n\
             run\\ *|create\\ *|start\\ *) touch '{}'; echo 'permission denied' >&2; exit 1;;\n\
             esac\nexit 0\n",
            effect.display()
        );
        for runtime in ["docker", "podman", "container"] {
            let path = bin.join(runtime);
            std::fs::write(&path, &script)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        let project = root.path().join("project");
        std::fs::create_dir(&project)?;
        let store = Storage::new_unwatched("default")?;
        let mut raw = serde_json::to_value(Instance::new("expired", project.to_str().unwrap()))?;
        raw["tool"] = "codex".into();
        raw["command"] = "codex".into();
        raw["source_profile"] = "default".into();
        raw["sandbox_info"] = serde_json::json!({
            "enabled": true, "image": "test-image", "container_name": "expired",
        });
        let mut stale: Instance = serde_json::from_value(raw)?;
        stale.source_profile = store.profile().into();
        let generation = stale.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            Timestamp::now()
                - Instance::SANDBOX_PREPARATION_WINDOW
                - crate::time::Duration::seconds(1),
        )?;
        store.update(|rows, _| {
            rows.push(stale.clone());
            Ok(())
        })?;
        store.update(|rows, _| {
            let row = &mut rows[0];
            let stop = row.try_acquire_lifecycle_reservation(
                LifecycleOperation::Stop,
                Instance::LIFECYCLE_RESERVATION_TTL,
                Timestamp::now(),
            )?;
            assert!(row.finish_lifecycle_status(LifecycleOperation::Stop, stop, Status::Stopped));
            Ok(())
        })?;
        let error = stale
            .run_pre_launch_hooks(
                true,
                &store,
                None,
                Some(generation),
                &tokio_util::sync::CancellationToken::new(),
            )
            .unwrap_err();
        assert!(
            error.is::<LifecycleReservationError>(),
            "{error:#}; container effect: {}",
            effect.exists()
        );
        assert!(
            !effect.exists(),
            "an expired launch brought up a container after Stop"
        );
        let stopped = store.load()?;
        assert_eq!(stopped[0].status, Status::Stopped);
        assert!(stopped[0].lifecycle_generation > generation);
        Ok(())
    }

    #[test]
    fn hook_mount_source_is_restored_for_agent_without_hooks() {
        let mut inst = Instance::new("agent without hooks", "/tmp/test");
        inst.id = format!("restart-hooks-{}", Uuid::new_v4().simple());
        inst.tool = "bash".to_string();

        let hook_dir = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();
        crate::hooks::cleanup_hook_status_dir(&inst.id);
        assert!(!hook_dir.exists());

        inst.ensure_container_hook_mount_source();
        assert!(hook_dir.is_dir());

        crate::hooks::cleanup_hook_status_dir(&inst.id);
    }

    /// Points `host_hooks.before_start` at a hook that appends a line to the returned counter
    /// file on every run, then runs `tail`. Returns the counter's path.
    fn counting_before_start_hook(dir: &std::path::Path, tail: &str) -> std::path::PathBuf {
        let counter = dir.join("hook-runs");
        let hook = format!(
            "echo run >> {}; {tail}",
            crate::session::environment::shell_escape(&counter.to_string_lossy()),
        );
        crate::session::config::update_config(|global| {
            global.host_hooks.before_start = vec![hook];
        })
        .unwrap();
        counter
    }

    fn hook_runs(counter: &std::path::Path) -> usize {
        std::fs::read_to_string(counter)
            .map(|runs| runs.lines().count())
            .unwrap_or(0)
    }

    /// A cache an earlier come-up left on the row is no auth route: the hook may emit
    /// something else now. The gate re-resolves instead of trusting it, and a changed hook
    /// never reuses an older resolution.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_gate_does_not_trust_a_stale_hook_cache_or_a_changed_hook() {
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&[
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ]);
        set_shared_credential_mode(SharedCredentialMode::SeparateLogin);
        write_shared_credential(home.path(), "{}");
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let session = || {
            let mut inst = sandboxed_instance("claude");
            inst.project_path = project.to_string_lossy().into_owned();
            // What an earlier come-up minted.
            inst.sandbox_info.as_mut().unwrap().before_start_env =
                vec![("ANTHROPIC_API_KEY".to_string(), "sk-old".to_string())];
            inst
        };
        let required = |result: anyhow::Result<()>| {
            result
                .err()
                .and_then(|e| e.downcast::<SandboxLoginRequired>().ok())
                .is_some()
        };

        // The hook now emits nothing useful: the stale key does not admit the launch.
        let counter = counting_before_start_hook(home.path(), "echo FOO=bar");
        let _ = std::fs::remove_file(&counter);
        let mut inst = session();
        assert!(required(inst.test_launchable()), "stale cache");
        assert_eq!(hook_runs(&counter), 1, "re-resolved, not trusted");

        // The hook now emits a different key: that one is the launch's.
        let counter = counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=sk-new");
        let _ = std::fs::remove_file(&counter);
        let mut inst = session();
        assert!(inst.test_launchable().is_ok());
        assert_eq!(hook_runs(&counter), 1);
        assert_eq!(
            inst.sandbox_info.as_ref().unwrap().before_start_env,
            vec![("ANTHROPIC_API_KEY".to_string(), "sk-new".to_string())]
        );

        // A resolution of one hook is not reused once the hook changed.
        let counter = counting_before_start_hook(home.path(), "echo FOO=bar");
        let _ = std::fs::remove_file(&counter);
        let mut inst = session();
        assert!(required(inst.test_launchable()));
        assert_eq!(hook_runs(&counter), 1);
        let counter = counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=sk-changed");
        let _ = std::fs::remove_file(&counter);
        assert!(inst.test_launchable().is_ok(), "the changed hook ran");
        assert_eq!(hook_runs(&counter), 1);
    }

    fn hook_prelude(home: &std::path::Path) {
        set_shared_credential_mode(SharedCredentialMode::SeparateLogin);
        write_shared_credential(home, "{}");
    }

    /// A hook that never exits is cut off at its deadline (its process tree killed), and a
    /// failed run says only that it failed: the error and the logs carry neither the command
    /// nor the hook's output, which may hold tokens. The slot stays unresolved, so a later
    /// attempt resolves.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_before_start_hook_is_bounded_and_its_failure_is_opaque() {
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&[
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ]);
        hook_prelude(home.path());
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let logs = crate::session::test_support::LogCapture::start();
        let session = || {
            let mut inst = sandboxed_instance("claude");
            inst.project_path = project.to_string_lossy().into_owned();
            inst
        };

        // Never exits: cut off at the deadline.
        let counter = counting_before_start_hook(
            home.path(),
            "echo token=sekret-token >&2; echo \"K=$HOOK_ONLY_VALUE\"; sleep 30",
        );
        let _ = std::fs::remove_file(&counter);
        let started = std::time::Instant::now();
        let error = {
            let _deadline =
                crate::session::HookTimeoutScope::new(std::time::Duration::from_millis(400));
            session().test_launchable().unwrap_err()
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(25),
            "cut off"
        );
        assert_eq!(format!("{error:#}"), "the before_start hook timed out");

        // Exits unsuccessfully: only the class.
        let counter =
            counting_before_start_hook(home.path(), "echo token=sekret-token >&2; set -x; exit 3");
        let _ = std::fs::remove_file(&counter);
        let error = session().test_launchable().unwrap_err();
        assert_eq!(format!("{error:#}"), "the before_start hook failed");
        let logged = logs.contents();
        for text in [format!("{error:?}"), logged] {
            assert!(!text.contains("sekret-token"), "{text}");
            assert!(!text.contains("exit 3"), "{text}");
            assert!(!text.contains("echo token"), "{text}");
        }

        // The slot was left unresolved: a working hook resolves on the next attempt.
        let counter = counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=sk-hook");
        let _ = std::fs::remove_file(&counter);
        assert!(session().test_launchable().is_ok());
    }

    fn hook_env_unset() -> crate::session::test_support::EnvGuard {
        crate::session::test_support::EnvGuard::unset(&[
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
        ])
    }

    fn required_error(result: anyhow::Result<()>) -> bool {
        result
            .err()
            .and_then(|e| e.downcast::<SandboxLoginRequired>().ok())
            .is_some()
    }

    /// A resolution is the hook's output for the inputs it ran on. One that profile A's
    /// launch left in the slot is not profile B's, whatever the hook command: a restart into
    /// B neither admits on it nor consumes it, and B's come-up runs the hook for itself.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_resolution_is_not_reused_across_profiles() {
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let _unset = hook_env_unset();
        hook_prelude(home.path());
        set_shared_credential_mode(SharedCredentialMode::SeparateLogin);
        write_shared_credential(home.path(), "{}");
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        crate::session::create_profile("profile-a").unwrap();
        crate::session::create_profile("profile-b").unwrap();
        // The hook picks its key by the profile it is run for.
        let counter =
            counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=key-$AOE_PROFILE");
        let _ = std::fs::remove_file(&counter);
        let key = |value: &str| vec![("ANTHROPIC_API_KEY".to_string(), value.to_string())];
        let mut in_a = sandboxed_instance("claude");
        in_a.project_path = project.to_string_lossy().into_owned();
        in_a.source_profile = "profile-a".to_string();
        let mut in_b = in_a.clone();
        in_b.source_profile = "profile-b".to_string();

        // A is admitted and attaches to its running container: the resolution stays.
        in_a.test_launchable().unwrap();
        in_a.test_ensure_before_start_env(false).unwrap();
        assert_eq!(hook_runs(&counter), 1);
        assert!(in_a.holds_before_start_resolution());

        // The restart into B finds nothing resolved for B.
        assert!(
            required_error(in_b.test_launchable_strict()),
            "B is not admitted on A's key"
        );
        in_b.test_launchable().unwrap();
        assert_eq!(hook_runs(&counter), 2, "B's admission ran the hook for B");
        in_b.test_ensure_before_start_env(true).unwrap();
        assert_eq!(
            in_b.sandbox_info.as_ref().unwrap().before_start_env,
            key("key-profile-b"),
            "B's come-up carries B's key"
        );
        assert_eq!(
            hook_runs(&counter),
            2,
            "the come-up reused B's own resolution"
        );
    }

    /// `Debug` of a row never prints the hook's environment or the request's.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_debug_output_redacts_the_hook_and_request_environment() {
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let _unset = hook_env_unset();
        hook_prelude(home.path());
        let mut inst = sandboxed_instance("claude");
        inst.view = View::Structured;
        inst.sandbox_info.as_mut().unwrap().before_start_env = vec![(
            "ANTHROPIC_API_KEY".to_string(),
            "sekret-hook-key".to_string(),
        )];
        let request = [(
            "ANTHROPIC_API_KEY".to_string(),
            "sekret-request-key".to_string(),
        )];
        let _ = inst.test_launchable_for(None, &request);
        let printed = format!("{inst:?} {:?}", inst.sandbox_info);
        assert!(!printed.contains("sekret-hook-key"), "{printed}");
        assert!(!printed.contains("sekret-request-key"), "{printed}");
    }

    /// The come-up resolves its hook, and gates on it again if it has to mint, before the
    /// destructive steps (image pull, container creation or removal): a refusal leaves the
    /// runtime untouched.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn sandbox_login_come_up_refuses_before_any_destructive_step() {
        use std::os::unix::fs::PermissionsExt;
        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        let _unset = hook_env_unset();
        hook_prelude(home.path());
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls = home.path().join("runtime-calls");
        // No such container; every other call fails, as a missing image would.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\n\
             if [ \"$1\" = container ] && [ \"$2\" = inspect ]; then echo 'Error: No such container: c' >&2; exit 1; fi\n\
             case \"$*\" in --version|info|'system status'|ps\\ *) exit 0;; esac\n\
             echo 'permission denied' >&2\nexit 1\n",
            calls = calls.display()
        );
        for binary in ["docker", "podman", "container"] {
            let path = bin.join(binary);
            std::fs::write(&path, &script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        let _counter = counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=sk-hook");
        let mut inst = sandboxed_instance("claude");
        inst.project_path = project.to_string_lossy().into_owned();
        assert!(inst.test_launchable().is_ok());
        inst.expire_before_start_resolution();
        let _no_key = counting_before_start_hook(home.path(), "echo FOO=bar");

        let error = match inst.get_container_for_instance() {
            Ok(_) => panic!("the come-up must be refused"),
            Err(error) => error,
        };
        assert!(
            error.downcast_ref::<SandboxLoginRequired>().is_some(),
            "{error:#}"
        );
        let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
        for step in ["pull", "image", "create", "run", "rm", "start"] {
            assert!(
                !recorded
                    .lines()
                    .any(|l| l.split_whitespace().next() == Some(step)),
                "{step} ran before the refusal: {recorded}"
            );
        }
    }

    #[test]
    fn only_repo_hooks_target_the_launch_repo_checkout_in_a_workspace() {
        let mut inst = Instance::new("hooks", "/ws/feat");
        assert_eq!(inst.repo_config_path(), Path::new("/ws/feat"));
        assert_eq!(inst.hook_workdir(true), Path::new("/ws/feat"));

        let repo = |name: &str| crate::session::WorkspaceRepo {
            name: name.to_string(),
            source_path: format!("/src/{name}"),
            branch: "feat".to_string(),
            worktree_path: format!("/ws/feat/{name}"),
            main_repo_path: format!("/src/{name}"),
            managed_by_aoe: true,
            branch_preexisting: false,
            base_branch: None,
            base_branch_override: None,
            diff_base_generation: 0,
        };
        inst.workspace_info = Some(crate::session::WorkspaceInfo {
            branch: "feat".to_string(),
            workspace_dir: "/ws/feat".to_string(),
            repos: vec![repo("backend"), repo("frontend")],
            created_at: crate::time::Timestamp::now(),
            cleanup_on_delete: true,
        });
        assert_eq!(inst.repo_config_path(), Path::new("/ws/feat/backend"));
        assert_eq!(inst.hook_workdir(true), Path::new("/ws/feat/backend"));
        assert_eq!(inst.hook_workdir(false), Path::new("/ws/feat"));
        assert_eq!(
            inst.hook_container_workdir(true),
            format!("{}/backend", inst.container_workdir())
        );
        assert_eq!(inst.hook_container_workdir(false), inst.container_workdir());
    }

    #[test]
    fn workspace_root_is_taken_from_the_mount_the_config_selected() {
        use crate::containers::container_interface::VolumeMount;
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().canonicalize().unwrap().join("repo");
        let project = repo.join("main");
        std::fs::create_dir_all(&project).unwrap();
        let config = crate::containers::ContainerConfig {
            working_dir: "/workspace/repo/main".into(),
            volumes: vec![VolumeMount {
                host_path: repo.to_str().unwrap().into(),
                container_path: "/workspace/repo".into(),
                read_only: false,
            }],
            ..Default::default()
        };

        let (_dir, identity) = Instance::open_workspace_root(&config).unwrap();
        let expected = crate::session::AnchoredDir::open_traversal(&project)
            .unwrap()
            .directory_identity()
            .unwrap();
        assert_eq!(identity, expected);
    }

    /// Regression for #4806: a pin naming a path the pre-1.20 container never
    /// mounted must yield to the container's own working directory.
    #[test]
    fn container_workdir_pin_yields_to_live_container() {
        let mut inst = Instance::new("groceries", "/nowhere/groceries");
        inst.sandbox_info = Some(SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "img".to_string(),
            container_name: "aoe-sandbox-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: Some("/workspace/Thymeline-worktrees/groceries".to_string()),
            workspace_root_identity: None,
        });

        inst.adopt_container_workdir(None);
        assert_eq!(
            inst.container_workdir(),
            "/workspace/Thymeline-worktrees/groceries"
        );

        inst.adopt_container_workdir(Some("/workspace/groceries".to_string()));
        assert_eq!(inst.container_workdir(), "/workspace/groceries");
    }

    /// A container built for another tool is recreated rather than reused (#3976).
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn container_built_for_another_tool_is_replaced_rather_than_reused() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_path = temp.path().join("runtime-calls");
        let label_path = temp.path().join("tool-label");
        let renamed_path = temp.path().join("renamed");
        // A stopped container carrying the tool label read from `label_path`.
        // A rename makes it absent; every other call but the image lookup fails, so the
        // launch stops before tmux.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\n\
             case \"$1\" in image|ps) exit 0;; esac\n\
             if [ \"$1\" = rename ]; then touch '{renamed}'; exit 0; fi\n\
             if [ \"$1\" = container ] && [ \"$2\" = inspect ]; then\n\
             if [ -e '{renamed}' ]; then echo 'Error: No such container: c' >&2; exit 1; fi\n\
             if [ \"$#\" -eq 3 ]; then echo '[{{\"Id\":\"fake\",\"State\":{{\"Running\":false}},\"Mounts\":[]}}]'; exit 0; fi\n\
             case \"$*\" in\n\
             *agent-tool*) cat '{label}' ;;\n\
             *sandbox-store-generation*) echo 2 ;;\n\
             *provider-inputs*) echo '[]' ;;\n\
             *State.Running*) echo false ;;\n\
             esac\n\
             exit 0\n\
             fi\n\
             echo 'permission denied' >&2\nexit 1\n",
            calls = calls_path.display(),
            renamed = renamed_path.display(),
            label = label_path.display(),
        );
        for binary in ["docker", "podman", "container"] {
            let path = bin.join(binary);
            std::fs::write(&path, &script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(&bin);
        let profile = "agent-tool-label";
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(profile);
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        // `alias-c` is aliased only in config, never on the session row.
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("config.toml"),
            "[session.agent_detect_as]\nalias-c = \"claude\"\n",
        )
        .unwrap();
        let profile_config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();

        enum Disk {
            Absent,
            Corrupt,
            /// A peer persisted this `(tool, detect_as)` after the in-memory copy.
            Row(&'static str, &'static str),
            /// A persisted row whose profile config cannot be parsed.
            RowBrokenProfile(&'static str, &'static str),
        }
        // The expected store is the reconciled agent config root admitted before launch.
        let cases = [
            (("codex", ""), "claude", Disk::Absent, 1, Some(".codex")),
            (
                ("codex", ""),
                "claude",
                Disk::Row("claude", ""),
                0,
                Some(".claude"),
            ),
            (("codex", ""), "codex", Disk::Absent, 0, Some(".codex")),
            (("codex", ""), "", Disk::Absent, 0, Some(".codex")),
            (("codex", ""), "claude", Disk::Corrupt, 0, None),
            (("codex", ""), "codex", Disk::Corrupt, 0, Some(".codex")),
            (
                ("claude", ""),
                "claude",
                Disk::Row("codex", ""),
                1,
                Some(".codex"),
            ),
            // A status-only alias is not an execution identity, so this row's
            // container label is its tool name and the reuse path refreshes no
            // store. A wrapper or a built-in tool is what carries a store.
            (
                ("alias-a", "claude"),
                "alias-b",
                Disk::Row("alias-b", "codex"),
                0,
                None,
            ),
            // Same contract: the alias-only row labels its container "alias-a"
            // and therefore reuses it instead of rebuilding.
            (("alias-a", "codex"), "alias-a", Disk::Absent, 0, None),
            (
                ("alias-c", ""),
                "alias-c:claude",
                Disk::Row("alias-c", ""),
                0,
                Some(".claude"),
            ),
            (
                ("alias-c", ""),
                "alias-c:claude",
                Disk::RowBrokenProfile("alias-c", ""),
                0,
                None,
            ),
        ];
        for ((tool, detect_as), built_for, disk, expected_replacements, expected_store) in cases {
            let _ = std::fs::remove_file(&calls_path);
            let _ = std::fs::remove_file(&renamed_path);
            for root in [".claude", ".codex"] {
                let _ = std::fs::remove_dir_all(temp.path().join(root).join("sandbox-v2"));
            }
            std::fs::write(&label_path, built_for).unwrap();
            let mut instance = Instance::new("tool label", project.to_str().unwrap());
            instance.tool = tool.to_string();
            instance.detect_as = detect_as.to_string();
            instance.source_profile = profile.to_string();
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "tool-label".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            instance.sandbox_store_generation =
                crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
            super::test_helpers::admit_sandbox_fixture(&instance);
            let _ = std::fs::remove_file(storage.sessions_path());
            let _ = std::fs::remove_file(&profile_config);
            storage
                .update(|instances, _groups| {
                    instances.clear();
                    if let Disk::Row(tool, detect_as) | Disk::RowBrokenProfile(tool, detect_as) =
                        disk
                    {
                        let mut row = instance.clone();
                        row.tool = tool.to_string();
                        row.detect_as = detect_as.to_string();
                        instances.push(row);
                    }
                    Ok(())
                })
                .unwrap();
            match disk {
                Disk::Corrupt => std::fs::write(storage.sessions_path(), "not json").unwrap(),
                Disk::RowBrokenProfile(..) => {
                    std::fs::create_dir_all(profile_config.parent().unwrap()).unwrap();
                    std::fs::write(&profile_config, "not toml [").unwrap();
                    // A failed resolve elsewhere leaves the alias registry empty.
                    crate::session::config::profile_config::resolve_config_or_warn(profile);
                }
                Disk::Absent | Disk::Row(..) => {}
            }
            let container = DockerContainer::from_session_id(&instance.id).name;

            let error = instance
                .get_container_for_instance()
                .expect_err("the fake runtime fails every launch");

            let calls = std::fs::read_to_string(&calls_path).unwrap_or_default();
            let replacements = calls
                .lines()
                .filter(|line| *line == format!("rename {container} old-{container}"))
                .count();
            let case = format!("{tool}/{detect_as} built_for={built_for:?}: {error:#}\n{calls}");
            assert_eq!(replacements, expected_replacements, "{case}");
            let stores: Vec<_> = [".claude", ".codex"]
                .into_iter()
                .filter(|root| {
                    temp.path()
                        .join(root)
                        .join("sandbox-v2")
                        .join(&instance.id)
                        .exists()
                })
                .collect();
            if let Some(expected) = expected_store {
                assert!(
                    stores.contains(&expected),
                    "{case}: missing {expected}, got {stores:?}"
                );
            }
            if let Disk::RowBrokenProfile(..) = disk {
                assert!(
                    format!("{error:#}").contains("cannot resolve the session's agent"),
                    "{case}"
                );
            }
        }
        let _ = std::fs::remove_file(&profile_config);

        // The label written at create is the identity the check compares.
        for (tool, detect_as) in [("codex", ""), ("alias-b", "codex")] {
            let mut instance = Instance::new("tool label", project.to_str().unwrap());
            instance.tool = tool.to_string();
            instance.detect_as = detect_as.to_string();
            instance.source_profile = profile.to_string();
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "tool-label".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            assert_eq!(
                instance
                    .build_container_config_for_test()
                    .unwrap()
                    .agent_tool,
                instance.container_agent_identity().unwrap(),
                "{tool}/{detect_as}"
            );
        }
    }

    /// #4205: an archive or trash that completes while the `before_start` hook runs stops the
    /// container come-up, for both the restart and the create branch.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn admitted_container_start_refuses_a_row_dismissed_during_the_hook() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_path = temp.path().join("runtime-calls");
        let absent_path = temp.path().join("container-absent");
        // A stopped `opencode` container (no shared credential mounts to match) unless
        // `absent_path` exists. Bring-up calls are logged and fail, so the launch stops before tmux.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\n\
             case \"$1\" in start|run|create) echo 'permission denied' >&2; exit 1;; image|ps) exit 0;; esac\n\
             if [ \"$1\" = container ] && [ \"$2\" = inspect ]; then\n\
             if [ -e '{absent}' ]; then echo 'Error: No such container: c' >&2; exit 1; fi\n\
             if [ \"$#\" -eq 3 ]; then echo '[{{\"Id\":\"fake\",\"State\":{{\"Running\":false}},\"Mounts\":[]}}]'; exit 0; fi\n\
             case \"$*\" in\n\
             *agent-tool*) ;;\n\
             *sandbox-store-generation*) echo 2 ;;\n\
             *provider-inputs*) echo '[]' ;;\n\
             *State.Running*) echo false ;;\n\
             esac\n\
             exit 0\n\
             fi\n\
             exit 1\n",
            calls = calls_path.display(),
            absent = absent_path.display(),
        );
        for binary in ["docker", "podman", "container"] {
            let path = bin.join(binary);
            std::fs::write(&path, &script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::path_prepended(&bin);

        type Dismiss = (&'static str, fn(&mut Instance), StartBlocked);
        let dismissals: [Dismiss; 2] = [
            ("archive", Instance::archive, StartBlocked::Archived),
            ("trash", Instance::trash, StartBlocked::Trashed),
        ];
        // (label, container present, dismissal; `None` is the control)
        let mut cases = Vec::new();
        for present in [true, false] {
            cases.push((present, None));
            cases.extend(dismissals.iter().map(|d| (present, Some(d))));
        }
        for (present, dismissal) in cases {
            let label = format!(
                "{}-{}",
                if present { "stopped" } else { "create" },
                dismissal.map_or("control", |(name, ..)| name)
            );
            let _ = std::fs::remove_file(&calls_path);
            if present {
                let _ = std::fs::remove_file(&absent_path);
            } else {
                std::fs::write(&absent_path, "").unwrap();
            }
            let ready = temp.path().join(format!("{label}-ready"));
            let release = temp.path().join(format!("{label}-release"));
            let hook = format!(
                ": > {}; while [ ! -e {} ]; do sleep 0.01; done",
                crate::session::environment::shell_escape(&ready.to_string_lossy()),
                crate::session::environment::shell_escape(&release.to_string_lossy()),
            );
            crate::session::config::update_config(|global| {
                global.host_hooks.before_start = vec![hook];
            })
            .unwrap();

            let profile = format!("admit-{label}");
            let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            let mut instance = Instance::new(&label, project.to_str().unwrap());
            instance.tool = "opencode".to_string();
            instance.source_profile = profile.clone();
            instance.sandbox_info = Some(SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "test:latest".to_string(),
                container_name: "admit".to_string(),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            let id = instance.id.clone();
            storage
                .update(|instances, _groups| {
                    instances.push(instance.clone());
                    Ok(())
                })
                .unwrap();

            let launch =
                std::thread::spawn(move || instance.start_container_terminal_with_size(None));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(ready.exists(), "{label}: the hook never ran");
            if let Some((_, dismiss, _)) = dismissal {
                let _lock = storage.acquire_instance_lifecycle_lock(&id).unwrap();
                storage
                    .update(|instances, _groups| {
                        dismiss(instances.iter_mut().find(|row| row.id == id).unwrap());
                        Ok(())
                    })
                    .unwrap();
            }
            std::fs::write(&release, "").unwrap();
            let error = launch
                .join()
                .unwrap()
                .expect_err("the fake runtime fails every bring-up");

            let calls = std::fs::read_to_string(&calls_path).unwrap_or_default();
            let brought_up = calls.lines().any(|line| {
                ["start ", "run ", "create "]
                    .iter()
                    .any(|v| line.starts_with(v))
            });
            let case = format!("{label}: {error:#}\n{calls}");
            match dismissal {
                Some((_, _, blocked)) => {
                    assert!(!brought_up, "{case}");
                    assert_eq!(
                        error.downcast_ref::<StartBlocked>(),
                        Some(blocked),
                        "{case}"
                    );
                    let row = storage
                        .load()
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == id)
                        .unwrap();
                    assert_eq!(row.ensure_startable().unwrap_err(), *blocked, "{case}");
                }
                None => assert!(brought_up, "{case}"),
            }
        }
    }

    /// Installs a declaration for `sidecario` whose capture comes from the plugin's own
    /// extension writing the hook sidecar.
    fn install_extension_sidecar_plugin() {
        let manifest = r#"
id = "acme.sidecar"
name = "Sidecar"
version = "1.0.0"
api_version = 34
[[agent_integrations]]
tool = "sidecario"
command = "sidecario"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--continue"
[agent_integrations.launch.capture]
backend = "extension_sidecar"
host = "pane_scoped"
sandbox = "pane_scoped"
"#;
        let dir = crate::plugin::plugins_dir().unwrap().join("acme.sidecar");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            config.plugins.insert(
                "acme.sidecar".into(),
                crate::session::PluginConfig {
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: Vec::new(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: Default::default(),
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..crate::session::PluginConfig::default()
                },
            );
        })
        .unwrap();
        crate::plugin::reload_registry();
    }

    /// A launch that keeps the user's explicit pin keeps rejecting the conversation its own
    /// publisher reports, so an extension launch on an image without `jq` still hands
    /// ownership back to its publisher and the pin is consumed.
    #[test]
    #[serial_test::serial]
    fn a_sandboxed_extension_launch_consumes_its_pin_without_jq() {
        let temp = tempfile::TempDir::new().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _home = crate::session::test_support::isolate_home(temp.path());
        install_extension_sidecar_plugin();

        let profile = "extension-launch-pin";
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(profile);
        let sid = "9c2f5b1a-7d3e-4f80-9a41-2b6c8d0e5f13";
        let mut inst = sandboxed_instance("sidecario");
        inst.command = "sidecario".into();
        inst.source_profile = profile.into();
        inst.resume_intent = crate::session::ResumeIntent::Use(sid.into());
        let expected = inst.conversation_state();
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();

        let mut live = inst.clone();
        live.set_agent_conversation(Some(sid.into()), None, None);
        live.identity_publisher_launched =
            live.identity_publisher_launched_from(true, true, || false);
        assert_eq!(
            live.persist_session_id_with_storage(&storage, &expected),
            crate::session::instance::SidPersistOutcome::Published
        );
        let row = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == inst.id)
            .unwrap();
        assert_eq!(row.agent_session_id.as_deref(), Some(sid));
        assert_eq!(
            row.resume_intent,
            crate::session::ResumeIntent::Default,
            "the pin is consumed once the launch publishes its own conversation"
        );
    }
}
