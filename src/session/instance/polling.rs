//! Owning the background `SessionPoller` attached to a running session.

use super::*;
use fs2::FileExt as _;
use sha2::{Digest as _, Sha256};

use crate::session::poller::MANAGED_CAPTURE_RETRY_BACKOFF;

/// Lets a test hold the start path open long enough to observe that the repair
/// schedule is stamped after it, the way a wedged `tmux` does.
#[cfg(test)]
pub(super) mod probe_delay {
    thread_local! {
        static DELAY: std::cell::RefCell<Option<Box<dyn Fn()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(in crate::session::instance) struct ProbeDelay;

    impl ProbeDelay {
        pub(in crate::session::instance) fn install(delay: impl Fn() + 'static) -> Self {
            DELAY.with(|slot| {
                assert!(slot.borrow().is_none(), "one probe delay per test thread");
                *slot.borrow_mut() = Some(Box::new(delay));
            });
            Self
        }
    }

    impl Drop for ProbeDelay {
        fn drop(&mut self) {
            DELAY.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    pub(super) fn hold() {
        DELAY.with(|slot| {
            if let Some(delay) = slot.borrow().as_ref() {
                delay();
            }
        });
    }
}

#[cfg(test)]
/// Runs once against the instance, after the last Pi poll of a generation.
type AfterFinalPiDrainHook = Box<dyn FnOnce(&mut Instance)>;

#[cfg(test)]
thread_local! {
    static AFTER_FINAL_PI_DRAIN: std::cell::RefCell<Option<AfterFinalPiDrainHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn take_after_final_pi_drain_hook() -> Option<AfterFinalPiDrainHook> {
    AFTER_FINAL_PI_DRAIN.with(|hook| hook.borrow_mut().take())
}

#[cfg(test)]
fn clear_after_final_pi_drain_hook() {
    AFTER_FINAL_PI_DRAIN.with(|hook| {
        let _ = hook.borrow_mut().take();
    });
}

#[cfg(test)]
#[must_use = "binds the Pi drain hook cleanup to this guard's lifetime"]
pub(crate) struct FinalPiDrainHookGuard;

#[cfg(test)]
impl Drop for FinalPiDrainHookGuard {
    fn drop(&mut self) {
        clear_after_final_pi_drain_hook();
    }
}

/// Outcome of [`Instance::maybe_start_poller`].
///
/// Only the last two variants are failures a caller should retry with
/// backoff or warn about. A session can legitimately have nothing to poll
/// right now: its capture metadata is not resolvable yet, its sandbox
/// store is not mounted, another process holds the store lease, and
/// treating those as failed spawns misreports a healthy fleet as over
/// budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollerStart {
    /// A poller thread is running for this session (started now, or already).
    Started,
    /// Nothing to poll for this session at the moment; not a failure.
    NotApplicable,
    /// Capture prerequisites are unresolved; a retry is scheduled on
    /// `CapturePollerSlot::retry_after`.
    Deferred,
    /// The process-wide poller-thread budget is spent.
    BudgetExhausted,
    /// The OS refused to spawn the poller thread.
    SpawnFailed,
}

/// An exclusive claim on one physical capture store, held for as long as the
/// poller that owns it runs.
///
/// `Drop` unlocks explicitly rather than letting the descriptor close do it. A
/// `flock` belongs to the open file description, not to one descriptor, so a
/// process forked while the lease was open holds the lock alive through its
/// inherited copy until `exec` clears it. Releasing by close alone leaves the
/// store reading as owned by someone else for that window; `unlock` releases
/// the description itself, and every inherited copy with it.
#[derive(Debug)]
struct ManagedCaptureLease(std::fs::File);

impl Drop for ManagedCaptureLease {
    fn drop(&mut self) {
        // Through the trait, so the release matches the `fs2` lock.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Why a managed capture store is not available to poll.
#[derive(Debug, PartialEq, Eq)]
enum LeaseRefusal {
    /// Another owner holds this physical store.
    Contended,
    /// The claim could not be evaluated at all: the app dir, the store path,
    /// or the lock file did not resolve. Not evidence of another owner.
    Unresolved,
}

fn try_acquire_managed_capture_lease(
    backend: crate::agents::SessionCaptureBackend,
    store: &Path,
) -> Result<ManagedCaptureLease, LeaseRefusal> {
    fn unresolved<E>(_: E) -> LeaseRefusal {
        LeaseRefusal::Unresolved
    }
    let lock_dir = crate::session::get_app_dir()
        .map_err(unresolved)?
        .join("capture-locks");
    std::fs::create_dir_all(&lock_dir).map_err(unresolved)?;
    let store = std::fs::canonicalize(store).map_err(unresolved)?;
    let mut digest = Sha256::new();
    digest.update(format!("{backend:?}\0"));
    digest.update(store.as_os_str().as_encoded_bytes());
    let mut key = String::with_capacity(64);
    for byte in digest.finalize() {
        use std::fmt::Write as _;
        write!(&mut key, "{byte:02x}").map_err(unresolved)?;
    }
    let path = lock_dir.join(format!("{key}.lock"));

    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(LeaseRefusal::Unresolved);
    }
    let lease = options.open(path).map_err(unresolved)?;
    lease
        .try_lock_exclusive()
        .map_err(|_| LeaseRefusal::Contended)?;
    Ok(ManagedCaptureLease(lease))
}

/// Use a unique live agent; paired-only or ambiguous live panes forbid fallback.
/// An empty or unavailable scan may use the derived name during MISSING_TARGET_GRACE.
/// Its name-shape check remains necessary because no live kind marker is available.
fn poller_seed_name(
    live: AgentSeed,
    derived: impl FnOnce() -> Option<String>,
    session_id: &str,
) -> Option<String> {
    match live {
        AgentSeed::Agent(name) => Some(name),
        AgentSeed::NoUniqueAgent => None,
        AgentSeed::NothingLive => {
            derived().filter(|name| crate::tmux::agent_session_belongs_to(name, session_id))
        }
    }
}

fn log_observed_session_id(instance_id: &str) -> Box<dyn Fn(&str) + Send + 'static> {
    let instance_id = instance_id.to_string();
    Box::new(move |new_id| {
        tracing::info!(target: "session.store", "Session ID observed for {}: {}", instance_id, new_id);
    })
}

impl Instance {
    /// Whether this session should run a session-id poller: the agent has a
    /// resume strategy to capture for, and its conversation is not already
    /// known.
    ///
    /// Pi polls its sidecar or nothing: the pane publishes its own
    /// conversation, and a store keyed by cwd cannot say which pane owns what.
    /// Reads memory only: this runs per session on every TUI refresh.
    pub(crate) fn launch_has_session_publisher(&self) -> bool {
        let Some((capture, context)) = self.resolved_session_support() else {
            return false;
        };
        match capture.backend {
            crate::agents::SessionCaptureBackend::Pi => self.pi_extension_launched,
            crate::agents::SessionCaptureBackend::OpenCode
            | crate::agents::SessionCaptureBackend::Omp => false,
            _ if context == crate::agents::SessionCaptureContext::ManagedExclusiveStore => true,
            _ => self.identity_publisher_launched,
        }
    }

    pub fn supports_session_poller(&self) -> bool {
        let Some((capture, context)) = self.source_session_support() else {
            return false;
        };
        match capture.backend {
            crate::agents::SessionCaptureBackend::OpenCode => false,
            crate::agents::SessionCaptureBackend::Pi => self.uses_pi_session_sidecar(),
            _ => context != crate::agents::SessionCaptureContext::Preassigned,
        }
    }

    #[cfg(test)]
    pub(super) fn managed_capture_store_is_exclusive(
        &self,
        backend: crate::agents::SessionCaptureBackend,
    ) -> bool {
        if !self.is_sandboxed() {
            return false;
        }
        let Some(current_store) = self.capture_store_dir() else {
            return false;
        };
        let Ok(current_store) = std::fs::canonicalize(current_store) else {
            return false;
        };
        let current_profile = self.effective_profile();
        let Ok(mut profiles) = crate::session::list_profiles() else {
            return false;
        };
        if !profiles.contains(&current_profile) {
            profiles.push(current_profile.clone());
        }
        for profile in profiles {
            let Ok(storage) = crate::session::storage::Storage::new_unwatched(&profile) else {
                return false;
            };
            let Ok(instances) = storage.load() else {
                return false;
            };
            for mut peer in instances {
                if peer.id == self.id && profile == current_profile {
                    continue;
                }
                peer.source_profile = profile.clone();
                if !peer.is_sandboxed()
                    || peer.archived_at.is_some()
                    || peer.trashed_at.is_some()
                    || matches!(peer.status, Status::Stopped | Status::Deleting)
                {
                    continue;
                }
                let agent = match &peer.active_execution {
                    Some(active) => crate::agents::get_agent(&active.binding.agent),
                    None => peer.resolved_agent(),
                };
                let Some(agent) = agent else {
                    return false;
                };
                let peer_backend = agent
                    .session_support
                    .as_ref()
                    .and_then(|support| support.capture.as_ref())
                    .map(|capture| capture.backend);
                if peer_backend != Some(backend) {
                    continue;
                }
                let Some(peer_store) = peer.capture_store_dir() else {
                    return false;
                };
                let Ok(peer_store) = std::fs::canonicalize(peer_store) else {
                    return false;
                };
                if peer_store == current_store {
                    return false;
                }
            }
        }
        true
    }
    pub fn maybe_start_poller(&mut self) -> PollerStart {
        let file_watch = self.resolve_file_watch();
        self.maybe_start_poller_since_in(CaptureStorage::Profiles(&file_watch)).unwrap_or_else(|error| {
            tracing::warn!(target: "session.capture", session = %self.id, %error, "capture setup failed");
            PollerStart::SpawnFailed
        })
    }

    /// Store a freshly spawned poller, or say why there is none.
    ///
    /// The one place a start succeeds, so it is also the one place the
    /// repair schedule is cleared: a poller started directly (session
    /// create, restart, resume) must not leave a stale backoff behind for
    /// the next repair to wait out.
    fn install_poller(
        &mut self,
        poller: SessionPoller,
        spawn: crate::session::poller::PollerSpawn,
    ) -> PollerStart {
        use crate::session::poller::PollerSpawn;
        match spawn {
            PollerSpawn::Spawned => {
                self.capture_poller.install(poller);
                PollerStart::Started
            }
            PollerSpawn::BudgetExhausted => PollerStart::BudgetExhausted,
            // A poller built on this call cannot have been started already;
            // if it says so, it is not ours to keep.
            PollerSpawn::AlreadyStarted | PollerSpawn::SpawnFailed => {
                tracing::warn!(target: "session.store",
                    "Failed to start session poller for instance {}, poller will not be stored",
                    self.id
                );
                PollerStart::SpawnFailed
            }
        }
    }

    pub(super) fn maybe_start_poller_since_in(
        &mut self,
        stores: CaptureStorage<'_>,
    ) -> Result<PollerStart> {
        #[cfg(test)]
        probe_delay::hold();
        if !crate::migrations::v033_isolate_sandbox_content::instance_ready(self).unwrap_or(false) {
            self.capture_poller.drop_handle();
            return Ok(PollerStart::NotApplicable);
        }
        if self.capture_poller.is_running() {
            if self.capture_poller.serves(self.held()) {
                return Ok(PollerStart::Started);
            }
            // A launch can replace the execution without tearing the poller down first, and the
            // row would then keep a watcher for the launch it just gave up.
            self.capture_poller.stop();
        }
        self.capture_poller.drop_handle();
        if self
            .capture_poller
            .retry_after()
            .is_some_and(|deadline| std::time::Instant::now() < deadline)
        {
            return Ok(PollerStart::Deferred);
        }
        let Some((capture, context)) = self.source_session_support() else {
            return Ok(PollerStart::NotApplicable);
        };
        let backend = capture.backend;
        if !self.supports_session_poller() {
            return Ok(PollerStart::NotApplicable);
        }
        let prime_options = if self.active_execution.is_none()
            && backend == crate::agents::SessionCaptureBackend::PrimeAgent
        {
            self.prime_agent_capture_options()
        } else {
            None
        };
        let reads_sidecar = capture.reads_hook_sidecar(context);
        // Prime argv eligibility is in-memory; resolving its store/settings stays behind the budget gate.
        let eligible = reads_sidecar
            || match backend {
                crate::agents::SessionCaptureBackend::Codex
                | crate::agents::SessionCaptureBackend::Gemini
                | crate::agents::SessionCaptureBackend::Hermes
                | crate::agents::SessionCaptureBackend::Kimi => self.capture_store_dir().is_some(),
                crate::agents::SessionCaptureBackend::PrimeAgent => self
                    .active_execution
                    .as_ref()
                    .map_or(prime_options.is_some(), |active| {
                        matches!(active.capture, Some(CaptureContext::Prime { .. }))
                    }),
                crate::agents::SessionCaptureBackend::Omp => {
                    self.active_execution.as_ref().map_or_else(
                        || self.omp_capture_options().is_some(),
                        |active| matches!(active.capture, Some(CaptureContext::Omp(_))),
                    )
                }
                crate::agents::SessionCaptureBackend::Pi => self.pi_sidecar_source().is_some(),
                crate::agents::SessionCaptureBackend::Claude
                | crate::agents::SessionCaptureBackend::HookSidecar => true,
                crate::agents::SessionCaptureBackend::OpenCode => false,
            };
        if !eligible {
            return Ok(PollerStart::NotApplicable);
        }
        // Avoid configuration I/O, lease and profile scans when no poller can be spawned.
        if !crate::session::poller::session_id_poller_budget_available() {
            return Ok(PollerStart::BudgetExhausted);
        }
        let prime_plan = if let Some(active) = &self.active_execution {
            match &active.capture {
                Some(CaptureContext::Prime { plan, .. }) => Some(plan.clone()),
                _ => None,
            }
        } else if let Some(options) = prime_options {
            match self.prime_agent_capture_plan_in(options, stores) {
                Ok(plan) => Some(plan),
                Err(error) => {
                    self.capture_poller.defer_managed_start();
                    tracing::warn!(target: "session.capture", session = %self.id,
                        reason = %format_args!("{error:#}"), retry_after_secs = MANAGED_CAPTURE_RETRY_BACKOFF.as_secs(),
                        "Prime session capture deferred because its configuration could not be resolved");
                    return Ok(PollerStart::Deferred);
                }
            }
        } else {
            None
        };
        let managed_lease = if context
            == crate::agents::SessionCaptureContext::ManagedExclusiveStore
        {
            let Some(store) = prime_plan
                .as_ref()
                .map(|plan| plan.store.clone())
                .or_else(|| self.capture_store_dir())
            else {
                return Ok(PollerStart::NotApplicable);
            };
            // Lease contention is the common multi-process loser path. Check it
            // before loading every profile to prove store exclusivity.
            let lease = match try_acquire_managed_capture_lease(backend, &store) {
                Ok(lease) => lease,
                Err(refusal) => {
                    self.capture_poller.defer_managed_start();
                    match refusal {
                        LeaseRefusal::Contended => {
                            tracing::warn!(target: "session.capture", session = %self.id, ?backend,
                            "Session capture deferred because another process owns this store");
                        }
                        LeaseRefusal::Unresolved => {
                            tracing::warn!(target: "session.capture", session = %self.id, ?backend,
                            "Session capture deferred because this store's lease could not be resolved");
                        }
                    }
                    return Ok(PollerStart::Deferred);
                }
            };
            if !stores.with_store(&self.effective_profile(), |storage| {
                storage.managed_capture_store_is_exclusive(self, backend, &store)
            })? {
                self.capture_poller.defer_managed_start();
                tracing::warn!(target: "session.capture", session = %self.id, ?backend,
                "Session capture deferred because store ownership is ambiguous");
                return Ok(PollerStart::Deferred);
            }
            Some(lease)
        } else {
            None
        };
        self.capture_poller.clear_retry_after();

        // Unlike the eligibility checks above, this forks `tmux list-sessions`, so it stays behind
        // the budget gate rather than joining them.
        let Some(tmux_session_name) = poller_seed_name(
            self.live_agent_seed(),
            || self.tmux_session().ok().map(|s| s.name().to_string()),
            &self.id,
        ) else {
            tracing::debug!(target: "session.create",
                "No agent tmux session resolves for {}; session-id poller not started",
                self.id);
            return Ok(PollerStart::NotApplicable);
        };
        let omp_metadata = if backend == crate::agents::SessionCaptureBackend::Omp {
            if let Some(active) = &self.active_execution {
                match &active.capture {
                    Some(CaptureContext::Omp(metadata)) => Some(metadata.clone()),
                    _ => None,
                }
            } else {
                let Some(options) = self.omp_capture_options() else {
                    return Ok(PollerStart::NotApplicable);
                };
                self.omp_capture_metadata(&tmux_session_name, &options, None)
            }
        } else {
            None
        };

        let mut poller = SessionPoller::new(
            tmux_session_name,
            self.tool.clone(),
            self.active_execution.clone(),
        );
        let instance_id = self.id.clone();
        let initial_known = self.agent_session_id.clone().filter(|_| {
            self.agent_session_binding
                .as_ref()
                .is_some_and(ConversationBinding::is_known)
        });
        let extra_excludes = self.retroactive_capture_excludes.clone();

        if backend == crate::agents::SessionCaptureBackend::Omp {
            let Some(metadata) = omp_metadata.as_ref() else {
                return Ok(PollerStart::NotApplicable);
            };
            let container_name = match &self.active_execution {
                Some(active) => active
                    .container
                    .as_ref()
                    .map(|container| container.id.clone()),
                None => self
                    .sandbox_info
                    .as_ref()
                    .filter(|sandbox| sandbox.enabled)
                    .map(|sandbox| sandbox.container_name.clone()),
            };
            let poll_fn: crate::session::poller::SessionIdPollFn =
                if let Some(container_name) = container_name {
                    Box::new(omp_poll_fn_sandboxed(
                        container_name,
                        self.id.clone(),
                        Some(metadata.launch_marker.clone()),
                        extra_excludes,
                        self.active_execution.clone(),
                    ))
                } else {
                    Box::new(omp_poll_fn(
                        self.id.clone(),
                        extra_excludes,
                        self.active_execution.clone(),
                    ))
                };
            let on_change = log_observed_session_id(&self.id);
            let initial = initial_known.map(|sid| metadata.session_observation(sid));
            let spawn = poller.start_observations(instance_id, poll_fn, on_change, initial);
            return Ok(self.install_poller(poller, spawn));
        }

        if backend == crate::agents::SessionCaptureBackend::Pi {
            let Some(source) = self.pi_sidecar_source() else {
                return Ok(PollerStart::NotApplicable);
            };
            let inner = crate::session::capture::pi_sidecar_poll_fn(
                self.id.clone(),
                source,
                self.active_execution.clone(),
            );
            let poll_fn: crate::session::poller::SessionIdPollFn = Box::new(move |_| inner());
            let on_change = log_observed_session_id(&self.id);
            // Seed without a path so the first published transcript is not suppressed.
            let initial = initial_known.map(|sid| {
                crate::session::poller::SessionIdObservation::instance_sidecar(sid, None)
            });
            let spawn = poller.start_observations(instance_id, poll_fn, on_change, initial);
            return Ok(self.install_poller(poller, spawn));
        }

        if reads_sidecar {
            let sidecar_id = self.id.clone();
            let active = self.active_execution.clone();
            let launch = self.sandbox_launch.clone();
            let reserved = super::execution::ReservedClaudeConfirmation::for_instance(self);
            let poll_fn: crate::session::poller::SessionIdPollFn = Box::new(move |_| {
                let sidecar = super::execution::hook_session_observation(
                    &sidecar_id,
                    active.as_ref(),
                    launch.as_ref(),
                    Some(std::time::Duration::from_secs(300)),
                );
                match &reserved {
                    Some(reserved) => reserved.observe(sidecar, || {
                        super::execution::hook_session_observation(
                            &sidecar_id,
                            active.as_ref(),
                            launch.as_ref(),
                            None,
                        )
                    }),
                    None => sidecar,
                }
            });
            let on_change = log_observed_session_id(&self.id);
            let initial = initial_known.map(|sid| {
                crate::session::poller::SessionIdObservation::instance_sidecar(sid, None)
            });
            let spawn = poller.start_observations(instance_id, poll_fn, on_change, initial);
            return Ok(self.install_poller(poller, spawn));
        }

        let capture_floor = self
            .capture_started_at
            .unwrap_or_else(std::time::SystemTime::now);
        let capture_floor_ms = capture_floor
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64() * 1000.0)
            .unwrap_or(f64::MAX);
        let store_cwd = self
            .active_execution
            .as_ref()
            .and_then(|active| match &active.capture {
                Some(CaptureContext::Store { cwd, .. }) => Some(cwd.clone()),
                _ => None,
            });
        let source = self
            .active_execution
            .as_ref()
            .map(|active| active.binding.clone());
        let poll_fn: Box<dyn Fn() -> Option<String> + Send + 'static> = match backend {
            store_backed @ (crate::agents::SessionCaptureBackend::Codex
            | crate::agents::SessionCaptureBackend::Gemini
            | crate::agents::SessionCaptureBackend::Hermes
            | crate::agents::SessionCaptureBackend::Kimi) => {
                let Some(store) = self.capture_store_dir() else {
                    return Ok(PollerStart::NotApplicable);
                };
                let workdir = store_cwd.unwrap_or_else(|| self.container_workdir());
                let id = self.id.clone();
                match store_backed {
                    crate::agents::SessionCaptureBackend::Codex => {
                        Box::new(codex_poll_fn_sandboxed_store(
                            store,
                            workdir,
                            id,
                            capture_floor,
                            extra_excludes,
                            source,
                        ))
                    }
                    crate::agents::SessionCaptureBackend::Gemini => {
                        Box::new(gemini_poll_fn_sandboxed_store(
                            store,
                            workdir,
                            id,
                            capture_floor,
                            extra_excludes,
                            source,
                        ))
                    }
                    crate::agents::SessionCaptureBackend::Hermes => {
                        Box::new(hermes_poll_fn_sandboxed_store(
                            store,
                            workdir,
                            id,
                            capture_floor,
                            extra_excludes,
                            source,
                        ))
                    }
                    _ => Box::new(kimi_poll_fn_sandboxed_store(
                        store,
                        workdir,
                        id,
                        capture_floor_ms,
                        extra_excludes,
                        source,
                    )),
                }
            }
            crate::agents::SessionCaptureBackend::PrimeAgent => {
                let Some(plan) = prime_plan else {
                    return Ok(PollerStart::NotApplicable);
                };
                let root_publication = self.prime_root_poll_fn(plan.clone());
                Box::new(prime_agent_poll_fn_sandboxed(
                    root_publication,
                    plan,
                    self.id.clone(),
                    capture_floor_ms,
                    extra_excludes,
                    source,
                ))
            }
            crate::agents::SessionCaptureBackend::Claude
            | crate::agents::SessionCaptureBackend::HookSidecar
            | crate::agents::SessionCaptureBackend::OpenCode
            | crate::agents::SessionCaptureBackend::Pi
            | crate::agents::SessionCaptureBackend::Omp => return Ok(PollerStart::NotApplicable),
        };
        let poll_fn: Box<dyn Fn() -> Option<String> + Send + 'static> =
            if let Some(lease) = managed_lease {
                Box::new(move || {
                    let _lease = &lease;
                    poll_fn()
                })
            } else {
                poll_fn
            };

        let on_change = log_observed_session_id(&self.id);
        let active = self.active_execution.clone().filter(|active| {
            matches!(
                active.capture,
                Some(CaptureContext::Store { .. } | CaptureContext::Prime { .. })
            )
        });
        let poll_fn: crate::session::poller::SessionIdPollFn = Box::new(move |_| {
            let mut observation =
                crate::session::poller::SessionIdObservation::instance_sidecar(poll_fn()?, None);
            if let Some(active) = &active {
                observation.scope_to(active.binding.clone());
                observation.execution = Some(active.clone());
            }
            Some(observation)
        });
        let initial = initial_known
            .map(|sid| crate::session::poller::SessionIdObservation::instance_sidecar(sid, None));
        let spawn = poller.start_observations(instance_id, poll_fn, on_change, initial);
        Ok(self.install_poller(poller, spawn))
    }

    #[cfg(test)]
    pub(super) fn maybe_start_poller_since(&mut self) -> PollerStart {
        let file_watch = self.resolve_file_watch();
        self.maybe_start_poller_since_in(CaptureStorage::Profiles(&file_watch))
            .unwrap_or(PollerStart::SpawnFailed)
    }

    /// Whether this row runs `tool` on `execution`. State stamped for another agent or another
    /// launch describes a row this one no longer is: a swap moves neither the lifecycle counter nor
    /// the capture generation, so nothing else would say the two are different rows.
    pub(crate) fn runs(&self, tool: &str, execution: Option<&ActiveExecution>) -> bool {
        self.tool == tool && self.active_execution.as_ref() == execution
    }

    pub(crate) fn held(&self) -> capture_slot::Held<'_> {
        capture_slot::Held {
            tool: &self.tool,
            execution: self.active_execution.as_ref(),
        }
    }

