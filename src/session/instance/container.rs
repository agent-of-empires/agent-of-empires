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
//! - A come-up that has to mint again gates again, with the admission's agent and request
//!   environment kept on the row ([`LaunchAdmission`]), before any destructive step.
//! - A restart resolves the hook first, before the title and lifecycle locks and before it
//!   stops or discards anything, wanting [`RESTART_RESOLUTION_MARGIN`] of life left. Under the
//!   locks it re-checks strictly and runs no hook.
//! - The secret lives in memory only. Deleting, trashing or archiving the session, or
//!   removing the hook, scrubs the slot ([`forget_before_start_resolution`]), and a
//!   resolver that finds the tombstone drops its result. Copies the launch makes are dropped
//!   with their owners, not scrubbed.
//! - Hook errors are [`BeforeStartHookError`]: fixed words, never the command or output.

use super::*;
use crate::session::sandbox_login::LaunchAuth;
use crate::session::unmounted_store::{self, run_container_script};
use crate::session::{SandboxRefusal, SessionStore, Storage};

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

/// Links each target, path pair of its arguments.
fn home_link_script(created: bool) -> String {
    let test = if created {
        ""
    } else {
        r#"[ -e "$2" ] || [ -L "$2" ] || "#
    };
    format!(r#"while [ $# -gt 1 ]; do {test}ln -sfn "$1" "$2" || exit 1; shift 2; done"#)
}

/// Make `config.home_links` in the container. A new container's image may ship the file, so
/// its links replace whatever is there; a reused one keeps what it has, be it a mount or a
/// file the agent put in the link's place. None is made under a mount the container really has,
/// whatever `config` says: there it would replace the user's own file on the host.
fn link_home_files(
    container: &containers::DockerContainer,
    config: &crate::containers::ContainerConfig,
    created: bool,
) -> Result<()> {
    if config.home_links.is_empty() {
        return Ok(());
    }
    let mounts = container
        .inspect()?
        .context("the container runtime did not report the mounts")?
        .bind_mounts;
    let mut paths = Vec::new();
    for link in &config.home_links {
        match mounts
            .iter()
            .find(|mount| Path::new(&link.path).starts_with(&mount.container_path))
        {
            Some(mount) => tracing::warn!(target: "containers.runtime", name = %container.name,
                path = %link.path, mount = %mount.container_path, host = %mount.host_path,
                "a mount covers this home file, so the agent uses the mount's file instead of the one AoE maintains"),
            None => paths.extend([link.target.as_str(), link.path.as_str()]),
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    let output = run_container_script(container, &home_link_script(created), &paths)?;
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// The next step for a launch whose home files could not be linked.
const LINK_FAILURE_STEP: &str =
    "The agent was not started. Start the session again. If this repeats, check \
    that the sandbox image has `ln` and lets its user write to /root.";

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
    request_env: Vec<(String, String)>,
}

impl std::fmt::Debug for LaunchAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchAdmission")
            .field("agent", &self.agent)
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

    /// Every container the stored row names, with the runtime that was asked for it. A launch
    /// record counts whatever the container id says: a recovered launch stores no id. A pin does
    /// not beside another id: only a launch stores one, after it checked the pinned container.
    fn recorded_containers(&self) -> Vec<(&containers::RuntimeExecutionSnapshot, &str)> {
        let id = self
            .sandbox_info
            .as_ref()
            .and_then(|sandbox| sandbox.container_id.as_ref());
        let pinned = self
            .sandbox_pin
            .as_ref()
            .filter(|pin| id.is_none_or(|id| *id == pin.container_id))
            .map(|pin| (&pin.runtime, pin.container_id.as_str()));
        let unborn = self
            .native_birth_checkpoint
            .as_ref()
            .and_then(|checkpoint| checkpoint.sandbox_launch.as_ref());
        let handed_off = self
            .terminal_handoff
            .as_ref()
            .and_then(|handoff| handoff.launch.as_ref())
            .and_then(|launch| launch.sandbox_launch.as_ref());
        let launched = [self.sandbox_launch.as_ref(), unborn, handed_off]
            .into_iter()
            .flatten()
            .map(|launch| (&launch.container.runtime, launch.container.id.as_str()));
        let active = self
            .active_execution
            .as_ref()
            .and_then(|execution| execution.container.as_ref())
            .map(|container| (&container.runtime, container.id.as_str()));
        let older = self
            .older_sandbox_pins
            .iter()
            .map(|pin| (&pin.runtime, pin.container_id.as_str()));
        pinned
            .into_iter()
            .chain(active)
            .chain(launched)
            .chain(older)
            .collect()
    }

    /// Every recorded container, on its saved endpoint and by its exact ID. A runtime without
    /// a record falls back to the session's name. Apple also retains its legacy name lookup:
    /// its containers may hold the only copy of the conversation.
    pub fn sandbox_containers(&self) -> Vec<DockerContainer> {
        let records = self.recorded_containers();
        let mut found: Vec<DockerContainer> = Vec::new();
        let mut runtimes = Vec::new();
        for (snapshot, id) in &records {
            if id.is_empty() {
                continue;
            }
            if !found.iter().any(|other| {
                other.name == *id && other.runtime().recorded_route() == Some(snapshot)
            }) {
                found.push(DockerContainer::recorded(snapshot, id));
            }
        }
        // An older AoE stored no record, but Apple Container's id is the name.
        let sandbox = self.sandbox_info.as_ref();
        let named = sandbox.is_some_and(|sandbox| {
            sandbox.container_id.as_deref() == Some(&DockerContainer::generate_name(&self.id))
        });
        if records.is_empty() && named {
            runtimes.push(containers::ContainerRuntime::apple_container());
        }
        runtimes.extend(sandbox.map(|sandbox| sandbox.runtime()));
        runtimes.push(containers::get_container_runtime());
        for runtime in runtimes {
            let container = DockerContainer::new(&self.id, "", runtime);
            let known = found.iter().any(|other| {
                let other_runtime = other.runtime();
                other_runtime.kind == container.runtime().kind
                    && (!other_runtime.file_mount_drops_directory()
                        || !other_runtime.is_recorded()
                        || (other.name == container.name && other_runtime.is_installed()))
            });
            if !known {
                found.push(container);
            }
        }
        found
    }

    /// The Apple containers of [`Self::sandbox_containers`] on record, each with the runtime
    /// that was asked for it.
    pub fn recorded_apple_containers(&self) -> Vec<super::SandboxPin> {
        self.sandbox_containers()
            .iter()
            .filter(|container| container.runtime().kind == containers::RuntimeKind::AppleContainer)
            .filter_map(DockerContainer::recorded_pin)
            .collect()
    }

    /// The container to stop, watch or clean up in: the first of [`Self::sandbox_containers`]
    /// on a runtime that is installed. Not for a check of what a container holds.
    pub fn sandbox_container(&self) -> DockerContainer {
        let mut containers = self.sandbox_containers();
        let reachable = containers
            .iter()
            .position(|container| container.runtime().is_installed());
        containers.swap_remove(reachable.unwrap_or(0))
    }

    /// The container the agent's last launch ran in, preferring its active execution.
    pub(crate) fn agent_container(&self) -> Option<&containers::ContainerExecutionSnapshot> {
        match (&self.active_execution, &self.sandbox_launch) {
            (Some(active), _) => active.container.as_ref(),
            (None, launch) => launch.as_ref().map(|launch| &launch.container),
        }
    }

    /// Refuses when removing the session's containers would delete the only copy of its
    /// conversation. Returns the containers it checked: an automatic removal removes only those,
    /// because the runtime setting may change before the next [`Self::sandbox_containers`].
    pub fn ensure_sandbox_removable(&self) -> Result<Vec<DockerContainer>, SandboxRefusal> {
        let containers = self.sandbox_containers();
        for container in &containers {
            unmounted_store::ensure_removable(container, &self.id)?;
        }
        Ok(containers)
    }

    /// Removes every container of the session, unchecked: for a removal the user asked for.
    /// A missing nonconfigured runtime or recorded Apple program does not hold it up.
    pub fn remove_sandbox_containers(
        &self,
        remove: impl Fn(&DockerContainer) -> containers::Teardown,
    ) -> containers::Teardown {
        use containers::{error::DockerError, Teardown};
        let configured = containers::get_container_runtime().kind;
        containers::remove_each(&self.sandbox_containers(), |container| {
            match remove(container) {
                Teardown::Failed(DockerError::NotInstalled)
                    if (container.runtime().file_mount_drops_directory()
                        && container.runtime().is_recorded())
                        || container.runtime().kind != configured =>
                {
                    self.left_behind(container, &DockerError::NotInstalled)
                }
                outcome => outcome,
            }
        })
    }

    /// Discards `containers` for a launch on `runtime`. A failure stops it only where the launch
    /// could reuse the container.
    pub fn discard_sandbox_containers_for(
        &self,
        containers: &[DockerContainer],
        runtime: &containers::ContainerRuntime,
    ) -> containers::Teardown {
        use containers::{error::DockerError, Teardown};
        let launched = self.launch_uses(runtime);
        // Another Apple route may fail only when the launch's own container is removed here too.
        let removes_launched = containers.iter().any(&launched);
        containers::remove_each(containers, |container| match container.discard() {
            Teardown::Failed(error)
                if container.runtime().kind != runtime.kind
                    || (container.runtime().file_mount_drops_directory()
                        && container.runtime().is_recorded()
                        && matches!(error, DockerError::NotInstalled))
                    || (removes_launched && !launched(container)) =>
            {
                self.left_behind(container, &error)
            }
            outcome => outcome,
        })
    }

    /// Whether a launch on `runtime` uses this container's full execution route, not merely
    /// its endpoint and ID. Cleanup needs the configured fallback when a saved CLI is missing.
    pub(super) fn launch_uses(
        &self,
        runtime: &containers::ContainerRuntime,
    ) -> impl Fn(&DockerContainer) -> bool {
        let name = DockerContainer::generate_name(&self.id);
        let kind = runtime.kind;
        let records = self.recorded_containers();
        let has_records = records
            .iter()
            .any(|(snapshot, _)| snapshot.runtime().kind == kind);
        let route = (runtime.file_mount_drops_directory() || has_records)
            .then(|| containers::RuntimeExecutionSnapshot::capture(runtime).ok())
            .flatten();
        let id = route.as_ref().and_then(|route| {
            if runtime.file_mount_drops_directory() {
                Some(name.clone())
            } else if records.iter().any(|(saved, _)| *saved == route) {
                DockerContainer::recorded(route, &name).id().ok()
            } else {
                None
            }
        });
        move |container| {
            container.runtime().kind == kind
                && match container.runtime().recorded_route() {
                    Some(saved) => {
                        Some(saved) == route.as_ref() && Some(&container.name) == id.as_ref()
                    }
                    None => container.name == name,
                }
        }
    }

    /// Refuses automatic reuse or replacement outside the recorded Docker/Podman identity.
    /// Explicit Recreate includes the configured target before clearing its records.
    pub fn ensure_sandbox_launch_target_matches(
        &self,
        runtime: &containers::ContainerRuntime,
    ) -> Result<()> {
        use containers::error::DockerError;

        // Apple has its own only-copy and route admission; keep those refusals unchanged.
        if runtime.file_mount_drops_directory() {
            return Ok(());
        }
        let records = self.recorded_containers();
        if !records
            .iter()
            .any(|(snapshot, id)| !id.is_empty() && snapshot.runtime().kind == runtime.kind)
        {
            return Ok(());
        }
        let route = containers::RuntimeExecutionSnapshot::capture(runtime)?;
        let selected = DockerContainer::recorded(&route, &DockerContainer::generate_name(&self.id));
        let id = match selected.id() {
            Ok(id) => id,
            Err(DockerError::ContainerNotFound(_)) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        // Execution details such as cwd do not change the Docker/Podman target's identity.
        if records.iter().any(|(snapshot, saved_id)| {
            snapshot.kind == route.kind && snapshot.endpoint == route.endpoint && *saved_id == id
        }) {
            return Ok(());
        }
        Err(SandboxRefusal(
            "The current container setup reaches a different container from the one saved for this Session. AoE cannot safely reuse or replace it. Restore the previous container setup, or use Recreate container in the web dashboard to replace both containers."
                .to_owned(),
        )
        .into())
    }

    fn left_behind(
        &self,
        container: &DockerContainer,
        error: &containers::error::DockerError,
    ) -> containers::Teardown {
        tracing::warn!(target: "containers.runtime", session = %self.id, name = %container.name, %error,
            "left the old sandbox container behind");
        containers::Teardown::AlreadyGone
    }

    /// Drops every record of the session's container once it was discarded on purpose. Records
    /// that are only missing or disagree keep counting, see [`Self::recorded_containers`].
    pub(crate) fn forget_sandbox_container(&mut self) {
        self.sandbox_pin = None;
        self.older_sandbox_pins.clear();
        self.sandbox_launch = None;
        if let Some(checkpoint) = self.native_birth_checkpoint.as_mut() {
            checkpoint.sandbox_launch = None;
        }
        let handoff = self.terminal_handoff.as_mut();
        if let Some(launch) = handoff.and_then(|handoff| handoff.launch.as_mut()) {
            launch.sandbox_launch = None;
        }
        if let Some(sandbox) = self.sandbox_info.as_mut() {
            sandbox.container_id = None;
        }
    }

    /// [`Self::forget_sandbox_container`], also in the store.
    pub(super) fn forget_discarded_container(&mut self, store: &dyn SessionStore) -> Result<()> {
        self.forget_sandbox_container();
        store.commit_metadata(&mut |rows, _| {
            if let Some(row) = rows.iter_mut().find(|row| row.id == self.id) {
                row.forget_sandbox_container();
            }
            Ok(())
        })
    }

    /// Clears the record of a launch the row no longer describes, but keeps its Apple container
    /// on record.
    pub(super) fn retire_sandbox_launch(&mut self) {
        let Some(launch) = self.sandbox_launch.take() else {
            return;
        };
        let container = launch.container;
        if container.runtime.runtime().file_mount_drops_directory() {
            if let Some(sandbox) = self.sandbox_info.as_mut() {
                sandbox.container_id = Some(container.id.clone());
            }
            self.sandbox_pin = Some(super::SandboxPin {
                runtime: container.runtime,
                container_id: container.id,
            });
        }
    }

    /// The pin of the container this row names, if it has one.
    pub(crate) fn current_sandbox_pin(&self) -> Option<&super::SandboxPin> {
        let id = self.sandbox_info.as_ref()?.container_id.as_deref();
        self.sandbox_pin
            .as_ref()
            .filter(|pin| id == Some(pin.container_id.as_str()))
    }

    /// Takes the container `built` launches in. Its launch checked every older one.
    pub fn adopt_built_sandbox(&mut self, built: &Self) {
        self.sandbox_info.clone_from(&built.sandbox_info);
        self.sandbox_pin.clone_from(&built.sandbox_pin);
        self.older_sandbox_pins.clear();
        self.sandbox_launch.clone_from(&built.sandbox_launch);
    }

    /// Refuses a launch while a container it does not reach holds, or may hold, the only copy.
    fn ensure_no_only_copy_elsewhere(
        &self,
        previous: &[DockerContainer],
        launch: &DockerContainer,
        no_stop: bool,
    ) -> Result<(), SandboxRefusal> {
        let runtime = launch.runtime();
        // A successful lookup on another Apple route proves only that the name is in use there.
        let selected_route = (runtime.file_mount_drops_directory()
            && previous.iter().any(|container| {
                container.name == launch.name && container.runtime().is_recorded()
            }))
        .then(|| containers::RuntimeExecutionSnapshot::capture(runtime).ok())
        .flatten();
        previous
            .iter()
            .filter(|container| {
                container.runtime().kind != runtime.kind
                    || container.runtime().recorded_route().is_some_and(|saved| {
                        container.name != launch.name || selected_route.as_ref() != Some(saved)
                    })
            })
            .try_for_each(|container| {
                if no_stop {
                    unmounted_store::ensure_removable(container, &self.id)
                } else {
                    unmounted_store::ensure_replaceable(container, &self.id)
                }
            })
    }

    fn move_sandbox_store_in(
        &self,
        store: &dyn SessionStore,
        container: &DockerContainer,
    ) -> Result<bool> {
        if container.is_running()? {
            return Ok(false);
        }
        // The move removes the stopped container.
        unmounted_store::ensure_removable(container, &self.id)?;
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
    /// container is recreated outside this session's launch path. A launch record of another
    /// container is older, and that one was checked before this one was picked.
    fn refresh_container_id(&mut self, container: &containers::DockerContainer) -> Result<()> {
        if let Some(sandbox) = self.sandbox_info.as_mut() {
            let id = container.id()?;
            // The container's own record, read by the ID stored beside it.
            sandbox.workspace_root_identity = container.workspace_root_identity(&id)?;
            self.sandbox_pin = container.pin(&id, self.sandbox_pin.as_ref(), None);
            self.sandbox_launch
                .take_if(|launch| launch.container.id != id);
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
        container: &containers::DockerContainer,
        config: &crate::containers::ContainerConfig,
        command: &str,
        session_config: &crate::session::config::SessionConfig,
    ) -> Result<()> {
        self.identity_publisher_launched = self.identity_publisher_launched_from(
            config.identity_publisher_installed,
            identity_publisher_mount_matches(container, config)?,
            || hook_runtime_available(container),
        );
        if let Err(error) = link_home_files(container, config, false) {
            tracing::warn!(target: "containers.runtime", session = %self.id, name = %container.name,
                error = %format_args!("{error:#}"), "could not link the home files in a reused container");
            return Err(SandboxRefusal(format!(
                "The agent's settings could not be connected to the sandbox. Nothing was deleted. {LINK_FAILURE_STEP}"
            ))
            .into());
        }
        self.sandbox_notice = match unmounted_store::find(container) {
            Ok(found) => Some(found.map(|found| found.notice(container, &self.id))),
            Err(error) => {
                tracing::warn!(target: "containers.runtime", session = %self.id, name = %container.name,
                    error = %format_args!("{error:#}"), "could not check whether the agent store is mounted");
                None
            }
        };
        self.refresh_container_id(container)?;
        self.reconcile_container_workdir(container);
        container_config::ensure_folder_trust_config_for_active_agent(
            &self.tool,
            Some(command),
            session_config,
            &self.id,
            &self.container_workdir(),
            self.is_yolo_mode(),
        )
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
        let guard = self.is_structured();
        self.ensure_container_guarded(store, cancel, launch_generation, run_hook, guard, false)
    }

    /// Prepares an auxiliary shell's container without stopping the agent that may use it.
    /// Keep the row's view and reconciliation rules: this is not a destination preflight.
    pub(super) fn ensure_container_for_terminal_in(
        &mut self,
        store: &dyn SessionStore,
        cancel: &tokio_util::sync::CancellationToken,
        launch_generation: Option<u64>,
        run_hook: impl BeforeStartHook,
    ) -> Result<(containers::DockerContainer, bool)> {
        let guard = self.is_structured();
        self.ensure_container_guarded(store, cancel, launch_generation, run_hook, guard, true)
    }

    fn ensure_container_guarded(
        &mut self,
        store: &dyn SessionStore,
        cancel: &tokio_util::sync::CancellationToken,
        launch_generation: Option<u64>,
        mut run_hook: impl BeforeStartHook,
        acp_workspace_guard: bool,
        no_stop: bool,
    ) -> Result<(containers::DockerContainer, bool)> {
        let no_stop = no_stop || self.terminal_destination_preflight;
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
        let previous = self.sandbox_containers();
        let sandbox = self
            .sandbox_info
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Cannot ensure container for non-sandboxed session"))?;
        // The pull below needs the image after reconciliation borrows `self` mutably.
        let image = sandbox.image.clone();
        let container = DockerContainer::new(
            &self.id,
            &image,
            global_config.sandbox.container_runtime.into(),
        );
        self.ensure_sandbox_launch_target_matches(container.runtime())?;
        self.ensure_no_only_copy_elsewhere(&previous, &container, no_stop)?;
        if let Some(sandbox) = &mut self.sandbox_info {
            sandbox.container_runtime = Some(global_config.sandbox.container_runtime);
        }
        // A come-up resolves its `before_start` environment, and gates on it again if it has
        // to mint, before any destructive step below (store move, container removal, image
        // pull): a refusal then leaves everything as it was. A running container comes up
        // nothing and leaves the session's resolution alone.
        self.before_start_minted_for_launch = false;
        if self.launch_admission.is_some()
            && !launch_config.profile.host_hooks.before_start.is_empty()
            && !container.is_running()?
        {
            self.ensure_before_start_env(true, &launch_config, &mut run_hook)?;
            self.ensure_sandbox_launch_target_matches(container.runtime())?;
            self.before_start_minted_for_launch = true;
        }
        // Migration takes the transition lock exclusively, before the shared guard below.
        if self.sandbox_store_move_pending() {
            // The move may reap a stopped container, so refuse a conflicting mount first.
            if acp_workspace_guard && container.exists()? && !container.is_running()? {
                self.ensure_planned_mount_is_project(&launch_config)?;
            }
            if self.move_sandbox_store_in(store, &container)? {
                self.reconcile_from_store(store)?;
            }
        }
        let mut launch_locks = launch_generation
            .map(|generation| self.reacquire_launch_locks_after_hooks(store, generation, Ok(())))
            .transpose()?;
        self.warn_legacy_agent_config_mounts(profile_config);
        let mut transition_lock = self.container_transition_lock()?;
        // A container built for another agent mounts that agent's config.
        // Decide on the disk row and a resolved profile: a stale in-memory copy
        // or a defaulted config would remove a valid container. A failed reload
        // still permits reuse, never removal.
        if container.exists()? {
            let reloaded = self.try_reconcile_from_store(store);
            self.ensure_sandbox_launch_target_matches(container.runtime())?;
            if container.agent_tool_matches(&self.container_agent_identity()?)? == Some(false) {
                reloaded.context(
                    "cannot confirm the session's tool before removing its sandbox container",
                )?;
                if no_stop {
                    unmounted_store::ensure_removable(&container, &self.id)?;
                } else {
                    unmounted_store::ensure_replaceable(&container, &self.id)?;
                }
                tracing::info!(
                    target: "containers.runtime",
                    session = %self.id,
                    "removing sandbox container built for another tool; it will be recreated"
                );
                if no_stop && container.is_running()? {
                    return Err(DestinationContainerDeferred.into());
                }
                if acp_workspace_guard {
                    self.ensure_planned_mount_is_project(&launch_config)?;
                }
                checkpoint()?;
                container.remove(true)?;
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
        // Fence native content around runtime effects, not reentrant hooks.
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
                instance.ensure_sandbox_launch_target_matches(
                    &global_config.sandbox.container_runtime.into(),
                )?;
                store.check_available()
            },
        );

        if container.is_running()? {
            if acp_workspace_guard {
                self.ensure_container_mounts_project(&container)?;
            }
            if self.sandbox_store_generation >= container_config::CURRENT_SANDBOX_STORE_GENERATION
                && container.sandbox_store_generation_matches()? == Some(false)
            {
                unmounted_store::ensure_removable(&container, &self.id)?;
                anyhow::bail!(
                    "running sandbox {} uses a legacy store generation; stop it before relaunch",
                    self.id
                );
            }
            // Already up: not a come-up, so don't re-mint. Fill lazily only if a
            // fresh process attached to a running container with no values yet.
            self.ensure_before_start_env(false, &launch_config, &mut scoped_hook)?;
            if self.sandbox_store_generation < container_config::CURRENT_SANDBOX_STORE_GENERATION {
                self.refresh_container_id(&container)?;
                self.reconcile_container_workdir(&container);
                return Ok((container, false));
            }
            // Still rotating the copy in its store.
            if self.predates_shared_credential(&container, &command, &profile_config.session)? {
                unmounted_store::ensure_removable(&container, &self.id)?;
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
            let config = self.build_container_config_with(&launch_config, fold)?;
            self.finish_container_reuse(&container, &config, &command, &profile_config.session)?;
            return Ok((container, false));
        }

        if self.sandbox_store_generation < container_config::CURRENT_SANDBOX_STORE_GENERATION {
            anyhow::bail!(
                "sandbox store transition is pending for {}; stop the other sandboxed sessions sharing this agent's store, then relaunch it or run `aoe migrate`",
                self.id
            );
        }

        let mut recreate = false;
        if container.exists()? {
            if container.sandbox_store_generation_matches()? == Some(false) {
                unmounted_store::ensure_removable(&container, &self.id)?;
                if acp_workspace_guard {
                    self.ensure_planned_mount_is_project(&launch_config)?;
                }
                checkpoint()?;
                container.remove(false)?;
            } else {
                // Restart of a stopped container is a come-up: refresh so a
                // short-lived token is re-minted.
                self.ensure_before_start_env(true, &launch_config, &mut scoped_hook)?;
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
                // refreshes.
                recreate = container.shared_credential_mounts_match(&config)? == Some(false);
                if recreate {
                    unmounted_store::ensure_removable(&container, &self.id)?;
                    if acp_workspace_guard {
                        self.ensure_config_mounts_project(&config)?;
                    }
                    checkpoint()?;
                    container.remove(false)?;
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
                    self.finish_container_reuse(
                        &container,
                        &config,
                        &command,
                        &profile_config.session,
                    )?;
                    return Ok((container, false));
                }
            }
        }

        // Pulls only a missing image, aborting when the start is cancelled. A create
        // that asks for the latest image force-pulls earlier, before its hooks.
        checkpoint()?;
        let used_image =
            containers::ContainerRuntime::from(global_config.sandbox.container_runtime)
                .ensure_image(
                    &image,
                    launch_config.sandbox().picks_automatic_image(&image),
                    cancel,
                )?;
        checkpoint()?;
        // The automatic image may have fallen back to its minor tag; record
        // what the container actually runs.
        let container = if used_image == image {
            container
        } else {
            if let Some(sandbox) = self.sandbox_info.as_mut() {
                sandbox.image = used_image.clone();
            }
            DockerContainer::new(
                &self.id,
                &used_image,
                global_config.sandbox.container_runtime.into(),
            )
        };

        // Mint before building the container config so the docker-run env also
        // carries the values (leak-safe via the inherit path in run_create).
        // A container just removed for its credential mount was minted above.
        if !recreate {
            self.ensure_before_start_env(true, &launch_config, &mut scoped_hook)?;
        }
        // A `before_start` hook may have reloaded the row, which records the
        // requested image again.
        if let Some(sandbox) = self.sandbox_info.as_mut() {
            sandbox.image = used_image;
        }
        // No earlier container is left to mount a trust record this launch cannot clear.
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
        container.remove_stranded_named_ignore_volumes(&self.id, &stranded);
        container_config::place_shadowed_credential_mountpoints(&config);
        checkpoint()?;
        // Held across create so the inode cannot be freed and reused meanwhile.
        let root_before = Self::open_workspace_root(&config);
        config.workspace_root_identity = root_before.as_ref().map(|(_, identity)| *identity);
        let (container_id, created) = container.create(&config)?;
        self.sandbox_notice = Some(None);
        if let Err(error) = link_home_files(&container, &config, created) {
            tracing::warn!(target: "containers.runtime", session = %self.id, id = %container_id, created,
                error = %format_args!("{error:#}"), "could not link the home files in the sandbox container");
            // Kept, the next launch would reuse it without the agent's settings.
            if created {
                if let Err(cleanup) = container.remove_created(&container_id) {
                    tracing::warn!(target: "containers.runtime", session = %self.id, id = %container_id,
                        error = %cleanup, "could not remove the unlinked sandbox container");
                    return Err(SandboxRefusal(
                        "The sandbox could not be set up, and its new container could not be removed. The agent was \
                         not started. Your conversation is not in that container. Open this session's menu in the web \
                         dashboard and choose More > Recreate container."
                            .to_owned(),
                    )
                    .into());
                }
            }
            return Err(SandboxRefusal(format!(
                "The sandbox could not be set up. {LINK_FAILURE_STEP}"
            ))
            .into());
        }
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

        self.sandbox_pin = container.pin(&container_id, None, Some(&config));
        // Every older container was checked above, and nothing ran in this one yet.
        self.sandbox_launch = None;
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

    fn container_agent_identity(&self) -> Result<String> {
        container_config::container_agent_identity(
            &self.tool,
            Some(&self.get_tool_command()),
            &self.source_profile,
        )
        .context("cannot resolve the session's agent to check its sandbox container")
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
            launch_agent,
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
    /// [`BeforeStartHookError`]. The target agent and request environment stay on the row for
    /// the come-up of the same launch.
    pub fn ensure_sandbox_launchable_for(
        &mut self,
        store: &dyn SessionStore,
        launch_agent: Option<&str>,
        request_env: &[(String, String)],
        run_hook: &mut impl BeforeStartHook,
    ) -> anyhow::Result<()> {
        let config = store.launch_configuration(Path::new(&self.project_path))?;
        self.launch_admission = Some(LaunchAdmission {
            agent: launch_agent.map(str::to_string),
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
        self.ensure_sandbox_launchable_for(store, None, &[], &mut Self::mint_before_start_env)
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
            containers::ContainerRuntime::from(config.global.sandbox.container_runtime).kind,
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
    /// provider pick, which a container built for an earlier pick does not reflect yet.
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
            provider: self.agent_provider.clone(),
            before_start_env: hook_env,
            ..sandbox.clone()
        };
        let mut env =
            crate::session::environment::collect_environment(launch_config.sandbox(), &sandbox);
        // A structured launch also forwards the request's `provider_env` and the adapter's
        // allowlisted host variables (an API key or token the daemon has set), after the
        // sandbox environment has claimed its own; the launch's own resolution decides which
        // of them cross, so this sees what the launch will run with.
        if self.runtime == View::Structured {
            let agent = launch_agent
                .or(self.agent_name.as_deref())
                .unwrap_or(&self.tool);
            // The launch resolves profile and repository settings, so admission does too.
            let resolved;
            let session = match repo_session {
                Some(session) => session,
                None => {
                    resolved =
                        crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                            profile,
                            std::path::Path::new(&self.project_path),
                        )
                        .session;
                    &resolved
                }
            };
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
        self.reconcile_container_workdir(&self.sandbox_container());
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

    #[cfg(any(test, debug_assertions))]
    pub(super) fn build_container_config_for_test(
        &self,
    ) -> Result<crate::containers::ContainerConfig> {
        let config = crate::session::storage::local_launch_configuration(
            &self.effective_profile(),
            self.repo_config_path(),
        );
        self.build_container_config(&config)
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

        container_config::build_container_config(
            &self.project_path,
            sandbox,
            container_config::ContainerAgentSelection::new(
                &self.tool,
                Some(&self.get_tool_command()),
            )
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
        let mounted = match inspected {
            Some(inspected) => self.inspected_workspace_source(&container, &inspected),
            None => self.planned_workspace_source(&launch_config)?,
        };
        self.ensure_mount_source_is_project(mounted)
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
            self.ensure_mount_source_is_project(
                self.inspected_workspace_source(container, &inspected),
            )?;
        }
        Ok(())
    }

    /// Where an existing container mounts the workspace, at the workdir it runs with.
    fn inspected_workspace_source(
        &self,
        container: &DockerContainer,
        inspected: &containers::InspectedContainer,
    ) -> Option<std::path::PathBuf> {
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
        let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if resolved(&mounted) != resolved(project) {
            anyhow::bail!(
                "the workspace {} is mounted from {} instead (check `extra_volumes`); \
                 correct it first, since recreating the container with the same mount fails the same way",
                project.display(),
                mounted.display(),
            );
        }
        Ok(())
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

    /// The come-up's values: the consumed resolution, or a mint gated again.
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
                    return Ok(());
                }
                Some(mut stale) => scrub(&mut stale.env),
                None => {}
            }
            run_hook.run(this, config)?;
            if let Some(admission) = this.launch_admission.clone() {
                let minted = this
                    .sandbox_info
                    .as_ref()
                    .map(|sandbox| sandbox.before_start_env.clone())
                    .unwrap_or_default();
                let gate = this.sandbox_login_gate_with(
                    config,
                    None,
                    admission.agent.as_deref(),
                    &admission.request_env,
                    minted,
                );
                this.admission_result(gate)?;
            }
            Ok(())
        });
        self.settled(run_hook, come_up)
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
            container_runtime: None,
        });
        inst
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn recorded_container_cleanup_keeps_endpoint_and_id() {
        use crate::containers::{ContainerExecutionSnapshot, ContainerRuntime, Teardown};
        use crate::session::{test_support, ContainerRuntimeName as Name, SandboxPin};

        for (kind, binary, route_key, runtime) in [
            (
                Name::Docker,
                "docker",
                "DOCKER_HOST",
                ContainerRuntime::docker(),
            ),
            (
                Name::Podman,
                "podman",
                "CONTAINER_HOST",
                ContainerRuntime::podman(),
            ),
        ] {
            let home = test_support::isolate_app_dir();
            crate::session::config::update_config(|c| c.sandbox.container_runtime = kind).unwrap();
            let root = home.path();
            for endpoint in ["saved", "ambient"] {
                std::fs::create_dir(root.join(endpoint)).unwrap();
            }
            let script = format!(
                r#"#!/bin/sh
root='{}'
endpoint=${{{route_key}}}
case "$endpoint" in
  unix:///saved.sock) state="$root/saved" ;;
  unix:///ambient.sock) state="$root/ambient" ;;
  *) exit 2 ;;
esac
printf '%s|%s\n' "$endpoint" "$*" >> "$root/calls"
printf '%s|%s|%s\n' "$endpoint" "$PWD" "$*" >> "$root/execution-calls"
[ "$1 $2" = 'container inspect' ] && shift
for id in "$@"; do :; done
case "$1" in
  inspect|stop|rm)
    [ "$id" = "$(cat "$root/name")" ] && id=$(cat "$state/name")
    [ -f "$state/$id" ] || {{ echo 'Error: No such container' >&2; exit 1; }} ;;
esac
case "$1" in
  info) echo true ;;
  inspect)
    case "$*" in
      *'.State.Running'*) cat "$state/$id" ;;
      *'.Config.Entrypoint'*) echo 'null|false|null|0' ;;
      *) echo "$id" ;;
    esac ;;
  stop) echo false > "$state/$id" ;;
  rm) rm "$state/$id" ;;
  volume) : ;;
  *) exit 2 ;;
