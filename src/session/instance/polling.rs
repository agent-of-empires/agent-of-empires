//! Owning the background `SessionPoller` attached to a running session.

use super::*;
use fs2::FileExt as _;
use sha2::{Digest as _, Sha256};

use crate::session::poller::MANAGED_CAPTURE_RETRY_BACKOFF;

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
        _ = fs2::FileExt::unlock(&self.0);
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
        if reads_sidecar && self.session_id_file_is_foreign() {
            return Ok(PollerStart::NotApplicable);
        }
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
                crate::agents::SessionCaptureBackend::Omp => false,
                crate::agents::SessionCaptureBackend::Pi => self.pi_sidecar_source().is_some(),
                crate::agents::SessionCaptureBackend::Claude
                | crate::agents::SessionCaptureBackend::ExtensionSidecar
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
            | crate::agents::SessionCaptureBackend::ExtensionSidecar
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

    /// Whether this row runs `tool` on `execution`. State stamped for another agent or another
    /// launch describes a row this one no longer is: a swap moves neither the lifecycle counter nor
    /// the capture generation, so nothing else would say the two are different rows.
    pub(crate) fn runs(&self, tool: &str, execution: Option<&ActiveExecution>) -> bool {
        self.tool == tool && self.active_execution.as_ref() == execution
    }

    pub fn held(&self) -> capture_slot::Held<'_> {
        capture_slot::Held {
            tool: &self.tool,
            execution: self.active_execution.as_ref(),
        }
    }

    /// Replace a missing or finished poller once its tmux pane is live.
    ///
    /// OMP pollers reload pane metadata on every tick, so a replacement binds
    /// to the durable generation that won any concurrent restart race.
    pub fn reconcile_capture_poller(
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
    pub fn stop_and_flush_poller(&mut self) {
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
        if let Err(error) = self.stop_and_flush_poller_lifecycle_locked(&storage) {
            tracing::warn!(target: "session.sync", session = %self.id, %error, "final capture failed");
        }
    }

    pub(super) fn stop_and_flush_poller_lifecycle_locked(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> anyhow::Result<()> {
        let native_prime = self.prime_runtime().is_some();
        let flush = if native_prime {
            None
        } else {
            self.flush_published_conversation(storage)
        };
        if !matches!(flush, Some(SidWrite::Failed)) {
            if let Ok(rows) = storage.load() {
                if let Some(row) = rows.into_iter().find(|row| row.id == self.id) {
                    self.adopt_conversation_state(row.conversation_state());
                    self.set_resume_failure(row.resume_failure());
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
                let drained = crate::session::sync::drain_and_persist_session_ids_lifecycle_locked(
                    std::slice::from_mut(self),
                    storage,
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
                let retried = if retry_pi_path {
                    crate::session::sync::drain_and_persist_session_ids_lifecycle_locked(
                        std::slice::from_mut(self),
                        storage,
                    )
                    .map(|_| ())
                } else {
                    Ok(())
                };
                drained.and(retried)
            }
            _ => Ok(()),
        };
        self.capture_poller.drop_handle();
        if native_prime
            && result.is_ok()
            && matches!(
                self.flush_published_conversation(storage),
                Some(SidWrite::Failed)
            )
        {
            return Err(anyhow::anyhow!(
                "could not persist final native Prime publication"
            ));
        }
        result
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

    const CODEX_PUBLISHED: &str = "01a0cfe1-7a89-7e01-b9c0-f57b5f6f86f0";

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
        inst.apply_fresh_launch_intent();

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
                capture_plugin: None,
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
            capture_plugin: None,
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
            capture_plugin: None,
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