    /// Replace a missing or finished poller once its tmux pane is live.
    ///
    /// OMP pollers reload pane metadata on every tick, so a replacement binds
    /// to the durable generation that won any concurrent restart race.
    pub(crate) fn reconcile_capture_poller(
        &mut self,
        snapshot: &crate::tmux::LiveSessionSnapshot,
    ) -> bool {
        let now = std::time::Instant::now();
        // Structured sessions have ACP workers rather than tmux panes. Their
        // lifecycle is reconciled by the daemon, so probing tmux here can only
        // fail and is especially costly from the native TUI's refresh loop.
        // Keep cheap eligibility checks ahead of support resolution. A parked row without a
        // live agent falls out at the pane check, while a no-kill parked row remains repairable.
        if self.is_structured()
            || self.capture_poller.is_running()
            || self
                .capture_poller
                .retry_after()
                .is_some_and(|deadline| now < deadline)
            || !self.capture_poller.repair_due(now)
            // Agent pane, not any pane: a terminal outliving the agent is not
            // something a session-id poller can follow.
            || !self.has_live_agent_pane_in(snapshot)
        {
            return false;
        }
        if !self.supports_session_poller() {
            return false;
        }
        self.capture_poller.drop_handle();
        let outcome = self.maybe_start_poller();
        // Sampled after the attempt: a probe can outlast its own delay, and a deadline stamped
        // from before it would already be due on the next tick.
        let after = std::time::Instant::now();
        match outcome {
            // `install_poller` cleared the schedule.
            PollerStart::Started => true,
            // Not a failure, but the probe is not free, so the row re-probes on a schedule of
            // its own rather than every tick (#4137). Still nothing to back off from, and
            // nothing to charge to the thread budget.
            PollerStart::NotApplicable => {
                self.capture_poller.reprobe(after);
                false
            }
            // The managed store's own retry deadline governs this outcome. That is not a
            // failure either, so neither a backoff nor the thread budget is blamed for it.
            PollerStart::Deferred => {
                self.capture_poller.reset_repair();
                false
            }
            PollerStart::BudgetExhausted => {
                self.defer_poller_repair(after, "budget exhausted");
                false
            }
            PollerStart::SpawnFailed => {
                self.defer_poller_repair(after, "start failed");
                false
            }
        }
    }