esac
"#,
                root.display()
            );
            let _path = test_support::install_login_shell_path_command(root, binary, &script);
            let _ambient = test_support::EnvGuard::set(&[(route_key, "unix:///ambient.sock")])
                .and_unset(&["DOCKER_CONTEXT", "CONTAINER_CONNECTION"]);
            let mut saved = {
                let _route = test_support::EnvGuard::set(&[(route_key, "unix:///saved.sock")]);
                containers::RuntimeExecutionSnapshot::capture(&runtime).unwrap()
            };
            // Model a launch before the Daemon's cwd changed, without process-wide chdir.
            let saved_cwd = root.join("saved").canonicalize().unwrap();
            saved.cwd = saved_cwd.clone();
            let mut row = sandboxed_instance("claude");
            let name = DockerContainer::generate_name(&row.id);
            std::fs::write(root.join("name"), &name).unwrap();
            std::fs::write(root.join("saved/name"), "saved-id").unwrap();
            std::fs::write(root.join("ambient/name"), "unrelated-id").unwrap();
            row.sandbox_info.as_mut().unwrap().container_id = Some("saved-id".into());
            row.sandbox_info.as_mut().unwrap().container_runtime = Some(kind);
            let pin = SandboxPin {
                runtime: saved.clone(),
                container_id: "saved-id".into(),
            };
            let container = ContainerExecutionSnapshot {
                runtime: saved,
                name,
                id: "saved-id".into(),
                mounts: Vec::new(),
                shadow_mounts: Vec::new(),
            };
            for evidence in ["pin", "launch", "execution"] {
                row.sandbox_pin = (evidence == "pin").then(|| pin.clone());
                row.sandbox_launch = (evidence == "launch").then(|| SandboxLaunch {
                    launch_id: "saved-launch".into(),
                    container: container.clone(),
                });
                row.active_execution = (evidence == "execution").then(|| ActiveExecution {
                    capture_plugin: None,
                    launch_id: "saved-launch".into(),
                    binding: serde_json::from_value(serde_json::json!({
                        "agent": "claude", "filesystem": "container", "stores": [],
                        "configuration": [], "cwd": "/workspace", "cwd_filesystem": "container",
                    }))
                    .unwrap(),
                    capture: None,
                    container: Some(container.clone()),
                    container_cwd: None,
                });
                // Duplicate evidence must not hide a second ID on the same saved route.
                row.older_sandbox_pins = vec![
                    pin.clone(),
                    SandboxPin {
                        container_id: "older-id".into(),
                        ..pin.clone()
                    },
                ];
                assert!(row.recorded_apple_containers().is_empty());
                for file in ["saved/saved-id", "saved/collision-id", "ambient/saved-id"] {
                    std::fs::write(root.join(file), "true\n").unwrap();
                }
                std::fs::write(root.join("calls"), "").unwrap();
                {
                    let _route = test_support::EnvGuard::set(&[(route_key, "unix:///saved.sock")]);
                    row.ensure_sandbox_launch_target_matches(&runtime).unwrap();
                    let store = Storage::new_unwatched(&row.effective_profile()).unwrap();
                    let mut automatic = row.clone();
                    automatic.pick_discard_runtime(&store, 0, false).unwrap();
                    let targets = row.sandbox_containers();
                    // The same endpoint must not admit another immutable ID.
                    std::fs::write(root.join("saved/name"), "collision-id").unwrap();
                    assert!(row.ensure_sandbox_launch_target_matches(&runtime).is_err());
                    assert!(!targets.iter().any(row.launch_uses(&runtime)));
                    std::fs::write(root.join("saved/name"), "saved-id").unwrap();
                }
                // The same ID on a different endpoint is not the saved container either.
                std::fs::write(root.join("ambient/name"), "saved-id").unwrap();
                assert!(row.ensure_sandbox_launch_target_matches(&runtime).is_err());
                assert!(!row
                    .sandbox_containers()
                    .iter()
                    .any(row.launch_uses(&runtime)));
                std::fs::write(root.join("ambient/name"), "unrelated-id").unwrap();
                let calls = std::fs::read_to_string(root.join("calls")).unwrap();
                assert!(!calls
                    .lines()
                    .any(|line| line.contains("|stop ") || line.contains("|rm ")));
                std::fs::remove_file(root.join("saved/collision-id")).unwrap();
                std::fs::remove_file(root.join("ambient/saved-id")).unwrap();
                for action in ["stop", "discard", "purge"] {
                    for file in ["saved/saved-id", "saved/older-id", "ambient/unrelated-id"] {
                        std::fs::write(root.join(file), "true\n").unwrap();
                    }
                    std::fs::write(root.join("calls"), "").unwrap();
                    std::fs::write(root.join("execution-calls"), "").unwrap();
                    let targets = row.sandbox_containers();
                    assert!(!targets.iter().any(row.launch_uses(&runtime)));
                    match action {
                        "stop" => {
                            crate::session::worktree_edit::stop_sandbox_container(&row).unwrap()
                        }
                        "discard" => assert!(matches!(
                            row.discard_sandbox_containers_for(&targets, &runtime),
                            Teardown::Removed
                        )),
                        _ => assert!(matches!(
                            row.remove_sandbox_containers(|c| c.teardown(&row.id)),
                            Teardown::Removed
                        )),
                    }
                    let calls = std::fs::read_to_string(root.join("calls")).unwrap();
                    let mut mutations: Vec<_> = calls
                        .lines()
                        .filter(|line| line.contains("|stop ") || line.contains("|rm "))
                        .collect();
                    mutations.sort_unstable();
                    let verb = if action == "stop" { "stop" } else { "rm -f -v" };
                    assert_eq!(
                        mutations,
                        [
                            format!("unix:///saved.sock|{verb} older-id"),
                            format!("unix:///saved.sock|{verb} saved-id"),
                        ],
                        "{kind:?}, {evidence}, {action}"
                    );
                    let execution_calls =
                        std::fs::read_to_string(root.join("execution-calls")).unwrap();
                    let mut executed_mutations: Vec<_> = execution_calls
                        .lines()
                        .filter(|line| line.contains("|stop ") || line.contains("|rm "))
                        .collect();
                    executed_mutations.sort_unstable();
                    assert_eq!(
                        executed_mutations,
                        [
                            format!("unix:///saved.sock|{}|{verb} older-id", saved_cwd.display()),
                            format!("unix:///saved.sock|{}|{verb} saved-id", saved_cwd.display()),
                        ],
                        "{kind:?}, {evidence}, {action} must execute from the saved cwd"
                    );
                    assert_eq!(
                        std::fs::read_to_string(root.join("ambient/unrelated-id")).unwrap(),
                        "true\n"
                    );
                    for id in ["saved-id", "older-id"] {
                        let file = root.join("saved").join(id);
                        if action == "stop" {
                            assert_eq!(std::fs::read_to_string(file).unwrap(), "false\n");
                        } else {
                            assert!(!file.exists());
                        }
                    }
                }
                // Explicit Recreate still removes the selected launch container as well.
                let store = Storage::new_unwatched(&row.effective_profile()).unwrap();
                let mut recreate = row.clone();
                let targets = recreate.pick_discard_runtime(&store, 0, true).unwrap();
                assert!(matches!(
                    recreate.discard_sandbox_containers_for(&targets, &runtime),
                    Teardown::Removed
                ));
                assert!(!root.join("ambient/unrelated-id").exists());
            }
            // A missing recorded CLI must fail the required configured-runtime cleanup,
            // not fall back to the same name on the ambient endpoint or report success.
            row.forget_sandbox_container();
            row.active_execution = None;
            let mut missing = pin.clone();
            missing.runtime.program = root.join("missing-runtime");
            row.sandbox_pin = Some(missing);
            row.sandbox_info.as_mut().unwrap().container_id = Some("saved-id".into());
            std::fs::write(root.join("ambient/unrelated-id"), "true\n").unwrap();
            assert!(matches!(
                row.remove_sandbox_containers(|c| c.discard()),
                Teardown::Failed(containers::error::DockerError::NotInstalled)
            ));
            assert!(matches!(
                row.discard_sandbox_containers_for(&row.sandbox_containers(), &runtime),
                Teardown::Failed(containers::error::DockerError::NotInstalled)
            ));
            assert_eq!(
                std::fs::read_to_string(root.join("ambient/unrelated-id")).unwrap(),
                "true\n"
            );
            // Explicit Recreate must retain the working configured CLI as a fallback even
            // when it reaches the same endpoint and ID as the missing saved executable.
            {
                let _route = test_support::EnvGuard::set(&[(route_key, "unix:///saved.sock")]);
                std::fs::write(root.join("saved/saved-id"), "true\n").unwrap();
                let store = Storage::new_unwatched(&row.effective_profile()).unwrap();
                let mut recreate = row.clone();
                let targets = recreate.pick_discard_runtime(&store, 0, true).unwrap();
                assert!(matches!(
                    recreate.discard_sandbox_containers_for(&targets, &runtime),
                    Teardown::Removed
                ));
                assert!(!root.join("saved/saved-id").exists());
            }
            // Legacy rows without recorded evidence still use the configured name.
            row.forget_sandbox_container();
            crate::session::worktree_edit::stop_sandbox_container(&row).unwrap();
            assert_eq!(
                std::fs::read_to_string(root.join("ambient/unrelated-id")).unwrap(),
                "false\n"
            );
        }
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
        crate::session::test_support::remove_fixture_file_if_present(&counter);
        let mut inst = session();
        assert!(required(inst.test_launchable()), "stale cache");
        assert_eq!(hook_runs(&counter), 1, "re-resolved, not trusted");

        // The hook now emits a different key: that one is the launch's.
        let counter = counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=sk-new");
        crate::session::test_support::remove_fixture_file_if_present(&counter);
        let mut inst = session();
        assert!(inst.test_launchable().is_ok());
        assert_eq!(hook_runs(&counter), 1);
        assert_eq!(
            inst.sandbox_info.as_ref().unwrap().before_start_env,
            vec![("ANTHROPIC_API_KEY".to_string(), "sk-new".to_string())]
        );

        // A resolution of one hook is not reused once the hook changed.
        let counter = counting_before_start_hook(home.path(), "echo FOO=bar");
        crate::session::test_support::remove_fixture_file_if_present(&counter);
        let mut inst = session();
        assert!(required(inst.test_launchable()));
        assert_eq!(hook_runs(&counter), 1);
        let counter = counting_before_start_hook(home.path(), "echo ANTHROPIC_API_KEY=sk-changed");
        crate::session::test_support::remove_fixture_file_if_present(&counter);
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
        crate::session::test_support::remove_fixture_file_if_present(&counter);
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
        crate::session::test_support::remove_fixture_file_if_present(&counter);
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
        crate::session::test_support::remove_fixture_file_if_present(&counter);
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
        crate::session::test_support::remove_fixture_file_if_present(&counter);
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
        inst.runtime = View::Structured;
        inst.sandbox_info.as_mut().unwrap().before_start_env = vec![(
            "ANTHROPIC_API_KEY".to_string(),
            "sekret-hook-key".to_string(),
        )];
        let request = [(
            "ANTHROPIC_API_KEY".to_string(),
            "sekret-request-key".to_string(),
        )];
        inst.test_launchable_for(None, &request)
            .expect("admit the sandbox with its request credentials");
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
             case \"$*\" in --version|info|'system status') exit 0;; esac\n\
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
            container_runtime: None,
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
    fn container_built_for_another_tool_is_removed_before_reuse() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls_path = temp.path().join("runtime-calls");
        let label_path = temp.path().join("tool-label");
        let removed_path = temp.path().join("removed");
        // A stopped container carrying the tool label read from `label_path`.
        // Removal makes it absent; every other call fails, so the launch stops
        // before tmux.
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\n\
             if [ \"$1\" = rm ]; then touch '{removed}'; exit 0; fi\n\
             if [ \"$1\" = container ] && [ \"$2\" = inspect ]; then\n\
             if [ -e '{removed}' ]; then echo 'Error: No such container: c' >&2; exit 1; fi\n\
             if [ \"$#\" -eq 3 ]; then echo '[{{\"Id\":\"fake\",\"State\":{{\"Running\":false}},\"Mounts\":[]}}]'; exit 0; fi\n\
             case \"$*\" in\n\
             *agent-tool*) cat '{label}' ;;\n\
             *sandbox-store-generation*) echo 2 ;;\n\
             *State.Running*) echo false ;;\n\
             esac\n\
             exit 0\n\
             fi\n\
             echo 'permission denied' >&2\nexit 1\n",
            calls = calls_path.display(),
            removed = removed_path.display(),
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
        for ((tool, detect_as), built_for, disk, expected_removals, expected_store) in cases {
            crate::session::test_support::remove_fixture_file_if_present(&calls_path);
            crate::session::test_support::remove_fixture_file_if_present(&removed_path);
            for root in [".claude", ".codex"] {
                let store = temp.path().join(root).join("sandbox-v2");
                if let Err(error) = std::fs::remove_dir_all(&store) {
                    assert_eq!(
                        error.kind(),
                        std::io::ErrorKind::NotFound,
                        "reset fixture store: {error}"
                    );
                }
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
                container_runtime: None,
            });
            instance.sandbox_store_generation =
                crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
            super::test_helpers::admit_sandbox_fixture(&instance);
            crate::session::test_support::remove_fixture_file_if_present(storage.sessions_path());
            crate::session::test_support::remove_fixture_file_if_present(&profile_config);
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
                .err()
                .expect("the fake runtime fails every launch");

            let calls = std::fs::read_to_string(&calls_path).unwrap_or_default();
            let removals = calls
                .lines()
                .filter(|line| line.starts_with("rm -f") && line.ends_with(&container))
                .count();
            let case = format!("{tool}/{detect_as} built_for={built_for:?}: {error:#}\n{calls}");
            assert_eq!(removals, expected_removals, "{case}");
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
        crate::session::test_support::remove_fixture_file_if_present(&profile_config);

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
                container_runtime: None,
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

    /// An Apple container an older AoE created holds the only copy of its conversation: only the
    /// user may remove it. (tool label, generation label, credential label, running, store mounted)
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn an_apple_container_with_the_only_copy_is_kept_and_reported() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let runtime = crate::session::test_support::FakeAppleContainer::new(temp.path());
        write_shared_credential(temp.path(), &usable_credential());
        let project = crate::session::test_support::project_dir(temp.path());
        for (tool, generation, credential, running, mounted) in [
            ("claude", "2", true, true, false),
            ("codex", "2", true, false, false),
            ("codex", "2", true, true, false),
            ("claude", "1", true, false, false),
            ("claude", "2", false, false, false),
            ("claude", "2", false, true, false),
            ("codex", "2", true, false, true),
        ] {
            let case = format!("{tool} {generation} {credential} {running} {mounted}");
            let mut inst = sandboxed_instance("claude");
            inst.project_path = project.clone();
            inst.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
            super::test_helpers::admit_sandbox_fixture(&inst);
            let shared = inst.build_container_config_for_test().unwrap();
            let shared = shared.shared_credential_label();
            let mut labels = vec![
                ("com.agent-of-empires.sandbox-store-generation", generation),
                ("com.agent-of-empires.agent-tool", tool),
            ];
            if credential {
                labels.push(("com.agent-of-empires.shared-credential-mounts", &shared));
            }
            runtime.create_old(&inst.id, running, mounted, &labels);
            runtime.forget_calls();

            let result = inst.get_container_for_instance();
            if mounted {
                let removed = runtime.calls("delete");
                assert_eq!(removed.len(), 1, "{case}: a mounted store loses nothing");
                continue;
            }
            // Moving the worktree needs the container gone too.
            let released = crate::session::worktree_edit::ensure_sandbox_container_released(&inst);
            assert!(released.is_err(), "{case}");
            assert!(runtime.calls("delete").is_empty(), "{case}");
            let told = match result {
                Ok(_) => inst.sandbox_notice.take().flatten().expect(&case),
                Err(error) => error.to_string(),
            };
            let copy = format!(
                "container cp {}:/root/.claude/projects '{}/.claude/sandbox-v2/{}'",
                DockerContainer::generate_name(&inst.id),
                temp.path().display(),
                inst.id
            );
            assert!(told.contains(&copy), "{case}: {told}");
            assert!(told.contains("More > Recreate container"), "{case}: {told}");
            // A tool switch must not leave the old agent running, and `cp` needs it started.
            let stopped = !runtime.calls("stop").is_empty();
            assert_eq!(stopped, tool == "codex" && running, "{case}");
            assert_eq!(
                told.contains("container start"),
                !running || stopped,
                "{case}: {told}"
            );
        }
    }

    /// Links replace what a new container's image ships and keep what a reused one holds; a new
    /// container that cannot be linked is removed.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn home_links_keep_a_reused_containers_files() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let runtime = crate::session::test_support::FakeAppleContainer::new(temp.path());
        write_shared_credential(temp.path(), &usable_credential());
        let mut inst = sandboxed_instance("claude");
        inst.project_path = crate::session::test_support::project_dir(temp.path());
        inst.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
        super::test_helpers::admit_sandbox_fixture(&inst);
        runtime.fail_links();
        let error = inst.get_container_for_instance().err().expect("links fail");
        assert_eq!(
            runtime.calls("delete"),
            ["delete -f new-container"],
            "{error:#}"
        );
        assert!(!error.to_string().contains("read-only"), "{error}");

        let (path, target) = (temp.path().join("file"), temp.path().join("store-file"));
        for created in [false, true] {
            std::fs::write(&path, "the agent's own").unwrap();
            let status = std::process::Command::new("sh")
                .args(["-c", &home_link_script(created), "sh"])
                .args([&target, &path])
                .status()
                .unwrap();
            assert!(status.success());
            assert_eq!(path.is_symlink(), created);
        }
    }

    /// A link under a mount would replace the user's file on the host. The container's own mounts
    /// decide: the setting may be gone, and a run argument never was one.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_home_link_is_never_made_under_a_mount_the_container_has() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let runtime = crate::session::test_support::FakeAppleContainer::new(temp.path());
        write_shared_credential(temp.path(), &usable_credential());
        let bind = format!("{}:/root", temp.path().join("users-home").display());
        let links = || {
            let calls = runtime.calls("exec");
            calls.iter().filter(|call| call.contains("ln -sfn")).count()
        };
        // (volumes, run arguments, links made for a new and for a reused container)
        for (volumes, run_args, expected) in [
            (vec![], vec![], [1, 1]),
            (vec![bind.clone()], vec![], [0, 0]),
            (vec![], vec!["-v".to_owned(), bind.clone()], [0, 0]),
        ] {
            let case = format!("{volumes:?} {run_args:?}");
            let configure = |volumes: Vec<String>, run_args: Vec<String>| {
                crate::session::config::update_config(|config| {
                    config.sandbox.extra_volumes = volumes;
                    config.sandbox.extra_run_args = run_args;
                })
                .unwrap();
            };
            configure(volumes, run_args);
            let mut inst = sandboxed_instance("claude");
            inst.project_path = crate::session::test_support::project_dir(temp.path());
            inst.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
            super::test_helpers::admit_sandbox_fixture(&inst);
            let mut made = [0; 2];
            for made in &mut made {
                runtime.forget_calls();
                inst.get_container_for_instance().expect(&case);
                *made = links();
                configure(vec![], vec![]);
            }
            assert_eq!(made, expected, "{case}");
            runtime.remove();
        }
    }

    /// Podman configured and answering, Docker without a container, and a row for `root`.
    #[cfg(unix)]
    fn podman_target(root: &Path) -> (impl Sized, Instance) {
        use crate::session::test_support::{self, install_login_shell_path_command};
        let home = test_support::isolate_app_dir_at(root);
        write_shared_credential(root, &usable_credential());
        let docker = install_login_shell_path_command(root, "docker", NO_CONTAINER);
        let podman = install_login_shell_path_command(
            root,
            "podman",
            "#!/bin/sh\ncase \"$*\" in info*) echo false ;; image*) ;; run*) echo podman-id ;;\n\
             'exec -it'*) exec sleep 30 ;; exec*) ;;\n\
             *) echo 'Error: No such container' >&2; exit 1 ;; esac\n",
        );
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Podman;
        })
        .unwrap();
        let mut inst = sandboxed_instance("claude");
        inst.project_path = test_support::project_dir(root);
        inst.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
        super::test_helpers::admit_sandbox_fixture(&inst);
        ((podman, docker, home), inst)
    }

    #[cfg(unix)]
    const NO_CONTAINER: &str =
        "#!/bin/sh\necho 'Error: No such container (container not found)' >&2\nexit 1\n";

    /// A Structured session leaves only its pin as the record of the container its worker runs
    /// in, so a paired terminal on another runtime must not make Stop lose it.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_structured_stop_reaches_the_container_a_paired_terminal_replaced() {
        use crate::session::{test_support, ContainerRuntimeName as Name};
        for (old, running) in [
            (Name::Docker, true),
            (Name::Docker, false),
            (Name::AppleContainer, true),
        ] {
            let case = format!("{old:?}, running: {running}");
            let temp = tempfile::tempdir().unwrap();
            let (_guards, mut inst) = podman_target(temp.path());
            inst.runtime = crate::session::View::Structured;
            let (mut pin, calls) = test_support::fake_sandbox_pin(temp.path(), "old-id", 0, "");
            pin.runtime.kind = old;
            let answer = if old == Name::AppleContainer {
                r#"[{"id":"old-id","status":"running","configuration":{"mounts":[]}}]"#.to_owned()
            } else {
                running.to_string()
            };
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\necho '{answer}'\n",
                calls.display()
            );
            std::fs::write(&pin.runtime.program, script).unwrap();
            inst.sandbox_pin = Some(pin);
            inst.sandbox_info.as_mut().unwrap().container_id = Some("old-id".into());
            let store = Storage::new_unwatched(&inst.effective_profile()).unwrap();
            store
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();

            inst.start_container_terminal_with_size(None).expect(&case);
            inst.kill_container_terminal().unwrap();
            let row = store.load().unwrap().remove(0);
            assert_eq!(
                row.sandbox_pin.as_ref().unwrap().container_id,
                "podman-id",
                "{case}"
            );
            let kinds: Vec<_> = row
                .sandbox_containers()
                .iter()
                .map(|container| container.runtime().kind)
                .collect();
            assert_eq!(kinds[0], containers::RuntimeKind::Podman, "{case}");
            assert_eq!(kinds.len(), 1 + usize::from(running), "{case}: {kinds:?}");
            crate::session::worktree_edit::stop_pinned_sandbox_container(&row).expect(&case);
            let log = std::fs::read_to_string(&calls).unwrap();
            let stopped = log.lines().any(|call| call == "stop old-id");
            assert_eq!(stopped, running, "{case}: {log}");
        }
    }

    /// A paired terminal that builds the container on another runtime leaves the row on it, and
    /// drops the older launch unless its agent may still run there.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_paired_terminal_leaves_the_records_on_the_container_it_built() {
        use crate::session::{test_support, ContainerRuntimeName};
        use crate::tmux::test_helpers::TmuxTestSession;
        for (old, agent_runs) in [
            (ContainerRuntimeName::Docker, false),
            (ContainerRuntimeName::Docker, true),
            (ContainerRuntimeName::AppleContainer, false),
            (ContainerRuntimeName::AppleContainer, true),
        ] {
            let case = format!("{old:?}, agent runs: {agent_runs}");
            let temp = tempfile::tempdir().unwrap();
            let (_guards, mut inst) = podman_target(temp.path());
            let mut launch = test_support::sandbox_launch_record(temp.path(), "older");
            launch.container.runtime.kind = old;
            let program = launch.container.runtime.program.clone();
            std::fs::write(&program, NO_CONTAINER).unwrap();
            inst.sandbox_launch = Some(launch.clone());
            let store = Storage::new_unwatched(&inst.effective_profile()).unwrap();
            store
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let agent = agent_runs.then(|| {
                let name = inst.tmux_session().unwrap().name().to_owned();
                let session = TmuxTestSession::from_name(name.clone());
                let args = ["new-session", "-d", "-s", &name, "sleep 30"];
                assert!(crate::tmux::tmux_command()
                    .args(args)
                    .status()
                    .unwrap()
                    .success());
                session
            });

            inst.start_container_terminal_with_size(None).expect(&case);
            inst.kill_container_terminal().unwrap();
            drop(agent);
            let row = store.load().unwrap().remove(0);
            assert_eq!(
                row.sandbox_container().runtime().kind,
                containers::RuntimeKind::Podman,
                "{case}"
            );
            assert_eq!(row.sandbox_launch, agent_runs.then_some(launch), "{case}");
            std::fs::remove_file(program).unwrap();
            if old == ContainerRuntimeName::AppleContainer && !agent_runs {
                row.ensure_sandbox_removable()
                    .expect("the older container was checked");
            }
        }
    }

    /// The runtime a launch picked plans the mounts too, whatever the setting says by then.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_runtime_switch_during_the_start_hook_does_not_change_the_planned_mounts() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let runtime = crate::session::test_support::FakeAppleContainer::new(temp.path());
        write_shared_credential(temp.path(), &usable_credential());
        crate::session::config::update_config(|config| {
            config.host_hooks.before_start = vec!["true".into()];
        })
        .unwrap();
        let mut inst = sandboxed_instance("claude");
        inst.project_path = crate::session::test_support::project_dir(temp.path());
        inst.sandbox_store_generation = container_config::CURRENT_SANDBOX_STORE_GENERATION;
        super::test_helpers::admit_sandbox_fixture(&inst);
        let store = Storage::new_unwatched(&inst.effective_profile()).unwrap();
        let mut hook_ran = false;
        inst.ensure_container_with_hook_in(
            &store,
            &tokio_util::sync::CancellationToken::new(),
            None,
            |_: &mut Instance, _: &crate::session::LaunchConfig| {
                hook_ran = true;
                crate::session::config::update_config(|config| {
                    config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
                })?;
                Ok(())
            },
        )
        .unwrap();
        assert!(hook_ran);
        let run = runtime.calls("run").remove(0);
        assert!(!run.contains(":/root/.claude.json"), "{run}");
        let exec = runtime.calls("exec").join("\n");
        assert!(exec.contains("/root/.claude.json"), "{exec}");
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
             case \"$1\" in start|run|create) echo 'permission denied' >&2; exit 1;; image) exit 0;; esac\n\
             if [ \"$1\" = container ] && [ \"$2\" = inspect ]; then\n\
             if [ -e '{absent}' ]; then echo 'Error: No such container: c' >&2; exit 1; fi\n\
             if [ \"$#\" -eq 3 ]; then echo '[{{\"Id\":\"fake\",\"State\":{{\"Running\":false}},\"Mounts\":[]}}]'; exit 0; fi\n\
             case \"$*\" in\n\
             *agent-tool*) ;;\n\
             *sandbox-store-generation*) echo 2 ;;\n\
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
            crate::session::test_support::remove_fixture_file_if_present(&calls_path);
            if present {
                crate::session::test_support::remove_fixture_file_if_present(&absent_path);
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
                container_runtime: None,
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