    /// Schedule the next repair attempt and log at the backoff's cadence
    /// (first miss, each escalation, then every ~10 min at the cap).
    fn defer_poller_repair(&mut self, now: std::time::Instant, why: &str) {
        let (active, max) = crate::session::poller::session_id_poller_budget();
        if let Some(delay) = self.capture_poller.defer_repair(now) {
            tracing::warn!(
                target: "session.create",
                "Session-id poller for {} not restarted ({why}; {active}/{max} threads); \
                 next attempt in {}s after {} deferral(s). Raise \
                 [session] session_id_poller_max_threads if the fleet outgrew the budget",
                self.id,
                delay.as_secs(),
                self.capture_poller.deferrals(),
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn set_after_final_pi_drain_hook_for_test(
        hook: impl FnOnce(&mut Instance) + 'static,
    ) -> FinalPiDrainHookGuard {
        AFTER_FINAL_PI_DRAIN.with(|slot| {
            let mut slot = slot.borrow_mut();
            assert!(slot.is_none(), "final Pi drain hook already installed");
            *slot = Some(Box::new(hook));
        });
        FinalPiDrainHookGuard
    }

    /// Join the old poller and persist its final capture as a lifecycle
    /// transition.
    pub(crate) fn stop_and_flush_poller(&mut self) {
        let profile = self.effective_profile();
        let storage = match crate::session::storage::Storage::new(
            &profile,
            self.resolve_file_watch(),
        ) {
            Ok(storage) => storage,
            Err(error) => {
                tracing::warn!(target: "session.sync", session = %self.id, "capture storage failed: {error}");
                self.capture_poller.clear();
                return;
            }
        };
        let _lifecycle_lock = match storage.acquire_instance_lifecycle_lock(&self.id) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(target: "session.sync", session = %self.id, "capture lifecycle lock failed: {error}");
                self.capture_poller.clear();
                return;
            }
        };
        if let Err(error) = self.stop_and_flush_poller_lifecycle_locked(&storage, None) {
            tracing::warn!(target: "session.sync", session = %self.id, %error, "final capture failed");
        }
    }

    pub(super) fn stop_and_flush_poller_lifecycle_locked(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        mut selection: Option<&mut [u8; 32]>,
    ) -> anyhow::Result<()> {
        let native_prime = self.prime_runtime().is_some();
        let flush = if native_prime {
            None
        } else {
            self.flush_published_conversation(storage, selection.as_deref_mut())
        };
        if !matches!(flush, Some(SidWrite::Failed)) {
            if let Ok(rows) = storage.load() {
                if let Some(row) = rows.into_iter().find(|row| row.id == self.id) {
                    self.adopt_conversation_state(row.conversation_state());
                    self.resume_probe_failed_sid = row.resume_probe_failed_sid;
                    self.omp_capture_generation = row.omp_capture_generation;
                }
            }
        }
        self.capture_poller.stop();
        let result = match flush {
            Some(SidWrite::Failed) => Err(anyhow::anyhow!(
                "could not persist final conversation publication"
            )),
            _ if self.capture_poller.handle().is_some() => {
                let mut drained =
                    crate::session::sync::drain_and_persist_session_ids_lifecycle_locked(
                        std::slice::from_mut(self),
                        storage,
                        selection.as_deref_mut(),
                    );
                #[cfg(test)]
                if let Some(hook) = take_after_final_pi_drain_hook() {
                    hook(self);
                }
                // A poller can queue a final Pi path between the drain above and this
                // check; a second drain persists it without cloning the observation.
                let inst = &*self;
                let retry_pi_path =
                    crate::session::sync::pending_poller_observation_matches(inst, |observation| {
                        inst.observation_is_current_pi_path(observation)
                    });
                if retry_pi_path {
                    let retried =
                        crate::session::sync::drain_and_persist_session_ids_lifecycle_locked(
                            std::slice::from_mut(self),
                            storage,
                            selection.as_deref_mut(),
                        );
                    if drained.is_ok() {
                        drained = retried;
                    }
                }
                drained.map(|_| ())
            }
            _ => Ok(()),
        };
        self.capture_poller.drop_handle();
        if native_prime && result.is_ok() {
            let flush = self.flush_published_conversation(storage, selection.as_deref_mut());
            if matches!(flush, Some(SidWrite::Failed)) {
                return Err(anyhow::anyhow!(
                    "could not persist final native Prime publication"
                ));
            }
            if let Some(row) = storage.load()?.into_iter().find(|row| row.id == self.id) {
                self.adopt_conversation_state(row.conversation_state());
                self.resume_probe_failed_sid = row.resume_probe_failed_sid;
                self.omp_capture_generation = row.omp_capture_generation;
            }
        }
        result?;
        if let Some(expected) = selection {
            anyhow::ensure!(
                self.native_preparation_selection()? == *expected,
                super::LifecycleReservationError::Superseded
            );
            let row = storage
                .load()?
                .into_iter()
                .find(|row| row.id == self.id)
                .ok_or(super::LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.native_preparation_selection()? == *expected,
                super::LifecycleReservationError::Superseded
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::PollerStart;
    use crate::session::instance::test_helpers::*;
    use crate::session::{Instance, Status};

    /// The 2026-09-04 fleet shape.
    #[test]
    fn repair_defers_with_backoff_while_the_poller_budget_is_spent() {
        let budget = crate::session::poller::test_support::IsolatedBudget::exhausted();
        let mut inst = Instance::new("repair-backoff", "/tmp/repair-backoff");
        let live = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![crate::tmux::Session::generate_name(
                &inst.id,
                &inst.title,
            )]),
            None,
        );
        assert!(
            inst.has_live_agent_pane_in(&live),
            "fixture pane must read live"
        );
        assert!(inst.supports_session_poller());

        assert!(!inst.reconcile_capture_poller(&live));
        assert!(
            inst.capture_poller.handle().is_none(),
            "no poller stored over budget"
        );
        assert_eq!(inst.capture_poller.repair().deferrals(), 1);
        assert_eq!(
            inst.capture_poller.repair().current_delay(),
            Some(std::time::Duration::from_secs(5))
        );

        // The next tick lands inside the scheduled delay: no probe, no log.
        assert!(!inst.reconcile_capture_poller(&live));
        assert_eq!(
            inst.capture_poller.repair().deferrals(),
            1,
            "tick inside the delay is a no-op"
        );

        // Once due and still over budget, the delay escalates.
        inst.capture_poller.repair_mut().expire();
        assert!(!inst.reconcile_capture_poller(&live));
        assert_eq!(inst.capture_poller.repair().deferrals(), 2);
        assert_eq!(
            inst.capture_poller.repair().current_delay(),
            Some(std::time::Duration::from_secs(10))
        );

        // Budget freed (another session stopped, or the ceiling was raised):
        // the due attempt starts the poller and clears the schedule.
        budget.set_active(0);
        inst.capture_poller.repair_mut().expire();
        assert!(inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.is_running());
        assert_eq!(*inst.capture_poller.repair(), Default::default());
        inst.capture_poller.stop();
    }

    /// A direct (non-repair) start is a success too.
    #[test]
    fn direct_start_clears_a_deferred_repair_schedule() {
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);
        let mut inst = Instance::new("direct-start", "/tmp/direct-start");
        let now = std::time::Instant::now();
        inst.capture_poller.repair_mut().defer(now);
        inst.capture_poller.repair_mut().defer(now);
        assert!(
            !inst.capture_poller.repair().due(now),
            "fixture: a pending schedule"
        );

        assert_eq!(inst.maybe_start_poller(), PollerStart::Started);

        assert!(inst.capture_poller.is_running());
        assert_eq!(
            *inst.capture_poller.repair(),
            Default::default(),
            "a successful start clears the schedule whoever triggered it"
        );
        inst.capture_poller.stop();
    }

    /// The window is stamped from after the attempt, so a probe that outlasts it cannot leave
    /// the row due again on the next tick.
    #[test]
    #[serial_test::serial]
    fn a_slow_probe_still_arms_a_window_that_has_not_expired() {
        let _isolated = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("slow-probe", "/tmp/slow-probe");
        inst.tool = "omp".to_string();
        inst.omp_capture_generation = Some("gen-1".to_string());
        let live = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![crate::tmux::Session::generate_name(
                &inst.id,
                &inst.title,
            )]),
            None,
        );
        assert!(inst.has_live_agent_pane_in(&live));

        let probing = std::sync::Arc::new(std::sync::Mutex::new(None));
        let mark = probing.clone();
        let _delay = super::probe_delay::ProbeDelay::install(move || {
            *mark.lock().unwrap() = Some(std::time::Instant::now());
            std::thread::sleep(std::time::Duration::from_millis(60));
        });
        assert!(!inst.reconcile_capture_poller(&live));
        let armed = inst
            .capture_poller
            .repair()
            .armed_at()
            .expect("a re-probe arms a deadline");
        assert!(
            !inst.capture_poller.repair().due(std::time::Instant::now()),
            "the armed window has not expired"
        );
        let probing = probing.lock().unwrap().expect("the start path ran");
        assert_eq!(
            inst.capture_poller.repair().current_reprobe_delay(),
            Some(std::time::Duration::from_secs(5)),
            "a re-probe arms its own ladder, not the failure one"
        );
        assert!(
            armed >= probing + std::time::Duration::from_secs(5),
            "the deadline is counted from the end of the attempt, not from before it: {:?} since \
             the probe began",
            armed.duration_since(probing)
        );
    }

    /// A live pane with nothing to poll right now (here: an OMP pane whose capture metadata is not
    /// resolvable) is not a failed spawn, but the probe was not free either, so the next one
    /// waits (#4137).
    #[test]
    #[serial_test::serial]
    fn repair_reprobes_a_session_with_nothing_to_poll() {
        let _isolated = crate::session::test_support::isolate_app_dir();
        let mut inst = Instance::new("omp-no-meta", "/tmp/omp-no-meta");
        inst.tool = "omp".to_string();
        inst.omp_capture_generation = Some("gen-1".to_string());
        let live = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![crate::tmux::Session::generate_name(
                &inst.id,
                &inst.title,
            )]),
            None,
        );
        assert!(inst.has_live_agent_pane_in(&live));
        assert!(
            inst.supports_session_poller(),
            "OMP is pollable in principle, so repair walks the start path"
        );
        assert_eq!(inst.maybe_start_poller(), PollerStart::NotApplicable);

        assert!(!inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.handle().is_none());
        assert!(
            !inst.capture_poller.repair().due(std::time::Instant::now()),
            "the next probe is scheduled, not the next tick"
        );
        assert_eq!(
            inst.capture_poller.repair().deferrals(),
            0,
            "nothing to poll is not counted as a failed repair"
        );
        assert!(
            inst.capture_poller.retry_after().is_none(),
            "fixture: this row has not reached a managed store, so it holds no deadline"
        );

        // Four more walks must leave the delay at its first value: a walk that reached the
        // start path would have doubled it.
        for _ in 0..4 {
            assert!(!inst.reconcile_capture_poller(&live));
        }
        assert_eq!(
            inst.capture_poller.repair().current_reprobe_delay(),
            Some(std::time::Duration::from_secs(5))
        );

        // Once the window closes, the row is probed again.
        inst.capture_poller.repair_mut().expire();
        assert!(!inst.reconcile_capture_poller(&live));
        assert!(!inst.capture_poller.repair().due(std::time::Instant::now()));
    }

    #[test]
    #[serial_test::serial]
    fn prime_repair_distinguishes_no_plan_budget_and_store_contention() {
        let app = tempfile::tempdir().unwrap();
        let _app_guard = crate::session::test_support::isolate_app_dir_at(app.path());
        let budget = crate::session::poller::test_support::IsolatedBudget::exhausted();
        let mut inst = Instance::new("prime-repair", "/tmp/prime-repair");
        inst.tool = "prime-agent".to_string();
        inst.sandbox_info = Some(test_sandbox(
            "prime-repair",
            Some("/workspace/prime-repair"),
        ));
        admit_sandbox_fixture(&inst);
        let store = inst.sandbox_capture_store_dir().unwrap();
        std::fs::create_dir_all(&store).unwrap();
        let live = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![inst.tmux_session().unwrap().name().to_string()]),
            None,
        );
        let backend = crate::agents::SessionCaptureBackend::PrimeAgent;

        inst.extra_args = "--no-session".to_string();
        assert!(inst.supports_session_poller());
        assert_eq!(inst.maybe_start_poller(), PollerStart::NotApplicable);
        assert!(!inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.retry_after().is_none());
        assert!(inst.capture_poller.handle().is_none());

        inst.extra_args.clear();
        let settings = store.join("settings.json");
        std::fs::create_dir(&settings).unwrap();
        assert_eq!(inst.maybe_start_poller(), PollerStart::BudgetExhausted);
        inst.capture_poller.repair_mut().expire();
        assert!(!inst.reconcile_capture_poller(&live));
        assert!(
            !inst.capture_poller.repair().due(std::time::Instant::now()),
            "an over-budget attempt schedules the next one"
        );
        let lease = super::try_acquire_managed_capture_lease(backend, &store)
            .expect("budget rejection releases the store lease");

        budget.set_active(0);
        inst.capture_poller.repair_mut().expire();
        assert_eq!(inst.maybe_start_poller(), PollerStart::Deferred);
        assert!(inst.capture_poller.retry_after().is_some());
        std::fs::remove_dir(&settings).unwrap();
        assert!(!inst.reconcile_capture_poller(&live));
        inst.capture_poller.set_retry_after(None);
        assert_eq!(inst.maybe_start_poller(), PollerStart::Deferred);
        assert!(inst.capture_poller.retry_after().is_some());
        drop(lease);
        assert!(!inst.reconcile_capture_poller(&live));
        inst.capture_poller.set_retry_after(None);

        assert!(inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.is_running());
        assert_eq!(
            super::try_acquire_managed_capture_lease(backend, &store).unwrap_err(),
            super::LeaseRefusal::Contended
        );
        inst.capture_poller.stop();
        super::try_acquire_managed_capture_lease(backend, &store)
            .expect("stopping the poller releases the store lease");
    }

    #[cfg(feature = "web")]
    #[tokio::test]
    #[serial_test::serial]
    async fn tmux_applied_reload_preserves_a_real_managed_capture_lease_retry() {
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);
        let mut prior = Instance::new("boot-store-contention", root.path().to_str().unwrap());
        prior.source_profile = "default".into();
        prior.tool = "prime-agent".into();
        prior.status = Status::Starting;
        prior.sandbox_info = Some(test_sandbox("boot-store-contention", None));
        admit_sandbox_fixture(&prior);
        let store = prior.sandbox_capture_store_dir().unwrap();
        std::fs::create_dir_all(&store).unwrap();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        prior
            .prime_agent_capture_plan_in(
                prior
                    .prime_agent_capture_options()
                    .expect("Prime fixture has valid capture arguments"),
                crate::session::CaptureStorage::Scoped(&storage),
            )
            .expect("the fixture must reach real lease contention, not configuration refusal");
        let backend = crate::agents::SessionCaptureBackend::PrimeAgent;
        let lease = super::try_acquire_managed_capture_lease(backend, &store).unwrap();
        assert!(
            prior.last_start_time.is_none(),
            "a boot-loaded row has no launch stamp"
        );
        assert!(prior.active_execution.is_none());
        assert_eq!(prior.maybe_start_poller(), PollerStart::Deferred);
        let deadline = prior
            .capture_poller
            .retry_after()
            .expect("the real contended store lease must arm its retry deadline");
        assert!(prior.capture_poller.handle().is_none());
        storage
            .update(|rows, _| {
                rows.push(prior.clone());
                Ok(())
            })
            .unwrap();
        let mut fresh = storage.load().unwrap().remove(0);
        fresh.status = Status::Running;
        assert!(
            fresh.capture_poller.retry_after().is_none(),
            "disk has no runtime pacing"
        );
        let state = crate::server::test_support::build_test_app_state(vec![prior]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        crate::server::test_support::reload_tmux_applied_for_test(&state, vec![fresh], Vec::new())
            .await;
        // A transient API snapshot offers neither a watcher nor a repair outcome.
        // It must not erase the canonical deadline earned from real store contention,
        // whether it still describes this tool or describes a stale different tool.
        for foreign_tool in [false, true] {
            let mut snapshot = state.instances.read().await[0].clone();
            snapshot.capture_poller = Default::default();
            if foreign_tool {
                snapshot.tool = "claude".into();
            }
            let publish = state.clone();
            tokio::task::spawn_blocking(move || {
                crate::server::session_store::NativeSessionStore::open(
                    publish,
                    "default",
                    Some(snapshot.id.clone()),
                )
                .unwrap()
                .adopt_runtime_fields(&snapshot)
                .unwrap();
            })
            .await
            .unwrap();
            let rows = state.instances.read().await;
            assert_eq!(rows[0].tool, "prime-agent");
            assert!(rows[0].capture_poller.handle().is_none());
            assert_eq!(rows[0].capture_poller.retry_after(), Some(deadline));
        }
        let mut rows = state.instances.write().await;
        let reloaded = &mut rows[0];
        assert_eq!(
            reloaded.status,
            Status::Running,
            "fresh tmux status must win"
        );
        assert_eq!(
            reloaded.capture_poller.retry_after(),
            Some(deadline),
            "a status-poll reload must not discard the real store-contention deadline"
        );
        drop(lease);
        assert_eq!(reloaded.maybe_start_poller(), PollerStart::Deferred);
        assert!(
            reloaded.capture_poller.handle().is_none(),
            "no attempt before the deadline"
        );
        reloaded.capture_poller.set_retry_after(Some(
            std::time::Instant::now() - std::time::Duration::from_millis(1),
        ));
        assert_eq!(reloaded.maybe_start_poller(), PollerStart::Started);
        assert!(reloaded.capture_poller.is_running());
        assert_eq!(
            super::try_acquire_managed_capture_lease(backend, &store).unwrap_err(),
            super::LeaseRefusal::Contended,
            "the resumed watcher must actually own the physical store lease"
        );
        reloaded.capture_poller.stop();
    }

    // Every teardown path must flush the last published conversation.
    #[test]
    #[serial_test::serial]
    fn teardown_flushes_the_published_pi_conversation() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_app_dir_at(home.path());

        let profile = "pi-teardown-flush";
        let mut inst = Instance::new("pi-teardown", "/tmp/pi-teardown");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some("d38740e4-bd1f-43d7-8727-485652e4678e".to_string());
        inst.mark_pi_extension_launched_for_test();

        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let seed = inst.clone();
        storage
            .update(|instances, _| {
                *instances = vec![seed.clone()];
                Ok(())
            })
            .unwrap();

        let published = "01a053b6-c470-78de-9d8f-bc00ef05332a";
        super::super::test_helpers::publish_host_pi_transcript(&inst.id, published, home.path());

        inst.stop_and_flush_poller_lifecycle_locked(&storage, None)
            .unwrap();

        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(published),
            "a teardown must keep what the pane last published"
        );
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(published),
            "and the in-memory row a restart reads moments later"
        );
    }

    #[test]
    #[serial_test::serial]
    fn final_pi_drain_advances_only_its_own_selection_witness() {
        use crate::session::poller::{SessionIdObservation, SessionPoller};
        use std::sync::{Arc, Mutex};
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        const OLD: &str = "22f13307-461c-4161-908e-95a247fac750";
        const FINAL: &str = "01a0538e-5868-7c22-84bc-40cfd7a09ab1";
        for (same_sid, peer_after_drain) in [(true, false), (false, false), (false, true)] {
            let profile = format!("pi-witness-{same_sid}-{peer_after_drain}");
            let mut inst = Instance::new(&profile, home.path().to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = "pi".into();
            inst.agent_session_id = Some(if same_sid { FINAL } else { OLD }.into());
            let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let transcript = publish_host_pi_transcript(&inst.id, FINAL, home.path());
            let observation = inst.final_publication_observation().unwrap();
            let poller = SessionPoller::new(
                format!("test-tmux-{}", inst.id),
                inst.tool.clone(),
                inst.active_execution.clone(),
            );
            poller.inject_test_observation(&inst.id, observation);
            inst.capture_poller
                .set_handle(Some(Arc::new(Mutex::new(poller))));
            let mut selection = inst.native_preparation_selection().unwrap();
            let original = selection;
            let hook_profile = profile.clone();
            let hook_path = transcript.to_str().unwrap().to_owned();
            let _hook = Instance::set_after_final_pi_drain_hook_for_test(move |current| {
                assert_eq!(current.pi_session_path.as_deref(), Some(hook_path.as_str()));
                if peer_after_drain {
                    let peer = crate::session::Storage::new_unwatched(&hook_profile).unwrap();
                    peer.update(|rows, _| {
                        rows[0].resume_intent = crate::session::ResumeIntent::Use(OLD.into());
                        Ok(())
                    })
                    .unwrap();
                }
                // Exercise the second, final Pi path drain with the same witness.
                let mut observation =
                    SessionIdObservation::instance_sidecar(FINAL.into(), Some(hook_path));
                observation.execution = current.active_execution.clone();
                current
                    .capture_poller
                    .handle()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .inject_test_observation(&current.id, observation);
            });
            let result =
                inst.stop_and_flush_poller_lifecycle_locked(&storage, Some(&mut selection));
            let durable = storage.load().unwrap().remove(0);
            assert_ne!(selection, original, "own capture must advance the witness");
            assert_eq!(durable.pi_session_path.as_deref(), transcript.to_str());
            assert!(inst.capture_poller.handle().is_none());
            if peer_after_drain {
                // Reloading a foreign pin must not re-seal the admitted selection.
                assert_ne!(selection, durable.native_preparation_selection().unwrap());
                assert!(result.is_err(), "{result:?}");
                assert_eq!(
                    durable.resume_intent,
                    crate::session::ResumeIntent::Use(OLD.into())
                );
            } else {
                result.unwrap();
                assert_eq!(selection, durable.native_preparation_selection().unwrap());
                assert_eq!(selection, inst.native_preparation_selection().unwrap());
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_live_pi_poller_records_a_transcript_path_published_after_its_id() {
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_app_dir_at(home.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);

        // A `--session-id` launch: the row holds the id before the pane publishes anything.
        // Sandboxed, because the poller thread cannot see a test's host hook dir override.
        let profile = "pi-late-path";
        let sid = "01a05234-8889-72e2-a7c9-7ebc27b25b78";
        let mut inst = Instance::new("pilatepath000001", "/tmp/pi-late-path");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.sandbox_info = Some(test_sandbox("aoe-pi-late-path", None));
        inst.agent_session_id = Some(sid.to_string());
        inst.mark_pi_extension_launched_for_test();
        admit_sandbox_fixture(&inst);
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let seed = inst.clone();
        storage
            .update(|instances, _| {
                *instances = vec![seed.clone()];
                Ok(())
            })
            .unwrap();
        let Some(crate::session::instance::SessionSidecarSource::SandboxDir(dir)) =
            inst.pi_sidecar_source()
        else {
            panic!("a sandboxed pane publishes under its bind");
        };
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("session_id"), format!("{sid}\n")).unwrap();
        assert_eq!(inst.maybe_start_poller(), PollerStart::Started);

        let published =
            format!("/root/.pi/agent/sessions/--proj--/2026-01-01T00-00-00-000Z_{sid}.jsonl");
        std::fs::create_dir_all(
            dir.parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("agent/sessions/--proj--"),
        )
        .unwrap();
        std::fs::write(dir.join("session_path"), format!("{published}\n")).unwrap();

        let file_watch = crate::file_watch::FileWatchService::noop();
        let mut instances = [inst];
        let stored = || storage.load().unwrap()[0].pi_session_path.clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while stored().is_none() && std::time::Instant::now() < deadline {
            crate::session::sync::drain_and_persist_session_ids(&mut instances, &file_watch);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        instances[0].capture_poller.stop();
        assert_eq!(
            stored(),
            Some(published),
            "the path must be durable while the pane lives, not only at teardown"
        );
    }

    /// #4320: a live Claude pane whose sidecar never reports its reserved id
    /// becomes forkable once the transcript is written after its poller has
    /// already run, with no relaunch.
    #[test]
    #[serial_test::serial]
    fn a_live_claude_poller_confirms_its_reserved_id_once_the_transcript_appears() {
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_app_dir_at(home.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);
        let sid = "019342ab-1234-7def-8901-abcdef012345";
        let mut inst = reserved_claude_instance(home.path(), sid);
        inst.source_profile = "claude-late-transcript".into();
        let storage =
            crate::session::storage::Storage::new_unwatched(&inst.source_profile).unwrap();
        let seed = inst.clone();
        storage
            .update(|instances, _| {
                *instances = vec![seed.clone()];
                Ok(())
            })
            .unwrap();
        let file_watch = crate::file_watch::FileWatchService::noop();
        let mut instances = [inst];

        // Joining the poller runs its final poll, so each start-and-stop is one
        // deterministic pass over the pane.
        let poll_once = |instances: &mut [Instance; 1]| {
            instances[0].capture_poller.set_handle(None);
            assert_eq!(instances[0].maybe_start_poller(), PollerStart::Started);
            instances[0].capture_poller.stop();
            crate::session::sync::drain_and_persist_session_ids(instances, &file_watch).touched()
        };
        let forkable = |row: &Instance| {
            crate::session::fork::terminal_fork_seed(
                row.fork_parent_ref().unwrap(),
                "child".into(),
                row.is_sandboxed(),
            )
            .is_ok()
        };

        assert!(
            !poll_once(&mut instances),
            "nothing to confirm before the transcript"
        );
        assert!(!forkable(&storage.load().unwrap()[0]));

        write_reserved_claude_transcript(&instances[0], sid);
        assert!(poll_once(&mut instances));
        let disk = storage.load().unwrap();
        for row in [&instances[0], &disk[0]] {
            assert_eq!(row.agent_session_id.as_deref(), Some(sid));
            assert_eq!(
                row.agent_session_binding.as_ref().unwrap().execution,
                instances[0]
                    .active_execution
                    .as_ref()
                    .map(|active| active.binding.clone())
            );
            assert!(forkable(row));
        }
    }

    const CODEX_PUBLISHED: &str = "01a0cfe1-7a89-7e01-b9c0-f57b5f6f86f0";

    /// A host Codex pane publishes its conversation from `SessionStart` into the AoE hook
    /// sidecar, and the capture pipeline has to *adopt* it. Asserting the hook is declared is
    /// not enough: that was true while host capture stayed `Unsupported` and nothing read the id.
    #[test]
    #[serial_test::serial]
    fn codex_host_pane_adopts_the_id_its_session_start_hook_published() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_app_dir_at(home.path());

        let mut inst = Instance::new("codex-host-adopt", "/tmp/codex-host-adopt");
        inst.tool = "codex".to_string();

        let (_, context) = inst
            .source_session_support()
            .expect("a host Codex pane has a capture source");
        assert_eq!(context, crate::agents::SessionCaptureContext::PaneScoped);
        assert!(inst.capture_reads_hook_sidecar());
        assert!(inst.supports_session_poller());

        crate::hooks::write_session_id_via_guard(&inst.id, CODEX_PUBLISHED, None).unwrap();
        assert_eq!(
            inst.capture_freshest_conversation()
                .map(|observation| observation.sid)
                .as_deref(),
            Some(CODEX_PUBLISHED),
            "the id the hook published must be the one the pane adopts"
        );
    }

    /// A host Codex launch must carry a hook capture context, so its observations bind to this
    /// launch and teardown flushes the final publication the way it does for Claude.
    #[test]
    #[serial_test::serial]
    fn codex_host_execution_captures_through_the_pane_hook() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let codex_home = temp.path().join("codex-home");
        std::fs::create_dir_all(&codex_home).unwrap();
        // The file-backed API-key login is the Codex namespace a managed execution can attest.
        std::fs::write(
            codex_home.join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-test"}"#,
        )
        .unwrap();
        let _codex = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "codex",
            "#!/bin/sh\nexit 0\n",
        )
        .and_set("CODEX_HOME", &codex_home);

        let mut inst = Instance::new("codex-host-exec", "/tmp");
        inst.tool = "codex".to_string();

        let capture = inst
            .resolve_native_execution(None)
            .map(|execution| execution.capture);
        // Host macOS Codex is refused an execution; its Default launch reads the sidecar unbound.
        if crate::process::HAS_CODEX_MANAGED_PREFERENCES {
            assert_eq!(
                format!("{:#}", capture.unwrap_err()),
                "Codex managed preferences cannot be attested by the local file contract"
            );
            return;
        }
        assert!(
            matches!(capture.unwrap(), Some(super::CaptureContext::Hooks(_))),
            "a host Codex launch must capture through its pane hook"
        );
    }

    /// A ChatGPT login is refused for managed execution, and the refusal names why.
    #[test]
    #[serial_test::serial]
    fn codex_host_execution_refuses_chatgpt_login_with_its_reason() {
        if crate::process::HAS_CODEX_MANAGED_PREFERENCES {
            return;
        }
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let codex_home = temp.path().join("codex-home");
        std::fs::create_dir_all(&codex_home).unwrap();
        let _codex = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "codex",
            "#!/bin/sh\nexit 0\n",
        )
        .and_set("CODEX_HOME", &codex_home);
        let mut inst = Instance::new("codex-chatgpt", "/tmp");
        inst.tool = "codex".to_string();

        std::fs::write(
            codex_home.join("auth.json"),
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"t"}}"#,
        )
        .unwrap();
        let error = format!("{:#}", inst.resolve_native_execution(None).err().unwrap());
        assert!(
            error.contains("ChatGPT login")
                && error.contains("cannot be attested")
                && error.contains("cloud-managed requirements")
                && error.contains("OPENAI_API_KEY"),
            "{error}"
        );

        std::fs::write(
            codex_home.join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-test"}"#,
        )
        .unwrap();
        assert!(inst.resolve_native_execution(None).is_ok());
    }

    /// The restart that follows a `cx bind` relaunches the pane with whatever id the launch
    /// acquires. With a stale id on the row and a fresher one published by `SessionStart`, the
    /// launch has to persist the published conversation and resume it, not the stale one and not
    /// a fresh conversation.
    #[test]
    #[serial_test::serial]
    fn codex_host_restart_resumes_the_conversation_its_hook_published() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_app_dir_at(home.path());

        let profile = "codex-restart-resume";
        let mut inst = Instance::new("codex-restart", "/tmp/codex-restart");
        inst.source_profile = profile.to_string();
        inst.tool = "codex".to_string();
        inst.agent_session_id = Some("0199aaaa-0000-7000-8000-000000000000".to_string());

        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let seed = inst.clone();
        storage
            .update(|instances, _| {
                *instances = vec![seed.clone()];
                Ok(())
            })
            .unwrap();

        crate::hooks::write_session_id_via_guard(&inst.id, CODEX_PUBLISHED, None).unwrap();
        // The launch order `start` follows: flush the publication, then acquire.
        inst.reconcile_sidecar_into_disk().unwrap();
        let _expected = inst.apply_fresh_launch_intent();

        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(CODEX_PUBLISHED),
            "the launch must persist what the pane last published"
        );
        assert_eq!(
            inst.acquire_session_id_with(None, &|_| None),
            (Some(CODEX_PUBLISHED.to_string()), true),
            "and resume it rather than the stale row or a fresh conversation"
        );
    }

    /// Wiring the host sidecar must leave the sandbox exactly as it was: a sandboxed Codex pane
    /// keeps its isolated managed-store scan and never adopts a hook sidecar, even one present.
    #[test]
    #[serial_test::serial]
    fn sandboxed_codex_keeps_the_managed_store_and_ignores_the_sidecar() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());

        let mut inst = Instance::new("codexsandboxcap01", "/tmp/codex-sandbox-cap");
        inst.tool = "codex".to_string();
        inst.sandbox_info = Some(test_sandbox("aoe-codex-cap", None));

        let (capture, context) = inst
            .source_session_support()
            .expect("a sandboxed Codex pane still has its managed store");
        assert_eq!(
            context,
            crate::agents::SessionCaptureContext::ManagedExclusiveStore
        );
        assert!(!capture.reads_hook_sidecar(context));
        assert!(!inst.capture_reads_hook_sidecar());

        crate::hooks::write_session_id_via_guard(&inst.id, CODEX_PUBLISHED, None).unwrap();
        assert_ne!(
            inst.capture_freshest_conversation()
                .map(|observation| observation.sid)
                .as_deref(),
            Some(CODEX_PUBLISHED),
            "a sandboxed pane must not adopt a host-side sidecar"
        );
    }

    /// A host Codex pane publishes under its own `AOE_INSTANCE_ID`, so a renamed bare-token
    /// wrapper can carry resume the way a Claude wrapper does. The widening is host-only: the
    /// sandbox managed store still requires the exact Codex binary, and a launch that is not a
    /// single bare token fails closed.
    #[test]
    #[serial_test::serial]
    fn codex_wrapper_attribution_is_host_scoped_and_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());

        let context_for = |command: &str, sandboxed: bool| {
            let mut inst = Instance::new("codexwrapper0001", "/tmp/codex-wrapper");
            inst.tool = "company-codex".to_string();
            inst.detect_as = "codex".to_string();
            inst.command = command.to_string();
            if sandboxed {
                inst.sandbox_info = Some(test_sandbox("aoe-codex-wrap", None));
            }
            inst.resolved_session_support().map(|(_, context)| context)
        };

        assert_eq!(
            context_for("company-codex", false),
            Some(crate::agents::SessionCaptureContext::PaneScoped),
            "a renamed bare-token wrapper resumes on the host"
        );
        assert_eq!(
            context_for("echo not-codex", false),
            None,
            "a launch that is not a single bare token fails closed"
        );
        assert_eq!(
            context_for("company-codex", true),
            None,
            "the sandbox store still needs the exact codex binary token"
        );
    }

    #[test]
    #[serial_test::serial]
    fn sandboxed_pi_polls_the_bind_backed_sidecar() {
        // A container publishes under its own bind, not the host hook dir.
        // Reading the wrong one is silent: the poller simply never observes.
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());

        let mut host = Instance::new("pi-host-poll", "/tmp/pi-poll");
        host.tool = "pi".to_string();
        assert_eq!(
            host.pi_sidecar_source().and_then(|s| match s {
                crate::session::instance::SessionSidecarSource::SandboxDir(d) => Some(d),
                _ => None,
            }),
            None,
            "a host pane reads the hook dir"
        );

        let mut sandboxed = Instance::new("pisandboxpoll001", "/tmp/pi-poll");
        sandboxed.tool = "pi".to_string();
        sandboxed.sandbox_info = Some(test_sandbox("aoe-pi-poll", None));
        admit_sandbox_fixture(&sandboxed);
        let dir = sandboxed
            .pi_sidecar_source()
            .and_then(|s| match s {
                crate::session::instance::SessionSidecarSource::SandboxDir(d) => Some(d),
                _ => None,
            })
            .expect("a sandboxed pane reads its bind");
        assert!(
            dir.ends_with(format!("aoe-session/{}", sandboxed.id)),
            "got {dir:?}"
        );

        // And the closure built from it observes what the pane publishes.
        std::fs::create_dir_all(&dir).unwrap();
        let published = "99999999-9999-4999-8999-999999999999";
        std::fs::write(dir.join("session_id"), format!("{published}\n")).unwrap();
        let transcript = dir
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("agent/sessions")
            .join(format!("time_{published}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            format!("{{\"type\":\"session\",\"id\":\"{published}\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join("session_path"),
            format!("/root/.pi/agent/sessions/time_{published}.jsonl"),
        )
        .unwrap();
        let poll = crate::session::capture::pi_sidecar_poll_fn(
            sandboxed.id.clone(),
            sandboxed
                .pi_sidecar_source()
                .expect("a resolvable sandbox source"),
            None,
        );
        assert_eq!(poll().map(|o| o.sid).as_deref(), Some(published));
    }

    #[test]
    fn pi_polls_only_what_names_a_pane() {
        // Without the extension there is nothing attributable to observe, and
        // the store is not an answer, so the pane does not poll at all.
        let mut inst = Instance::new("pi-poll", "/tmp/pi-poll");
        inst.tool = "pi".to_string();
        assert!(!inst.supports_session_poller());

        inst.mark_pi_extension_launched_for_test();
        assert!(inst.supports_session_poller());

        // A known id is no reason to stop: `/new` is still this pane's.
        inst.agent_session_id = Some("aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa".to_string());
        assert!(inst.supports_session_poller());

        let mut claude = Instance::new("claude-poll", "/tmp/pi-poll");
        claude.tool = "claude".to_string();
        assert!(claude.supports_session_poller());
    }
    #[test]
    #[serial_test::serial]
    fn managed_capture_repair_honors_contention_backoff() {
        let app = tempfile::tempdir().unwrap();
        let _app_guard = crate::session::test_support::isolate_app_dir_at(app.path());
        let mut inst = tool_instance("gemini", "/tmp/gemini-backoff");
        inst.sandbox_info = Some(test_sandbox("test", Some("/workspace/gemini-backoff")));
        let name = inst.tmux_session().unwrap().name().to_string();
        let live = crate::tmux::LiveSessionSnapshot::from_parts(Some(vec![name]), None);
        admit_sandbox_fixture(&inst);
        inst.capture_poller.set_retry_after(Some(
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        ));

        assert!(!inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.handle().is_none());

        inst.capture_poller.set_retry_after(None);
        std::fs::create_dir_all(inst.sandbox_capture_store_dir().unwrap()).unwrap();
        assert!(inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.is_running());
        inst.capture_poller.stop();
    }

    fn sandboxed_gemini(title: &str, project_path: &str, workdir: &str) -> Instance {
        let mut inst = Instance::new(title, project_path);
        inst.tool = "gemini".to_string();
        inst.status = Status::Running;
        inst.sandbox_info = Some(test_sandbox(&format!("test-{}", inst.id), Some(workdir)));
        inst
    }

    /// The profile walk needs the peer's profile to be enumerated and its row to be
    /// persisted, so publish both and check them before the caller asserts anything.
    fn write_peer(storage: &crate::session::Storage, peer: &Instance) {
        storage
            .update(|instances, _| {
                *instances = vec![peer.clone()];
                Ok(())
            })
            .unwrap();
        assert!(
            crate::session::list_profiles()
                .expect("profile enumeration")
                .iter()
                .any(|profile| profile == storage.profile()),
            "the peer's profile must be enumerated by the walk"
        );
        assert!(
            storage.load().unwrap().iter().any(|row| row.id == peer.id),
            "the published peer must persist to its profile"
        );
    }

    #[test]
    #[serial_test::serial]
    fn managed_capture_exclusivity_is_store_based_across_profiles() {
        let app = tempfile::tempdir().unwrap();
        let _app_guard = crate::session::test_support::isolate_app_dir_at(app.path());
        let backend = crate::agents::SessionCaptureBackend::Gemini;
        let current_storage = crate::session::Storage::new_unwatched("capture-owner-a").unwrap();
        let peer_storage = crate::session::Storage::new_unwatched("capture-owner-b").unwrap();
        let mut current = sandboxed_gemini("current", "/repos/current", "/workspace/current");
        current.source_profile = "capture-owner-a".into();
        let mut peer = sandboxed_gemini("peer", "/repos/peer", "/workspace/peer");
        peer.source_profile = "capture-owner-b".into();
        let shared_store = app.path().join("shared");
        std::fs::create_dir_all(&shared_store).unwrap();
        admit_sandbox_fixture(&peer);
        std::fs::create_dir_all(peer.sandbox_capture_store_dir().unwrap()).unwrap();
        let bind = |instance: &mut Instance, store: &std::path::Path| {
            instance.active_execution = Some(super::ActiveExecution {
                launch_id: uuid::Uuid::new_v4().to_string(),
                binding: crate::session::ExecutionBinding {
                    agent: "gemini".into(),
                    stores: vec![store.to_path_buf()],
                    configuration: Vec::new(),
                    exported_default_store: Some(false),
                    cwd: "/workspace".into(),
                    cwd_filesystem: "host".into(),
                    filesystem: "host".into(),
                },
                capture: Some(super::CaptureContext::Store {
                    root: store.to_path_buf(),
                    cwd: "/workspace".into(),
                }),
                container: None,
                container_cwd: None,
            });
        };
        bind(&mut current, &shared_store);
        bind(&mut peer, &shared_store);
        write_peer(&current_storage, &current);
        write_peer(&peer_storage, &peer);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "inspected mounts override predicted private stores"
        );

        peer.tool = "claude".into();
        write_peer(&peer_storage, &peer);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "configuration changes do not change the running writer"
        );

        let peer_store = app.path().join("distinct");
        std::fs::create_dir_all(&peer_store).unwrap();
        bind(&mut peer, &peer_store);
        write_peer(&peer_storage, &peer);
        assert!(
            current.managed_capture_store_is_exclusive(backend),
            "distinct physical stores do not conflict"
        );
        {
            let _fail_guard = crate::session::FailNextListProfilesGuard::new();
            assert!(
                !current.managed_capture_store_is_exclusive(backend),
                "an unresolvable profile list fails closed rather than granting exclusivity"
            );
        }

        // A peer whose recorded agent is not in the registry cannot say which
        // backend it captures on, so it must refuse before the backend compare.
        let mut unresolved = peer.clone();
        unresolved
            .active_execution
            .as_mut()
            .expect("the peer carries a recorded binding here")
            .binding
            .agent = "not-a-registered-agent".into();
        assert!(
            unresolved.capture_store_dir().is_some(),
            "the peer still resolves its store, so only the agent lookup can refuse"
        );
        write_peer(&peer_storage, &unresolved);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "a peer whose agent does not resolve cannot prove exclusivity"
        );

        peer.active_execution = None;
        write_peer(&peer_storage, &peer);
        assert!(
            current.managed_capture_store_is_exclusive(backend),
            "an unlocated Claude peer must not block Gemini capture"
        );
        peer.tool = "gemini".into();
        write_peer(&peer_storage, &peer);
        assert!(
            current.managed_capture_store_is_exclusive(backend),
            "a peer without an execution context falls back to its own predicted private store"
        );
        // A generation-1 peer's store is the legacy shared root, materialized
        // here so the generation gate is the only thing that can refuse.
        peer.sandbox_store_generation = 1;
        let legacy = peer
            .sandbox_capture_store_path()
            .expect("a generation-1 gemini peer resolves the legacy shared store");
        std::fs::create_dir_all(&legacy).unwrap();
        write_peer(&peer_storage, &peer);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "a peer below the current store generation cannot prove exclusivity"
        );

        let mut unadmitted = sandboxed_gemini("unadmitted", "/repos/unadmitted", "/workspace/u");
        unadmitted.source_profile = "capture-owner-b".into();
        // Materialize the predicted store without certifying it, so a missing directory
        // cannot stand in for the admission check this step names.
        let predicted_store = unadmitted
            .sandbox_capture_store_path()
            .expect("an unadmitted Gemini peer still predicts a private store");
        std::fs::create_dir_all(&predicted_store).unwrap();
        assert_ne!(
            std::fs::canonicalize(&predicted_store).unwrap(),
            std::fs::canonicalize(&shared_store).unwrap(),
            "the unadmitted peer's store must exist and differ from ours, or the refusal is not about certification"
        );
        assert!(
            unadmitted.sandbox_capture_store_dir().is_none(),
            "an unadmitted peer has no private store to compare"
        );
        write_peer(&peer_storage, &unadmitted);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "a peer without certified sandbox content cannot prove exclusivity"
        );

        let missing_store = app.path().join("missing-store");
        bind(&mut peer, &missing_store);
        write_peer(&peer_storage, &peer);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "a peer whose store cannot be canonicalized cannot prove exclusivity"
        );
    }

    #[test]
    #[serial_test::serial]
    fn sandboxed_codex_compares_peers_on_their_private_store() {
        let app = tempfile::tempdir().unwrap();
        let _app_guard = crate::session::test_support::isolate_app_dir_at(app.path());
        let backend = crate::agents::SessionCaptureBackend::Codex;
        let current_storage = crate::session::Storage::new_unwatched("codex-owner-a").unwrap();
        let peer_storage = crate::session::Storage::new_unwatched("codex-owner-b").unwrap();
        let mut current = tool_instance("codex", "/repos/current");
        current.status = Status::Running;
        current.source_profile = "codex-owner-a".into();
        current.sandbox_info = Some(test_sandbox(
            &format!("test-{}", current.id),
            Some("/workspace/current"),
        ));
        admit_sandbox_fixture(&current);
        assert_eq!(
            current
                .source_session_support()
                .map(|(capture, context)| (capture.backend, context)),
            Some((
                backend,
                crate::agents::SessionCaptureContext::ManagedExclusiveStore
            )),
            "sandboxed Codex resolves the only context that must prove store exclusivity"
        );
        write_peer(&current_storage, &current);

        // The self row is skipped only in its own profile, so the same id under
        // another profile is still compared.
        let mut shadow = current.clone();
        shadow.source_profile = "codex-owner-b".into();
        let current_store = current
            .capture_store_dir()
            .and_then(|store| std::fs::canonicalize(&store).ok());
        let shadow_store = shadow
            .capture_store_dir()
            .and_then(|store| std::fs::canonicalize(&store).ok());
        assert!(
            current_store.is_some() && shadow_store == current_store,
            "the same session id under another profile predicts this session's own physical store"
        );
        write_peer(&peer_storage, &shadow);
        assert!(
            !current.managed_capture_store_is_exclusive(backend),
            "a peer that resolves this session's own store cannot prove exclusivity"
        );

        // The reported case: a second sandboxed Codex session, no execution context,
        // and its own instance id giving it a store of its own.
        let mut distinct = tool_instance("codex", "/repos/distinct");
        distinct.status = Status::Running;
        distinct.source_profile = "codex-owner-b".into();
        distinct.sandbox_info = Some(test_sandbox(
            &format!("test-{}", distinct.id),
            Some("/workspace/distinct"),
        ));
        admit_sandbox_fixture(&distinct);
        write_peer(&peer_storage, &distinct);
        assert!(
            current.managed_capture_store_is_exclusive(backend),
            "a second sandboxed Codex session owns a distinct physical store"
        );
    }

    #[test]
    #[serial_test::serial]
    fn managed_capture_lease_serializes_the_physical_store() {
        let app = tempfile::tempdir().unwrap();
        let _app_guard = crate::session::test_support::isolate_app_dir_at(app.path());
        let store = tempfile::tempdir().unwrap();
        let other_store = tempfile::tempdir().unwrap();
        let backend = crate::agents::SessionCaptureBackend::Gemini;
        let first =
            super::try_acquire_managed_capture_lease(backend, store.path()).expect("first owner");
        assert_eq!(
            super::try_acquire_managed_capture_lease(backend, store.path()).unwrap_err(),
            super::LeaseRefusal::Contended,
            "another row using the same store must contend regardless of workspace"
        );
        #[cfg(unix)]
        {
            let alias = app.path().join("store-alias");
            std::os::unix::fs::symlink(store.path(), &alias).unwrap();
            assert_eq!(
                super::try_acquire_managed_capture_lease(backend, &alias).unwrap_err(),
                super::LeaseRefusal::Contended,
                "a symlink to the same physical store must contend"
            );
        }
        assert_eq!(
            super::try_acquire_managed_capture_lease(backend, &app.path().join("missing"))
                .unwrap_err(),
            super::LeaseRefusal::Unresolved,
            "an unresolved store identity fails closed without claiming another owner"
        );
        let distinct = super::try_acquire_managed_capture_lease(backend, other_store.path())
            .expect("a distinct store has a distinct lease");

        drop(first);
        super::try_acquire_managed_capture_lease(backend, store.path())
            .expect("the released store is claimable again");
        drop(distinct);
    }

    /// Repair declines when no live agent pane exists for the row: a terminal outliving the agent
    /// is not something a session-id poller can follow.
    #[test]
    fn repair_declines_without_a_live_agent_pane() {
        let mut inst = Instance::new("repair-no-pane", "/tmp/repair-no-pane");
        inst.tool = "claude".to_string();
        assert!(
            inst.supports_session_poller(),
            "a host claude row resolves support, so the pane lookup is what declines"
        );
        let snapshot = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![]),
            Some(std::collections::HashMap::new()),
        );
        // Present but not running, so the running check does not
        // short-circuit and the handle stays observable.
        inst.capture_poller
            .set_handle(Some(std::sync::Arc::new(std::sync::Mutex::new(
                crate::session::poller::SessionPoller::new(
                    "unstarted".to_string(),
                    "claude".to_string(),
                    None,
                ),
            ))));

        assert!(!inst.reconcile_capture_poller(&snapshot));
        assert!(
            inst.capture_poller.handle().is_some(),
            "decline must happen before the handle is cleared"
        );
    }
    #[test]
    #[serial_test::serial]
    fn repair_preserves_live_parked_rows_for_no_kill_transitions() {
        let app = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);

        for (label, parked) in [("trashed", 1_u8), ("archived", 2), ("both", 3)] {
            let mut inst =
                Instance::new(&format!("repair-{label}"), &format!("/tmp/repair-{label}"));
            inst.source_profile = "repair-parked".into();
            inst.tool = "claude".into();
            inst.status = Status::Running;
            if parked & 1 != 0 {
                inst.trash();
            }
            if parked & 2 != 0 {
                inst.archive();
            }
            // Keep the status stale to prove lifecycle metadata is not a blanket poller gate.
            inst.status = Status::Running;
            let no_live = crate::tmux::LiveSessionSnapshot::from_parts(
                Some(Vec::new()),
                Some(std::collections::HashMap::new()),
            );
            assert!(!inst.reconcile_capture_poller(&no_live));
            assert!(inst.capture_poller.handle().is_none());

            let live = crate::tmux::LiveSessionSnapshot::from_parts(
                Some(vec![crate::tmux::Session::generate_name(
                    &inst.id,
                    &inst.title,
                )]),
                Some(std::collections::HashMap::new()),
            );
            assert!(inst.reconcile_capture_poller(&live));
            assert!(inst.capture_poller.is_running());
            inst.capture_poller.stop();
        }
    }

    #[test]
    #[serial_test::serial]
    fn repair_checks_live_pane_before_resolving_support() {
        let app = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let profile = "repair-guard-order";
        let config_path =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(
            config_path,
            "[[agents.claude.status_rules]]\nstatus = \"running\"\ncontains = \"repair-sentinel\"\n",
        )
        .unwrap();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(profile);

        for (label, parked) in [
            ("active", 0_u8),
            ("trashed", 1),
            ("archived", 2),
            ("both", 3),
        ] {
            assert!(!crate::tmux::status_rules::has_rules(profile, "claude"));
            let mut inst = Instance::new(
                &format!("repair-guard-order-{label}"),
                &format!("/tmp/repair-guard-order-{label}"),
            );
            inst.source_profile = profile.into();
            inst.tool = "claude".into();
            if parked & 1 != 0 {
                inst.trash();
            }
            if parked & 2 != 0 {
                inst.archive();
            }
            let live = crate::tmux::LiveSessionSnapshot::from_parts(
                Some(Vec::new()),
                Some(std::collections::HashMap::new()),
            );

            assert!(!inst.reconcile_capture_poller(&live));
            assert!(
                !crate::tmux::status_rules::has_rules(profile, "claude"),
                "repair resolved support for {label} row without a live agent pane"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn repair_keeps_live_stopped_and_errored_rows_eligible() {
        let app = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);

        for status in [Status::Stopped, Status::Error] {
            let mut inst = Instance::new("repair-status", "/tmp/repair-status");
            inst.source_profile = "repair-status".into();
            inst.tool = "claude".into();
            inst.status = status;
            let live = crate::tmux::LiveSessionSnapshot::from_parts(
                Some(vec![crate::tmux::Session::generate_name(
                    &inst.id,
                    &inst.title,
                )]),
                Some(std::collections::HashMap::new()),
            );

            assert!(inst.reconcile_capture_poller(&live));
            assert!(inst.capture_poller.is_running());
            inst.capture_poller.stop();
        }
    }

    #[test]
    #[serial_test::serial]
    fn repair_keeps_live_pi_rows_eligible() {
        let app = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(app.path());
        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);
        let mut inst = Instance::new("repair-pi", "/tmp/repair-pi");
        inst.source_profile = "repair-pi".into();
        inst.tool = "pi".into();
        inst.mark_pi_extension_launched_for_test();
        let live = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![crate::tmux::Session::generate_name(
                &inst.id,
                &inst.title,
            )]),
            Some(std::collections::HashMap::new()),
        );

        assert!(inst.reconcile_capture_poller(&live));
        assert!(inst.capture_poller.is_running());
        inst.capture_poller.stop();
    }

    /// The live arm is decisive and the derived arm is the fallback only when the scan found
    /// nothing live at all.
    #[test]
    fn poller_seed_name_prefers_the_live_agent_and_falls_back_to_the_derived_name() {
        const ID: &str = "9f2c41d6-0000-4000-8000-000000000001";
        let agent = crate::tmux::Session::generate_name(ID, "Vikings");
        let renamed = crate::tmux::Session::generate_name(ID, "Vikings the sequel");
        // A title sanitizing under TERMINAL_PREFIX: the agent name the name shape alone refuses,
        // which the live scan now answers with because the session says what kind it is.
        let aux_shaped = crate::tmux::Session::generate_name(ID, "term rewriting");

        // (case, what the live scan says, derived name, expected seed)
        type Case<'a> = (&'a str, super::AgentSeed, Option<&'a str>, Option<&'a str>);
        let cases: Vec<Case> = vec![
            (
                "agent pane live",
                super::AgentSeed::Agent(agent.clone()),
                Some(&agent),
                Some(&agent),
            ),
            (
                "live agent under its pre-rename name",
                super::AgentSeed::Agent(agent.clone()),
                Some(&renamed),
                Some(&agent),
            ),
            (
                "live agent whose title reads as a terminal",
                super::AgentSeed::Agent(aux_shaped.clone()),
                Some(&aux_shaped),
                Some(&aux_shaped),
            ),
            (
                "only a terminal outlived the agent",
                super::AgentSeed::NoUniqueAgent,
                Some(&agent),
                None,
            ),
            (
                "nothing live yet",
                super::AgentSeed::NothingLive,
                Some(&agent),
                Some(&agent),
            ),
            (
                "nothing live and no derived name",
                super::AgentSeed::NothingLive,
                None,
                None,
            ),
            (
                "nothing live and an aux-shaped derived name",
                super::AgentSeed::NothingLive,
                Some(&aux_shaped),
                None,
            ),
        ];

        for (case, live, derived, expected) in cases {
            assert_eq!(
                super::poller_seed_name(live, || derived.map(str::to_string), ID).as_deref(),
                expected,
                "{case}"
            );
        }
    }

    /// #3888 end to end: a row titled `term rewriting` whose agent session is live and marked gets
    /// a poller, on that session.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn an_aux_shaped_title_polls_its_marked_agent_pane() {
        let _env_read = crate::session::test_support::EnvGuard::read_lock();
        use std::os::unix::fs::PermissionsExt;

        let _budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);
        let temp = tempfile::tempdir().unwrap();
        let mut inst = Instance::new("term rewriting", "/tmp/aux-shaped-title");
        inst.tool = "claude".to_string();
        let live_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        assert!(
            !crate::tmux::agent_session_belongs_to(&live_name, &inst.id),
            "fixture: this title's agent name is one the name shape refuses"
        );

        // A `tmux` answering every query with that one session, marked as the
        // agent, which is what the real `list-sessions -F` scan reads back.
        let shim = temp.path().join("tmux");
        std::fs::write(
            &shim,
            format!("#!/bin/sh\necho '{live_name}|1789065184|agent'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            temp.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _guard = crate::session::test_support::EnvGuard::set(&[("PATH", path)]);

        assert_eq!(inst.maybe_start_poller(), PollerStart::Started);
        assert!(inst.capture_poller.is_running());
        inst.capture_poller.stop();
    }

    /// The race #3880 describes: repair sees a live agent pane in its snapshot, the agent dies
    /// before `maybe_start_poller` re-queries tmux, and only the paired terminal answers.
    #[test]
    #[serial_test::serial]
    fn repair_declines_when_the_agent_pane_dies_under_the_snapshot() {
        let _isolated = crate::session::test_support::isolate_app_dir();
        let budget = crate::session::poller::test_support::IsolatedBudget::with_ceiling(1);
        let mut inst = Instance::new("term rewriting", "/tmp/agent-died-under-snapshot");
        inst.tool = "claude".to_string();
        let snapshot = crate::tmux::LiveSessionSnapshot::from_parts(
            Some(vec![crate::tmux::Session::generate_name(
                &inst.id, "Vikings",
            )]),
            Some(std::collections::HashMap::new()),
        );
        assert!(
            inst.has_live_agent_pane_in(&snapshot),
            "fixture: the snapshot repair gates on still shows an agent pane"
        );
        assert!(
            !crate::tmux::agent_session_belongs_to(
                &crate::tmux::Session::generate_name(&inst.id, &inst.title),
                &inst.id
            ),
            "fixture: this title's own agent name is aux-shaped, so the live \
             re-query resolves no agent name"
        );

        assert!(!inst.reconcile_capture_poller(&snapshot));

        assert!(
            inst.capture_poller.handle().is_none(),
            "no poller on the wrong pane"
        );
        assert_eq!(budget.active(), 0, "a declined start takes no budget slot");
        assert!(
            !inst.capture_poller.repair().due(std::time::Instant::now()),
            "the decline is re-probed later: the live re-query that found no agent costs a fork"
        );
    }

    /// A launch can replace the execution without tearing the poller down first. Reporting that
    /// poller as this row's start would leave the row watching the launch it just gave up, and the
    /// repair walk skips on a running poller, so nothing would ever replace it.
    #[test]
    fn a_start_does_not_report_another_execution_poller_as_started() {
        let execution = || super::ActiveExecution {
            launch_id: "launch-1".to_string(),
            binding: crate::session::ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: std::path::PathBuf::from("/tmp"),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            },
            capture: None,
            container: None,
            container_cwd: None,
        };
        let mut inst = Instance::new("foreign-poller", "/tmp/foreign-poller");
        let mut poller = crate::session::poller::SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            Some(execution()),
        );
        assert_eq!(
            poller.start(inst.id.clone(), Box::new(|| None), Box::new(|_| {}), None,),
            crate::session::poller::PollerSpawn::Spawned
        );
        let stale = std::sync::Arc::new(std::sync::Mutex::new(poller));
        inst.capture_poller.set_handle(Some(stale.clone()));
        assert!(stale.lock().unwrap().is_running());
        // The launch that replaced the execution installed none of its own.
        inst.active_execution = Some(super::ActiveExecution {
            launch_id: "launch-2".to_string(),
            ..execution()
        });

        inst.maybe_start_poller();

        assert!(
            !stale.lock().unwrap().is_running(),
            "the poller for the superseded launch is stopped, not adopted as this row's"
        );
        assert!(
            inst.capture_poller
                .handle()
                .is_none_or(|held| !std::sync::Arc::ptr_eq(held, &stale)),
            "and the row's slot does not still hold it"
        );
    }
}
