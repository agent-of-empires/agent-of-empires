//! Restart and resume: attest targets before teardown, probe resumed panes,
//! and start fresh on the next attempt after a failed resume.

use super::*;

pub use aoe_daemon_client::ManagedResumeCause;

pub(super) fn managed_resume_cause(error: &anyhow::Error) -> ManagedResumeCause {
    if let Some(cause) = error.downcast_ref::<ManagedResumeCause>() {
        *cause
    } else if error.is::<super::execution::UnattestedOpenCodeSchema>() {
        ManagedResumeCause::OpenCodeSchemaUnattested
    } else if error.is::<super::execution::UnattestedCodexPolicy>() {
        ManagedResumeCause::CodexConversationUnverified
    } else {
        ManagedResumeCause::ExecutionContextUnattested
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message())]
pub(crate) struct ManagedResumeRefused(pub ManagedResumeCause);

/// `HonorAutoResumeSetting` respects configured fresh manual restarts.
/// `Allow` permits resume for sends regardless of that setting. Both policies
/// start fresh when the current ID already failed a native resume probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumeAttemptPolicy {
    HonorAutoResumeSetting,
    Allow,
}

pub(crate) struct LaunchReservation {
    pub(crate) generation: u64,
    pub(crate) title_lock: crate::session::storage::StorageFlock,
    pub(crate) lifecycle_lock: crate::session::storage::StorageFlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeResult {
    Alive,
    Dead,
}

pub(crate) struct ResumeLaunchOptions {
    pub(crate) resume_policy: ResumeAttemptPolicy,
    pub(crate) restart: bool,
    pub(crate) conversation_carry: Option<ConversationCarry>,
}

const RESUME_PROBE_MAX: std::time::Duration = std::time::Duration::from_millis(3000);

const RESUME_PROBE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Grace window we keep observing after the pane stops running its boot
/// shell, before declaring `Alive`. Sized to cover the longest in-pane
/// boot a real agent takes before it would have crashed on a bad sid:
/// opencode (bun-compiled native binary that loads JS, parses argv, and
/// hits the session-not-found path) reaches `pane_dead = true` between
/// ~900ms and ~1100ms after spawn on a warm cache, longer on cold or
/// heavy projects. Healthy resumes pay this entire window once; the pane is
/// fully attachable for the duration so the cost is purely in the synchronous
/// restart path's latency, not in agent responsiveness afterward.
const RESUME_PROBE_POST_SHELL_GRACE: std::time::Duration = std::time::Duration::from_millis(2000);

/// How long a sandboxed resume is watched for its agent dying, when its screen can read idle. Its
/// pane runs `docker exec`, never a shell, so the post-shell grace would start with the pane,
/// before the agent in the container has read its session id.
const RESUME_PROBE_CONTAINER_MAX: std::time::Duration = std::time::Duration::from_secs(10);

impl Instance {
    pub fn restart_with_size(&mut self, size: Option<(u16, u16)>) -> Result<StartOutcome> {
        self.restart_with_size_opts(size, false)
    }

    /// Restart the session, optionally skipping on_launch hooks (e.g. when they
    /// already ran in the background creation poller).
    pub fn restart_with_size_opts(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
    ) -> Result<StartOutcome> {
        self.restart_with_resume_policy(
            size,
            skip_on_launch,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
        )
    }

    pub(crate) fn restart_with_resume_policy(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        resume_policy: ResumeAttemptPolicy,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            false,
            ResumeLaunchOptions {
                resume_policy,
                restart: true,
                conversation_carry: None,
            },
        )
    }

    /// Restart, first removing the sandbox container when `discard_sandbox_container`
    /// is set so the launch recreates it with the current tool's mounts (#3959),
    /// and carrying the conversation into the incoming account's config root
    /// when the swap changed only the account (#4030).
    /// Removal happens only once this restart owns the Launch reservation.
    pub fn restart_discarding_sandbox_container(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        discard_sandbox_container: bool,
        conversation_carry: Option<ConversationCarry>,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            discard_sandbox_container,
            ResumeLaunchOptions {
                resume_policy: ResumeAttemptPolicy::HonorAutoResumeSetting,
                restart: true,
                conversation_carry,
            },
        )
    }

    /// Settle-based pane probe used by the resume-fallback cascade.
    ///
    /// Returns `Dead` immediately if the pane dies or the session evaporates
    /// during the probe window. Returns `Alive` only after the pane has been
    /// off the boot shell for `RESUME_PROBE_POST_SHELL_GRACE` consecutive
    /// time (handles agents whose boot wrapper sits before the agent
    /// crashes on a bad sid), or charitably on full timeout for slow-start
    /// agents. `pane_dead` is the unambiguous signal we trust to fire the
    /// cascade.
    ///
    /// For instances using a shell-wrapper command (`/bin/sh -c '...'`,
    /// agent-override scripts), `is_pane_running_shell` stays true for the
    /// entire probe and the post-shell grace shortcut never fires. Such
    /// instances rely exclusively on `pane_dead`: if the wrapper exits
    /// when the agent crashes, the cascade fires correctly; if the wrapper
    /// holds the pane open past the agent crash (e.g., trailing `sleep`),
    /// the cascade misses it. Pathological shape; not worth special-casing.
    ///
    /// Latency consequence: shell-wrapper instances therefore burn the full
    /// `RESUME_PROBE_MAX` on every healthy resume. Real agents settle in
    /// ~`RESUME_PROBE_POST_SHELL_GRACE`.
    fn probe_settle(
        &self,
        max: std::time::Duration,
        poll: std::time::Duration,
    ) -> Result<ProbeResult> {
        let session = self.tmux_session()?;
        let deadline = std::time::Instant::now() + max;
        let mut first_post_shell: Option<std::time::Instant> = None;
        loop {
            if !session.exists() {
                return Ok(ProbeResult::Dead);
            }
            if session.is_pane_dead() {
                return Ok(ProbeResult::Dead);
            }
            let now = std::time::Instant::now();
            if !session.is_pane_running_shell() {
                #[cfg(test)]
                let entered_post_shell = first_post_shell.is_none();
                let started = *first_post_shell.get_or_insert(now);
                #[cfg(test)]
                if entered_post_shell {
                    tests::post_shell_observed(&session);
                }
                if now.duration_since(started) >= RESUME_PROBE_POST_SHELL_GRACE {
                    return Ok(ProbeResult::Alive);
                }
            } else {
                first_post_shell = None;
            }
            if now >= deadline {
                return Ok(ProbeResult::Alive);
            }
            std::thread::sleep(poll);
        }
    }

    /// [`Self::probe_settle`], except that a sandboxed resume is watched until its agent's
    /// screen reads idle.
    fn probe_resume(&self, sandboxed: bool) -> Result<ProbeResult> {
        if sandboxed {
            if let Some(probe) =
                self.probe_until_idle(RESUME_PROBE_CONTAINER_MAX, RESUME_PROBE_POLL)
            {
                return probe;
            }
        }
        self.probe_settle(RESUME_PROBE_MAX, RESUME_PROBE_POLL)
    }

    /// `Dead` when the pane dies before the agent's screen reads idle by its manifest, else
    /// `Alive` once it does or `max` passes. `None` when the screen cannot read idle, since the
    /// watch could then end only at `max`.
    fn probe_until_idle(
        &self,
        max: std::time::Duration,
        poll: std::time::Duration,
    ) -> Option<Result<ProbeResult>> {
        let session = match self.tmux_session() {
            Ok(session) => session,
            Err(error) => return Some(Err(error)),
        };
        let started = std::time::Instant::now();
        let deadline = started + max;
        #[cfg(test)]
        let mut past_host_grace = false;
        loop {
            if !session.exists() || session.is_pane_dead() {
                return Some(Ok(ProbeResult::Dead));
            }
            #[cfg(test)]
            if !past_host_grace && started.elapsed() >= RESUME_PROBE_POST_SHELL_GRACE {
                past_host_grace = true;
                tests::container_probe_past_host_grace(&session);
            }
            if self.screen_reads_idle(&session)? {
                #[cfg(test)]
                tests::container_probe_read_idle();
                return Some(Ok(ProbeResult::Alive));
            }
            if std::time::Instant::now() >= deadline {
                return Some(Ok(ProbeResult::Alive));
            }
            std::thread::sleep(poll);
        }
    }

    /// Start the session with a one-shot resume fallback.
    ///
    /// Cascade:
    ///   1. If a valid `agent_session_id` is set and the agent supports
    ///      resume, attempt the start (which appends `--resume <sid>` or
    ///      equivalent). Probe the pane via `probe_settle`.
    ///   2. If the pane went dead within the probe window, stop the poller,
    ///      tear down the dead tmux session, preserve the sid, persist a
    ///      `resume_probe_failed_sid` loop-breaker, and return
    ///      `StartOutcome::ResumeFailed`. A dead pane is not proof that the
    ///      sid is invalid, so this path must not clear it or launch fresh.
    ///   3. A launch that pins an already-stored id without resuming it
    ///      (`--session-id <sid>`, or a fork's pre-generated child id) is
    ///      probed the same way, but a death there fails the call outright
    ///      rather than arming the resume loop-breaker: nothing was resumed,
    ///      so there is no resume to break. See `probe_pinned_fresh_launch`.
    ///
    /// `HonorAutoResumeSetting` respects an explicit fresh-launch configuration.
    /// Both policies start fresh on the next attempt after a failed probe,
    /// returning `StartOutcome::FreshAfterFailedResume` with the abandoned ID.
    ///
    /// Latency: only fires the probe when a freshly-created tmux session is
    /// being handed an id AoE already had stored (step 1 or step 3). Healthy
    /// launches on real agents pay `RESUME_PROBE_POST_SHELL_GRACE` (~2s) once
    /// on cold start; warm sessions and brand-new ones pay nothing.
    /// Shell-wrapper command overrides pay the full `RESUME_PROBE_MAX` (~3s) on
    /// every healthy resume because `is_pane_running_shell` never clears for
    /// them; see `probe_settle`. When the failure path fires, add
    /// `kill_clean` (~100ms macOS grace) before returning.
    ///
    /// Acp-mode sessions short-circuit (no tmux pane to probe).
    /// `StartOutcome::Fresh` is honest there: structured view's resume concept lives
    /// in `acp_session_id` and is handled by the ACP supervisor, not
    /// by this cascade.
    pub(crate) fn start_with_resume_fallback(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        resume_policy: ResumeAttemptPolicy,
    ) -> Result<StartOutcome> {
        self.orchestrate_resume_launch(
            size,
            skip_on_launch,
            false,
            ResumeLaunchOptions {
                resume_policy,
                restart: false,
                conversation_carry: None,
            },
        )
    }

    fn orchestrate_resume_launch(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        discard_sandbox_container: bool,
        options: ResumeLaunchOptions,
    ) -> Result<StartOutcome> {
        let profile = self.effective_profile();
        let storage = crate::session::storage::Storage::new(&profile, self.resolve_file_watch())
            .context("failed to open lifecycle lock storage")?;
        self.orchestrate_resume_launch_in(
            &storage,
            size,
            skip_on_launch,
            discard_sandbox_container,
            options,
        )
    }

    pub(crate) fn orchestrate_resume_launch_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        discard_sandbox_container: bool,
        options: ResumeLaunchOptions,
    ) -> Result<StartOutcome> {
        crate::session::validate_instance_id(&self.id)
            .context("refusing to start: AOE_INSTANCE_ID failed validation")?;
        if self.is_structured() {
            return Ok(StartOutcome::Fresh);
        }
        storage.check_available()?;
        if options.restart && self.is_sandboxed() {
            // A `before_start` hook the sandbox login admission needs runs here, before the
            // title lock and lifecycle flock are taken (hooks may call `aoe` on this session)
            // and before anything is stopped or discarded: the checks below then decide on
            // its real environment, and a hook failure is its own error with nothing touched.
            self.resolve_before_start_for_restart(storage, true)?;
        }

        let title_lock = crate::session::storage::acquire_session_title_lock(&self.id)
            .context("failed to acquire instance start title lock")?;
        let lifecycle_lock = storage
            .storage()
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to acquire instance start lock")?;
        self.reconcile_from_store(storage)?;
        if self.is_structured() {
            return Ok(StartOutcome::Fresh);
        }
        self.ensure_startable()?;
        if !options.restart && self.tmux_session()?.exists() {
            return Ok(StartOutcome::Fresh);
        }
        if self.status == Status::Error {
            self.status = Status::Idle;
            self.last_error.clear();
            self.last_error_check = None;
        }
        let generation = self.acquire_lifecycle_reservation(
            storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )?;
        if options.restart && self.is_sandboxed() {
            // Refused before the poller stops or the old container is discarded, so a launch
            // that cannot start leaves the running agent and its container alone. The
            // pre-launch hooks never run for it; the gate in them still covers fresh starts.
            // No host hook runs here, under the title lock and lifecycle flock. The hook the
            // admission needs was resolved before the locks were taken (see the top of this
            // function), and this re-checks on what the session holds right now, strictly: a
            // resolution a concurrent come-up consumed, or that expired while this restart
            // waited for the locks, refuses the restart here, with nothing stopped or
            // discarded, instead of deferring to an admission that runs after the old agent is
            // gone.
            if let Err(error) = self.ensure_sandbox_launchable_strict(storage) {
                self.fail_reserved_launch(storage, generation, &error, false);
                return Err(error);
            }
        }
        if discard_sandbox_container {
            if let Err(error) = self.discard_stale_sandbox_container() {
                self.fail_reserved_launch(storage, generation, &error, false);
                return Err(error);
            }
        }
        self.resume_reserved_launch(
            storage,
            size,
            skip_on_launch,
            LaunchReservation {
                generation,
                title_lock,
                lifecycle_lock,
            },
            options,
        )
    }

    pub(crate) fn resume_reserved_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        reservation: LaunchReservation,
        options: ResumeLaunchOptions,
    ) -> Result<StartOutcome> {
        let generation =
            self.prepare_reserved_launch_hooks(storage, options.restart, reservation)?;
        let hook_result =
            self.run_agent_launch_hooks(skip_on_launch, storage, None, Some(generation));
        self.finish_reserved_launch(storage, size, options, generation, hook_result)
    }
    pub(crate) fn capture_before_restart_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        self.recovered_fork_child = None;
        let awaited = self.conversation_state().awaits_fork_child();
        let captured = self.stop_and_flush_poller_lifecycle_locked(storage);
        self.note_recovered_fork_child(awaited);
        captured
    }

    /// Remember the child that settled a pending fork, so the resume policy keeps it.
    /// `awaited` is whether the fork lacked a child before the capture; the
    /// in-memory intent may still read Fork after a persisted settle.
    fn note_recovered_fork_child(&mut self, awaited: bool) {
        if awaited && self.agent_session_id.is_some() {
            self.recovered_fork_child.clone_from(&self.agent_session_id);
        }
    }

    pub(crate) fn discard_reserved_restart_container(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: u64,
    ) -> Result<()> {
        let planned = if self.is_structured() && self.sandbox_info.is_some() {
            self.ensure_workspace_mount_is_project(storage, true)
        } else {
            Ok(())
        };
        if let Err(error) = planned.and_then(|()| self.discard_stale_sandbox_container()) {
            self.fail_reserved_launch(storage, generation, &error, false);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn prepare_reserved_launch_hooks(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        restart: bool,
        reservation: LaunchReservation,
    ) -> Result<u64> {
        let LaunchReservation {
            generation,
            title_lock,
            lifecycle_lock,
        } = reservation;
        if restart {
            if let Err(error) = self.capture_before_restart_in(storage) {
                self.fail_reserved_launch(storage, generation, &error, false);
                return Err(error);
            }
        }

        drop(lifecycle_lock);
        drop(title_lock);
        Ok(generation)
    }

    pub(super) fn capture_resume_launch_target_in(&mut self, stores: CaptureStorage<'_>) {
        if !self.can_recover_launch_child() {
            return;
        }
        if let Some(observation) = self.capture_freshest_conversation_in(stores) {
            if self.recovers_launch_child(Some(&observation.sid)) {
                self.apply_conversation_observation(&observation);
                self.settle_recovered_fork();
            }
        }
    }

    /// Validate a requested resume independently of the cascade's retry policy.
    pub(super) fn preflight_resume_launch(&self) -> Result<()> {
        if !self.force_fresh_next_launch && self.conversation_target().is_some() {
            if let Some(execution) = self.resolve_launch_execution()? {
                let validate_target = !matches!(self.resume_intent, ResumeIntent::Default)
                    || self
                        .conversation_target()
                        .and_then(|(_, binding, _)| binding)
                        .is_some_and(ConversationBinding::is_known);
                if validate_target && !self.validate_prime_fork_handoff(&execution)? {
                    self.validate_conversation_target(
                        &execution.binding,
                        execution.target_session_id.as_deref(),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// A recovered fork child skips the policy, as the pending fork did.
    fn capture_then_apply_resume_policy(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        resume_policy: ResumeAttemptPolicy,
    ) -> Option<String> {
        let awaited = self.conversation_state().awaits_fork_child();
        self.capture_resume_launch_target_in(CaptureStorage::Scoped(storage));
        self.note_recovered_fork_child(awaited);
        let recovered_fork = self
            .recovered_fork_child
            .take()
            .is_some_and(|sid| self.agent_session_id.as_deref() == Some(sid.as_str()));
        (!recovered_fork)
            .then(|| self.apply_resume_policy(resume_policy))
            .flatten()
    }

    pub(crate) fn finish_reserved_launch(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        size: Option<(u16, u16)>,
        options: ResumeLaunchOptions,
        generation: u64,
        hook_result: Result<()>,
    ) -> Result<StartOutcome> {
        self.launch_created_pane = false;
        let (_title_lock, _lifecycle_lock) =
            self.reacquire_launch_locks_after_hooks(storage, generation, hook_result)?;
        let ResumeLaunchOptions {
            resume_policy,
            restart,
            conversation_carry,
        } = options;
        // Capture may refresh memory, but publication must compare against durable prior state.
        let prior = self.conversation_state();
        let skipped_failed_resume_sid =
            self.capture_then_apply_resume_policy(storage, resume_policy);
        if let Err(error) = self.preflight_resume_launch() {
            self.adopt_conversation_state(prior);
            self.fail_reserved_launch(storage, generation, &error, false);
            return Err(error);
        }
        if std::mem::take(&mut self.force_fresh_next_launch) {
            self.resume_intent = ResumeIntent::Cleared;
        }
        let result = (|| {
            let mut prepared =
                self.stop_carry_and_prepare_in(storage, restart, conversation_carry, prior)?;
            prepared.require_conversation_publication |= skipped_failed_resume_sid.is_some();
            let launch_outcome = self.spawn_prepared_launch(size, storage, prepared)?;
            let outcome =
                self.finish_resume_launch(launch_outcome, skipped_failed_resume_sid, storage)?;
            self.commit_lifecycle_launch(storage, generation, restart)?;
            Ok(outcome)
        })();
        if let Err(error) = result {
            self.fail_reserved_launch(storage, generation, &error, true);
            return Err(error);
        }
        result
    }

    /// Tear down the outgoing pane, carry the conversation, then build the
    /// launch command, in that order.
    ///
    /// The order is load-bearing at both ends, which is why all three steps
    /// live here rather than spread through the cascade. The outgoing agent
    /// appends to its transcript for as long as it runs, so a carry before the
    /// teardown copies a file that is still growing, and the incoming
    /// account's copy is never repaired once published. And
    /// `build_launch_command` chooses `--resume <sid>` or `--session-id <sid>`
    /// from whether the incoming account's transcript exists, so a carry after
    /// it pins an id the agent then rejects as already in use, killing the pane
    /// (#3399).
    fn stop_carry_and_prepare_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        restart: bool,
        conversation_carry: Option<ConversationCarry>,
        expected: ConversationState,
    ) -> Result<PreparedLaunch> {
        let publication = if restart {
            self.prime_root_publication(true)
        } else {
            None
        };
        if restart {
            self.kill_for_restart()?;
        }
        if let Some(carry) = conversation_carry {
            self.absorb_published_prime_session(publication);
            // Only the default conversation may be refreshed from a final
            // observation: under Use/Fork/Cleared the launch names a specific
            // conversation, and an outgoing sidecar must not rebind it
            // (launch_command's preparation applies the same gate).
            if matches!(self.resume_intent, ResumeIntent::Default) {
                if let Some(observation) =
                    self.capture_freshest_conversation_in(CaptureStorage::Scoped(storage))
                {
                    self.apply_conversation_observation(&observation);
                }
            }
            let original = self.agent_session_binding.clone();
            let relocated = match carry.run_for(self) {
                Ok(relocated) => relocated,
                Err(error) => {
                    self.adopt_conversation_state(expected);
                    return Err(error);
                }
            };
            let excluded = original
                .filter(|binding| self.retroactive_capture_excludes.insert(binding.clone()));
            let mut prepared =
                self.prepare_launch_command_in(CaptureStorage::Scoped(storage), expected)?;
            if let Some(binding) = excluded {
                self.retroactive_capture_excludes.remove(&binding);
            }
            prepared.require_conversation_publication |= relocated;
            return Ok(prepared);
        }
        let stores = CaptureStorage::Scoped(storage);
        let prepared = self.prepare_launch_command_in(stores, expected)?;
        if restart {
            return self.refresh_prepared_prime_launch_after_pane_stop_in(
                stores,
                prepared,
                publication,
            );
        }
        Ok(prepared)
    }

    #[cfg(test)]
    fn stop_carry_and_prepare(
        &mut self,
        restart: bool,
        conversation_carry: Option<ConversationCarry>,
        expected: ConversationState,
    ) -> Result<PreparedLaunch> {
        let storage =
            crate::session::storage::Storage::new_unwatched(&self.effective_profile()).unwrap();
        self.stop_carry_and_prepare_in(&storage, restart, conversation_carry, expected)
    }

    /// A failure fails the restart: relaunching into the old container would run the new tool
    /// against the previous tool's config store.
    fn discard_stale_sandbox_container(&self) -> Result<()> {
        if !self.is_sandboxed() {
            return Ok(());
        }
        let container = DockerContainer::from_session_id(&self.id);
        match container.discard() {
            crate::containers::Teardown::Removed => {
                tracing::info!(
                    target: "containers.runtime",
                    session = %self.id,
                    "removed sandbox container; it will be recreated on start"
                );
                Ok(())
            }
            crate::containers::Teardown::AlreadyGone => Ok(()),
            crate::containers::Teardown::Failed(e) => anyhow::bail!(
                "failed to remove sandbox container {}; remove it before restarting, or the \
                 restart reuses it: {e}",
                container.name
            ),
        }
    }

    fn apply_resume_policy(&mut self, resume_policy: ResumeAttemptPolicy) -> Option<String> {
        if self.resume_intent != ResumeIntent::Default {
            return None;
        }
        let sid = self.agent_session_id.as_deref()?;
        let resume_allowed_by_policy = match resume_policy {
            ResumeAttemptPolicy::Allow => true,
            ResumeAttemptPolicy::HonorAutoResumeSetting => {
                crate::session::config::profile_config::resolve_config_or_warn(
                    &self.effective_profile(),
                )
                .session
                .auto_resume_on_restart
            }
        };
        if is_valid_session_id(sid)
            && self.supports_native_resume()
            && self.resume_probe_failed_sid.as_deref() == Some(sid)
        {
            let sid = sid.to_owned();
            self.force_fresh_next_launch = true;
            return Some(sid);
        }
        if !resume_allowed_by_policy {
            if self.status_agent().is_some() || self.default_selector_agent().is_some() {
                self.force_fresh_next_launch = true;
            }
            return None;
        }
        None
    }

    /// Fail the launch when a fresh-but-pinned start (`--session-id <sid>` on
    /// an id the session already had stored) died inside the probe window.
    ///
    /// The agent rejects a `--session-id` it considers live ("Session ID ... is
    /// already in use") and exits at once. `remain-on-exit` then holds the dead
    /// pane, so the tmux name stays claimed and every later start sees an
    /// existing session and no-ops without saying why. Returning `Err` routes
    /// through `fail_reserved_launch`, which tears the corpse down and records
    /// the pane's own message on the session. See #3399.
    ///
    /// Latency: the same window a resume attempt pays, sandboxed included, on the two launch
    /// shapes that can carry a doomed id. A brand-new session never reaches here.
    fn probe_pinned_fresh_launch(&mut self, sid: &str) -> Result<()> {
        let probe = self.probe_resume(self.is_sandboxed());
        if matches!(probe, Ok(ProbeResult::Alive)) {
            return Ok(());
        }
        self.capture_poller.clear();
        probe?;
        let detail = self.dead_pane_detail();
        anyhow::bail!("agent exited immediately when pinned to session id {sid}{detail}")
    }

    /// Last line of the agent's own output in the dead pane, as a ": <line>"
    /// suffix for an error message. `remain-on-exit` keeps the content
    /// readable, so this surfaces the agent's diagnosis ("Session ID ... is
    /// already in use") rather than a generic failure. tmux appends its own
    /// `Pane is dead (status N)` banner below that output; skip it, since the
    /// caller already knows the pane died.
    ///
    /// `capture_pane` captures with `-e`, so the agent's line still carries the
    /// SGR sequences it was printed with (an agent error line is routinely red).
    /// Strip them before this lands in `last_error`, which is persisted and
    /// rendered as plain text by the TUI and the dashboard; stripping first also
    /// keeps the banner filter working when `remain-on-exit-format` is styled.
    fn dead_pane_detail(&self) -> String {
        self.tmux_session()
            .ok()
            .and_then(|session| session.capture_pane(20).ok())
            .and_then(|output| {
                crate::tmux::utils::strip_ansi(&output)
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with("Pane is dead"))
                    .map(|line| format!(": {line}"))
            })
            .unwrap_or_default()
    }

    fn should_probe_pinned_fresh_launch(&self, sid: Option<&str>) -> bool {
        sid.is_some_and(is_valid_session_id) && self.supports_native_resume()
    }

    fn finish_resume_launch(
        &mut self,
        launch_outcome: LaunchSidOutcome,
        skipped_failed_resume_sid: Option<String>,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<StartOutcome> {
        let (attempted_sid, pinned_prior_sid) = match launch_outcome {
            LaunchSidOutcome::Existing { sid }
                if is_valid_session_id(&sid) && self.supports_native_resume() =>
            {
                (Some(sid), None)
            }
            LaunchSidOutcome::Fresh { pinned_prior_sid }
                if self.should_probe_pinned_fresh_launch(pinned_prior_sid.as_deref()) =>
            {
                (None, pinned_prior_sid)
            }
            _ => (None, None),
        };
        let Some(stale_sid) = attempted_sid else {
            if let Some(sid) = pinned_prior_sid {
                self.probe_pinned_fresh_launch(&sid)?;
            }
            return Ok(match skipped_failed_resume_sid {
                Some(sid) => StartOutcome::FreshAfterFailedResume { sid },
                None => StartOutcome::Fresh,
            });
        };

        let probe = match self.probe_resume(self.is_sandboxed()) {
            Ok(probe) => probe,
            Err(error) => {
                self.capture_poller.clear();
                return Err(error);
            }
        };
        if probe == ProbeResult::Alive {
            return Ok(StartOutcome::Resumed);
        }

        tracing::warn!(
            target: "session.store",
            "start: resume with sid {} for session {} crashed pane within probe; \
             preserving sid and marking resume failure",
            stale_sid,
            self.id,
        );
        self.capture_poller.clear();
        self.resume_probe_failed_sid = Some(stale_sid.clone());
        self.mark_resume_probe_failed(storage, &stale_sid)?;
        let killed = self.kill_clean_locked();
        // Only the sid is kept for the retry; the reservation still fences
        // a replacement from the sweep.
        self.release_scope()?;
        killed.with_context(|| format!("kill_clean before resume fallback for {}", self.id))?;
        self.status = Status::Error;
        self.last_error.set(format!(
            "resume failed for sid {}; preserved for explicit retry",
            stale_sid
        ));
        self.last_error_check = Some(std::time::Instant::now());
        Ok(StartOutcome::ResumeFailed { sid: stale_sid })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::session::instance::launch_command::build_resume_flags;
    use crate::session::instance::test_helpers::{install_aliases, seed_claude_transcript};
    use serial_test::serial;
    use tempfile::tempdir;
    #[test]
    #[serial]
    #[serial(hook_base)]
    fn fresh_publication_keeps_the_durable_cas_baseline() {
        use crate::session::instance::test_helpers::write_sidecar;
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        let _agent = install_fake_claude(temp.path(), "#!/bin/sh\nexec sleep 60\n");
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let (old, fresh) = (
            "11111111-2222-4333-8444-555555555555",
            "66666666-7777-4888-8999-aaaaaaaaaaaa",
        );
        let mut inst = Instance::new("fresh-publication", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = "fresh-publication".into();
        seed_claude_transcript(&mut inst, old);
        seed_claude_transcript(&mut inst.clone(), fresh);
        let binding = inst.resolve_native_execution(None).unwrap().binding;
        let launch_id = uuid::Uuid::new_v4().to_string();
        let directory = write_sidecar(&inst.id, old);
        let leaf = crate::hooks::session_id_leaf(Some(&launch_id)).unwrap();
        inst.active_execution = Some(ActiveExecution {
            launch_id: launch_id.clone(),
            binding,
            capture: Some(CaptureContext::Hooks(directory.join(leaf.as_ref()))),
            container: None,
            container_cwd: None,
        });
        let storage = crate::session::Storage::new_unwatched(&inst.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let generation = inst
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
        crate::hooks::write_session_id_via_guard(&inst.id, fresh, Some(&launch_id)).unwrap();
        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(old)
        );
        assert_eq!(inst.capture_freshest_conversation().unwrap().sid, fresh);
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        let outcome = inst
            .finish_reserved_launch(
                &storage,
                None,
                ResumeLaunchOptions {
                    resume_policy: ResumeAttemptPolicy::Allow,
                    restart: true,
                    conversation_carry: None,
                },
                generation,
                Ok(()),
            )
            .unwrap();
        assert_eq!(outcome, StartOutcome::Resumed);
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.agent_session_id.as_deref(), Some(fresh));
        assert_eq!(
            stored.agent_session_binding.as_ref().unwrap().session_id,
            fresh
        );
        assert_ne!(
            stored.active_execution.as_ref().unwrap().launch_id,
            launch_id
        );
        assert_eq!(stored.active_execution, inst.active_execution);
        assert_eq!(
            inst.restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
                .unwrap(),
            StartOutcome::Resumed
        );
        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(fresh)
        );
        inst.kill_clean_in(&storage).unwrap();
    }

    #[test]
    #[serial]
    fn explicit_fresh_configuration_clears_opaque_wrapper_identity() {
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, wait_for_pane_command, TmuxTestSession,
        };
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let ready = temp.path().join("agent-ready");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$$\" > {}\nexec /bin/sleep 60\n",
            shell_escape(ready.to_str().unwrap())
        );
        let _agent = install_fake_claude(temp.path(), &script);
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let profile = "opaque-fresh-policy";
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "[session]\nauto_resume_on_restart=false\n").unwrap();
        let mut inst = Instance::new("opaque-fresh-policy", project.to_str().unwrap());
        inst.tool = "claude".into();
        inst.command = "claude".into();
        inst.source_profile = profile.into();
        let sid = "11111111-2222-4333-8444-555555555555";
        seed_claude_transcript(&mut inst, sid);
        inst.command = format!(
            "/bin/sh -c 'exec {}'",
            temp.path().join("bin/claude").display()
        );
        assert!(!inst.supports_native_resume());
        let before = inst.conversation_state();
        let storage = crate::session::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "exec sleep 60"])
            .output()
            .unwrap()
            .status
            .success());
        let pane = only_pane_id(&name);
        wait_for_pane_command(&pane, "sleep");
        let process = pane_field(&pane, "#{pane_pid}");
        assert!(inst
            .restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
            .is_err());
        assert_eq!(only_pane_id(&name), pane);
        assert_eq!(pane_field(&pane, "#{pane_pid}"), process);
        assert_eq!(storage.load().unwrap()[0].conversation_state(), before);
        let outcome = inst
            .restart_with_resume_policy(None, true, ResumeAttemptPolicy::HonorAutoResumeSetting)
            .unwrap();
        assert_eq!(outcome, StartOutcome::Fresh);
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.agent_session_id, None);
        assert_eq!(stored.agent_session_binding, None);
        assert_eq!(stored.resume_intent, ResumeIntent::Default);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "opaque wrapper did not run its agent"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(crate::process::worker::is_pid_alive(pid));
        assert_ne!(pane_field(&only_pane_id(&name), "#{pane_pid}"), process);
        inst.kill_clean_in(&storage).unwrap();
    }

    #[test]
    #[serial]
    fn managed_resume_refusal_preserves_the_live_pane_and_capture_generation() {
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, tmux_available, wait_for_pane_command, TmuxTestSession,
        };
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let _omp = crate::session::test_support::install_login_shell_path_command(
            temp.path(),
            "omp",
            "#!/bin/sh\nexec sleep 60\n",
        );
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let sid = "11111111-2222-4333-8444-555555555555";
        let mut inst = Instance::new("managed-resume-refusal", project.to_str().unwrap());
        inst.tool = "omp".into();
        inst.command = "omp".into();
        inst.source_profile = "managed-resume-refusal".into();
        inst.agent_session_id = Some(sid.into());
        inst.omp_capture_generation = Some("original-generation".into());
        let store = temp.path().join("store");
        std::fs::create_dir(&store).unwrap();
        inst.extra_args = format!("--session-dir {}", shell_escape(store.to_str().unwrap()));
        let transcript = store.join("original.jsonl");
        let header = |id: &str, cwd: &std::path::Path| {
            format!(
                "{}\n",
                serde_json::json!({"type": "session", "id": id, "cwd": cwd})
            )
        };
        std::fs::write(&transcript, header(sid, &project)).unwrap();
        let binding = inst
            .asserted_resume_binding(sid, Some(&transcript))
            .unwrap();
        inst.resolve_native_execution(Some((sid, Some(&binding), false)))
            .unwrap();
        let mut no_path = binding.clone();
        no_path.transcript_path = None;
        let mut missing_file = binding.clone();
        missing_file.transcript_path = Some(store.join("missing.jsonl"));
        let mut outside_store = binding.clone();
        let outside = temp.path().join("outside.jsonl");
        std::fs::write(&outside, header(sid, &project)).unwrap();
        outside_store.transcript_path = Some(outside);
        let mut wrong_sid = binding.clone();
        let other_sid = store.join("other-id.jsonl");
        std::fs::write(
            &other_sid,
            header("66666666-7777-4888-8999-aaaaaaaaaaaa", &project),
        )
        .unwrap();
        wrong_sid.transcript_path = Some(other_sid);
        let mut wrong_cwd = binding.clone();
        let other_cwd = store.join("other-cwd.jsonl");
        std::fs::write(&other_cwd, header(sid, temp.path())).unwrap();
        wrong_cwd.transcript_path = Some(other_cwd);
        let mut wrong_filesystem = binding.clone();
        wrong_filesystem.execution.as_mut().unwrap().filesystem = "other".into();
        use ManagedResumeCause::{ExecutionContextUnattested, OmpTranscriptBindingRequired};
        let cases = [
            (None, OmpTranscriptBindingRequired),
            (
                Some(ConversationBinding::unknown(sid)),
                OmpTranscriptBindingRequired,
            ),
            (Some(no_path), OmpTranscriptBindingRequired),
            (Some(missing_file), ExecutionContextUnattested),
            (Some(outside_store), ExecutionContextUnattested),
            (Some(wrong_sid), ExecutionContextUnattested),
            (Some(wrong_cwd), ExecutionContextUnattested),
            (Some(wrong_filesystem), ExecutionContextUnattested),
        ];
        let storage =
            crate::session::storage::Storage::new_unwatched(&inst.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "exec sleep 60"])
            .output()
            .unwrap()
            .status
            .success());
        let pane = only_pane_id(&name);
        wait_for_pane_command(&pane, "sleep");
        let process = pane_field(&pane, "#{pane_pid}");
        for (binding, expected) in cases {
            for intent in [ResumeIntent::Default, ResumeIntent::Use(sid.into())] {
                inst.resume_intent = intent.clone();
                inst.agent_session_binding = binding.clone();
                inst.resume_binding = binding.clone();
                let before = inst.conversation_state();
                let failed_probe = matches!(intent, ResumeIntent::Use(_));
                storage
                    .update(|rows, _| {
                        rows[0].resume_intent = intent.clone();
                        rows[0].agent_session_binding = binding.clone();
                        rows[0].resume_binding = binding.clone();
                        rows[0].resume_probe_failed_sid = failed_probe.then(|| sid.into());
                        Ok(())
                    })
                    .unwrap();
                let error = inst
                    .restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
                    .unwrap_err();
                assert_eq!(managed_resume_cause(&error), expected, "{error:#}");
                if intent == ResumeIntent::Default {
                    assert_eq!(
                        error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                        expected
                    );
                }
                assert_eq!(only_pane_id(&name), pane);
                assert_eq!(pane_field(&pane, "#{pane_pid}"), process);
                assert_eq!(pane_field(&pane, "#{pane_dead}"), "0");
                assert_eq!(inst.conversation_state(), before);
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(stored.conversation_state(), before);
                assert_eq!(
                    stored.omp_capture_generation.as_deref(),
                    Some("original-generation")
                );
                assert_eq!(
                    stored.resume_probe_failed_sid.as_deref(),
                    failed_probe.then_some(sid)
                );
                assert!(stored.lifecycle_reservation.is_none());
                assert_eq!(
                    std::fs::read_to_string(&transcript).unwrap(),
                    header(sid, &project)
                );
            }
        }
    }

    #[test]
    #[serial]
    fn cleared_bare_wrapper_launch_does_not_invent_a_managed_identity() {
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&temp.path().join("app"));
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", temp.path().to_path_buf()),
            ("CLAUDE_CONFIG_DIR", temp.path().join(".claude")),
        ]);
        let old = "11111111-2222-4333-8444-555555555555";
        for (label, failed_probe) in [("loop-breaker", true), ("policy", false)] {
            let profile = format!("bare-wrapper-cleared-{label}");
            let path =
                crate::session::config::profile_config::get_profile_config_path(&profile).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path,
                "[session]\nauto_resume_on_restart = false\n[session.agent_detect_as]\nwork-claude = \"claude\"\n"
            ).unwrap();
            let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
            let mut inst = Instance::new(label, temp.path().to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = "work-claude".into();
            inst.command = "work-claude".into();
            inst.agent_session_id = Some(old.into());
            inst.resume_probe_failed_sid = failed_probe.then(|| old.into());
            assert!(inst.execution_agent().is_err());
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();

            assert_eq!(
                inst.apply_resume_policy(ResumeAttemptPolicy::HonorAutoResumeSetting),
                failed_probe.then(|| old.into())
            );
            let expected = inst.apply_fresh_launch_intent();
            let prepared = inst.prepare_launch_command(expected.clone()).unwrap();
            assert!(inst.agent_session_id.is_none());
            assert!(!prepared.is_existing);
            let command = prepared.command.unwrap();
            assert!(!command.contains("--session-id"), "{command}");
            assert!(!command.contains("--resume"), "{command}");
            assert_eq!(
                inst.persist_session_id(&profile, &expected),
                SidPersistOutcome::Published
            );
            let row = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == inst.id)
                .unwrap();
            assert!(row.agent_session_id.is_none());
            assert_eq!(row.resume_probe_failed_sid, None);
            assert_eq!(row.resume_intent, ResumeIntent::Default);
            let expected = inst.conversation_state();
            let second = inst.prepare_launch_command(expected.clone()).unwrap();
            assert!(!second.is_existing);
            assert_eq!(inst.conversation_state(), expected);
            assert!(!second.command.unwrap().contains("--session-id"));

            for intent in [
                ResumeIntent::Use(old.into()),
                ResumeIntent::Fork { from: old.into() },
            ] {
                let mut explicit = row.clone();
                explicit.resume_intent = intent;
                assert!(explicit
                    .prepare_launch_command(explicit.conversation_state())
                    .is_err());
            }
        }
    }

    /// Pins the order inside `stop_carry_and_prepare`: the launch command is
    /// built from whether the incoming account's transcript exists, so the
    /// carry has to have published it by then. Preparing first yields
    /// `--session-id <sid>` on an id the agent rejects as already in use once
    /// the carry creates the transcript (#3399, #4030).
    #[test]
    #[serial]
    fn carry_runs_before_the_launch_command_picks_its_resume_flag() {
        const SID: &str = "11111111-2222-3333-4444-555555555555";
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let stub = tempdir().unwrap();
        let _claude = install_fake_claude(stub.path(), "#!/bin/sh\nexit 1\n");
        let home = dirs::home_dir().expect("home");
        let app_dir = crate::session::get_app_dir().expect("app dir");
        std::fs::create_dir_all(&app_dir).expect("app dir");
        std::fs::write(
            app_dir.join("config.toml"),
            "[session.agent_detect_as]\n\
             claude-1 = \"claude\"\n\
             claude-2 = \"claude\"\n\
             \n\
             [session.agent_config_dir]\n\
             claude-1 = \"~/dot-claude-1\"\n\
             claude-2 = \"~/dot-claude-2\"\n",
        )
        .expect("config");
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);

        let project = home.join("project");
        std::fs::create_dir_all(&project).expect("project");
        let mut inst = Instance::new("t", project.to_str().unwrap());
        inst.tool = "claude-1".to_string();
        inst.detect_as = "claude".to_string();
        // The renamed-wrapper shape these per-account tools take: a bare token
        // the launch shell resolves, which keeps native resume available.
        inst.command = "claude".to_string();
        inst.agent_session_id = Some(SID.to_string());

        // The outgoing account holds the conversation, the incoming one does not.
        let encoded = crate::session::capture::encode_claude_project_path(
            &crate::session::capture::canonicalize_or_raw(project.to_str().unwrap())
                .to_string_lossy(),
        );
        let seeded = home.join("dot-claude-1").join("projects").join(&encoded);
        std::fs::create_dir_all(&seeded).expect("seed dir");
        std::fs::write(seeded.join(format!("{SID}.jsonl")), "conversation\n").expect("seed");
        inst.agent_session_binding =
            Some(inst.asserted_resume_binding(SID, None).expect("binding"));

        let carry = match crate::session::conversation_carry::classify(&inst, &profile, "claude-2")
        {
            crate::session::conversation_carry::ToolSwap::KeepConversation(Some(carry)) => carry,
            other => panic!("expected a planned carry, got {other:?}"),
        };
        inst.swap_account("claude-2");
        let expected = inst.conversation_state();
        let prepared = inst
            .stop_carry_and_prepare(false, Some(carry), expected)
            .expect("prepare");

        assert!(
            prepared.is_existing,
            "the carried transcript must be visible when the flag is chosen"
        );
        assert!(
            prepared
                .command
                .as_deref()
                .is_some_and(|command| command.contains(&format!("--resume {SID}"))),
            "expected --resume on the carried conversation, got: {:?}",
            prepared.command
        );
        let resumed = inst
            .resolve_native_execution(inst.conversation_target())
            .expect("execution");
        assert_eq!(
            resumed.binding.stores.first(),
            Some(&home.join("dot-claude-2").canonicalize().unwrap()),
            "account swap must consume target store"
        );
    }
    /// A sandboxed resume is watched past the host's 2 s grace until its agent's screen reads
    /// idle. Each fake lives until the test ends it, so rows assert order, not timing: the
    /// sandboxed agent dies only once the probe has watched past the host's grace.
    #[test]
    #[serial]
    fn a_sandboxed_resume_is_watched_until_its_screen_reads_idle() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        const LIVES: &str = "exec cat";
        const PROMPT: &str = "printf '%s\\n%s\\n%s\\n' ──────── '❯ ' ────────; exec cat";
        // (script, sandboxed, end the agent once the probe is past the host grace, want, whether the
        // probe accepted an idle screen rather than waiting out its deadline, a pinned fresh launch)
        for (script, sandboxed, end_past_grace, want, read_idle, pinned) in [
            (LIVES, true, true, ProbeResult::Dead, false, false),
            (LIVES, false, false, ProbeResult::Alive, false, false),
            (PROMPT, true, false, ProbeResult::Alive, true, false),
            (LIVES, true, true, ProbeResult::Dead, false, true),
        ] {
            READ_IDLE.with(|seen| seen.set(false));
            let mut inst = Instance::new("probe-idle", "/tmp");
            inst.tool = "claude".to_string();
            if pinned {
                inst.sandbox_info = Some(crate::session::SandboxInfo {
                    provider: None,
                    enabled: true,
                    container_id: None,
                    image: "alpine".to_string(),
                    container_name: "probe-idle".to_string(),
                    extra_env: None,
                    custom_instruction: None,
                    before_start_env: Vec::new(),
                    before_start_hook_env: Vec::new(),
                    container_workdir: None,
                    workspace_root_identity: None,
                });
            }
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
            let mut args: Vec<String> = ["new-session", "-d", "-s", &name, "-x", "80", "-y", "24"]
                .map(String::from)
                .into();
            args.extend(["sh".to_string(), "-c".to_string(), script.to_string()]);
            crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
            crate::tmux::utils::append_remain_on_exit_args(&mut args, &name);
            assert!(crate::tmux::tmux_command()
                .args(args)
                .status()
                .unwrap()
                .success());
            crate::tmux::refresh_session_cache();
            let ended = std::rc::Rc::new(std::cell::Cell::new(false));
            if end_past_grace {
                let ended = ended.clone();
                let observer: PostShellCallback = Box::new(move |session| {
                    // EOF on the tty ends `cat`, so the pane dies.
                    assert!(crate::tmux::tmux_command()
                        .args(["send-keys", "-t", session.name(), "C-d"])
                        .status()
                        .unwrap()
                        .success());
                    ended.set(true);
                });
                PAST_GRACE_OBSERVER.with(|slot| *slot.borrow_mut() = Some(observer));
            }
            let probed = if pinned {
                match inst.probe_pinned_fresh_launch("11111111-2222-3333-4444-555555555555") {
                    Ok(()) => ProbeResult::Alive,
                    Err(_) => ProbeResult::Dead,
                }
            } else {
                inst.probe_resume(sandboxed).unwrap()
            };
            assert_eq!(
                probed, want,
                "{script} sandboxed={sandboxed} pinned={pinned}"
            );
            assert_eq!(
                ended.get(),
                end_past_grace,
                "{script} sandboxed={sandboxed}"
            );
            assert_eq!(
                READ_IDLE.with(std::cell::Cell::get),
                read_idle,
                "{script} sandboxed={sandboxed}: idle accepted"
            );
            PAST_GRACE_OBSERVER.with(|slot| slot.borrow_mut().take());
        }
    }

    /// The container watch runs only for an agent whose screen can read idle; for any other it
    /// could end only at its deadline. Deadline zero, so a watch polls once and nothing is timed.
    #[test]
    #[serial]
    fn a_sandboxed_resume_is_watched_only_where_its_screen_can_read_idle() {
        if !crate::tmux::is_tmux_available() {
            return;
        }
        let _app = crate::session::test_support::isolate_app_dir();
        const CONFIGURED: &str = "configured-rules-probe";
        let _rules = crate::tmux::status_rules::ProfileRegistryGuard::take(CONFIGURED);
        let mut config = crate::session::Config::default();
        config
            .agents
            .entry("claude".to_string())
            .or_default()
            .status_rules = vec![crate::session::config::StatusRule {
            status: crate::agents::HookStatus::Running,
            contains: Some("never-on-screen".to_string()),
            regex: None,
        }];
        crate::tmux::status_rules::install_from_config(CONFIGURED, &config);
        // (tool, profile, watched)
        let rows = [
            ("antigravity", "", false),
            ("copilot", "", false),
            ("droid", "", false),
            ("gemini", "", false),
            ("omp", "", false),
            ("opencode", "", false),
            ("pi", "", false),
            ("qwen", "", false),
            ("vibe", "", false),
            ("claude", CONFIGURED, false),
            ("claude", "", true),
            ("codex", "", true),
            ("cursor", "", true),
            ("hermes", "", true),
        ];
        let mut wrong = Vec::new();
        for (tool, profile, watched) in rows {
            READ_IDLE.with(|seen| seen.set(false));
            let mut inst = Instance::new("probe-idle", "/tmp");
            inst.tool = tool.to_string();
            inst.source_profile = profile.to_string();
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name.clone());
            let mut args: Vec<String> = ["new-session", "-d", "-s", &name, "-x", "80", "-y", "24"]
                .map(String::from)
                .into();
            args.extend(["sh".to_string(), "-c".to_string(), "exec cat".to_string()]);
            crate::tmux::utils::append_pane_base_index_args(&mut args, &name);
            crate::tmux::utils::append_remain_on_exit_args(&mut args, &name);
            assert!(crate::tmux::tmux_command()
                .args(args)
                .status()
                .unwrap()
                .success());
            crate::tmux::refresh_session_cache();
            let probe = inst
                .probe_until_idle(std::time::Duration::ZERO, RESUME_PROBE_POLL)
                .map(|probe| probe.unwrap());
            let read_idle = READ_IDLE.with(std::cell::Cell::get);
            if probe.is_some() != watched || read_idle {
                wrong.push(format!(
                    "{tool} {profile:?}: {probe:?}, read idle {read_idle}"
                ));
            }
        }
        assert!(wrong.is_empty(), "wrongly watched: {wrong:#?}");
    }

    type PostShellCallback = Box<dyn FnOnce(&crate::tmux::Session)>;
    thread_local! {
        static POST_SHELL_OBSERVER: std::cell::RefCell<Option<PostShellCallback>> = const { std::cell::RefCell::new(None) };
        static PAST_GRACE_OBSERVER: std::cell::RefCell<Option<PostShellCallback>> = const { std::cell::RefCell::new(None) };
        static READ_IDLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn container_probe_read_idle() {
        READ_IDLE.with(|seen| seen.set(true));
    }

    pub(super) fn container_probe_past_host_grace(session: &crate::tmux::Session) {
        let observer = PAST_GRACE_OBSERVER.with(|slot| slot.borrow_mut().take());
        if let Some(observer) = observer {
            observer(session);
        }
    }

    pub(super) fn post_shell_observed(session: &crate::tmux::Session) {
        let observer = POST_SHELL_OBSERVER.with(|slot| slot.borrow_mut().take());
        if let Some(observer) = observer {
            observer(session);
        }
    }

    struct PostShellObserver;
    impl Drop for PostShellObserver {
        fn drop(&mut self) {
            POST_SHELL_OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    fn isolate_resume_environment(
        root: &std::path::Path,
    ) -> crate::session::test_support::EnvGuard {
        let roots = vec![
            ("HOME", root.to_path_buf()),
            ("XDG_CONFIG_HOME", root.join(".config")),
            ("CLAUDE_CONFIG_DIR", root.join(".claude")),
        ];
        let guard = crate::session::test_support::EnvGuard::set(&roots);
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        guard
    }

    fn install_fake_claude(
        root: &std::path::Path,
        script: &str,
    ) -> crate::session::test_support::EnvGuard {
        crate::session::test_support::install_login_shell_path_command(root, "claude", script)
    }

    #[test]
    #[serial]
    fn account_restart_consumes_persisted_selected_store() {
        const SID: &str = "11111111-2222-3333-4444-555555555555";
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let app = crate::session::get_app_dir().unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("config.toml"),
            "[session.agent_detect_as]\na = \"claude\"\nb = \"claude\"\n[session.agent_config_dir]\na = \"~/source\"\nb = \"~/destination\"\n").unwrap();
        let profile = crate::session::config::effective_profile("");
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&profile);
        crate::session::config::profile_config::resolve_config_or_warn(&profile);
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let relative = std::path::Path::new("projects")
            .join(crate::session::capture::encode_claude_project_path(
                &project.canonicalize().unwrap().to_string_lossy(),
            ))
            .join(format!("{SID}.jsonl"));
        for (root, content, seconds) in [
            ("source", "unselected\n", 200),
            ("destination", "selected\n", 100),
        ] {
            let path = temp.path().join(root).join(&relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new().set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
                    ),
                )
                .unwrap();
        }
        let record = temp.path().join("launched");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" \"$@\" > {}\nexec sleep 60\n",
            shell_escape(&record.to_string_lossy()),
        );
        let _claude = install_fake_claude(temp.path(), &script);
        let destination = temp.path().join("destination");
        let mut instance = Instance::new("carry-runtime", project.to_str().unwrap());
        instance.source_profile = profile.clone();
        instance.tool = "a".into();
        instance.command = "claude".into();
        instance.detect_as = "claude".into();
        let binding = instance
            .asserted_resume_binding(SID, Some(&destination))
            .unwrap();
        instance.set_agent_conversation(Some(SID.into()), Some(binding), None);
        let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&instance.id, &instance.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        instance
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        std::fs::remove_file(&record).unwrap();
        let crate::session::conversation_carry::ToolSwap::KeepConversation(Some(carry)) =
            crate::session::conversation_carry::classify(&instance, &profile, "b")
        else {
            panic!("expected account carry");
        };
        storage
            .update(|rows, _| {
                rows.iter_mut()
                    .find(|row| row.id == instance.id)
                    .unwrap()
                    .swap_account("b");
                Ok(())
            })
            .unwrap();
        let outcome = instance.restart_discarding_sandbox_container(None, true, false, Some(carry));
        instance.stop_and_flush_poller();
        let observed = std::fs::read_to_string(&record).unwrap();
        instance.kill_clean_in(&storage).unwrap();
        assert!(outcome.is_ok(), "{outcome:?}");
        // Line 0 is the launched CLAUDE_CONFIG_DIR; the remaining lines are
        // the argv.
        let recorded_store = observed.lines().next().unwrap_or_default().to_string();
        assert_eq!(
            crate::session::capture::canonicalize_allowing_missing_leaf(std::path::Path::new(
                &recorded_store
            ),)
            .unwrap_or_else(|| {
                crate::git::template::lexical_normalize(std::path::Path::new(&recorded_store))
            }),
            crate::session::capture::canonicalize_allowing_missing_leaf(&destination).unwrap(),
            "the launch must receive the asserted store"
        );
        let args: Vec<_> = observed.lines().skip(1).collect();
        assert!(
            args.windows(2).any(|pair| pair == ["--resume", SID]),
            "{args:?}"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join(relative)).unwrap(),
            "selected\n"
        );
        let rows = storage.load().unwrap();
        let row = rows.iter().find(|row| row.id == instance.id).unwrap();
        assert_eq!(row.tool, "b");
        assert_eq!(
            row.agent_session_binding
                .as_ref()
                .unwrap()
                .execution
                .as_ref()
                .unwrap()
                .stores,
            vec![destination.canonicalize().unwrap()]
        );
    }

    #[test]
    fn resume_and_capture_capabilities_control_each_path() {
        let sid = "11111111-1111-1111-1111-111111111111";
        let cases = [
            ("cursor", true, true),
            ("qwen", false, false),
            ("kiro", false, false),
            ("copilot", true, false),
            ("vibe", true, false),
            ("claude", true, true),
            ("opencode", true, false),
        ];

        for (tool, resume_supported, poller_supported) in cases {
            let mut inst = Instance::new("resume-contract", "/tmp/test");
            inst.tool = tool.to_string();
            inst.agent_session_id = Some(sid.to_string());
            inst.resume_intent = ResumeIntent::Use(sid.to_string());

            assert_eq!(
                inst.supports_native_resume(),
                resume_supported,
                "{tool}: resume-probe decision"
            );
            assert_eq!(
                inst.supports_session_poller(),
                poller_supported,
                "{tool}: poller capability"
            );
            assert_eq!(
                crate::session::recovery::is_recovery_candidate(&inst),
                resume_supported,
                "{tool}: startup recovery eligibility"
            );

            let mut command = crate::agents::get_agent(tool)
                .unwrap()
                .launch_base_command();
            let base_command = command.clone();
            let resumed = inst.apply_session_flags(
                &mut command,
                inst.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.resolved_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref(),
                ),
                &mut inst.conversation_state(),
            );
            if resume_supported {
                assert!(resumed.unwrap(), "{tool}: launch resume decision");
                assert_ne!(command, base_command, "{tool}: resume selector missing");
            } else {
                assert!(
                    resumed.is_err(),
                    "{tool}: an explicit unsupported resume must fail"
                );
                assert_eq!(command, base_command, "{tool}: rejected command changed");
            }
            assert_eq!(
                build_resume_flags(crate::agents::get_agent(tool), sid, true).is_empty(),
                !resume_supported,
                "{tool}: direct resume flags"
            );
            if matches!(tool, "qwen" | "kiro") {
                assert_eq!(
                    inst.finish_resume_launch(
                        LaunchSidOutcome::Fresh {
                            pinned_prior_sid: Some(sid.to_string()),
                        },
                        None,
                        &crate::session::storage::Storage::new_unwatched("resume-contract")
                            .unwrap(),
                    )
                    .unwrap(),
                    StartOutcome::Fresh,
                    "{tool}: inert stored ID must not trigger the pinned launch probe"
                );
            }
        }
    }

    fn dead_resume_fixture(inst: &Instance) -> crate::tmux::test_helpers::TmuxTestSession {
        use crate::tmux::test_helpers::{only_pane_id, wait_for_pane_dead, TmuxTestSession};
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let guard = TmuxTestSession::from_name(name.clone());
        let output = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "true",
                ";",
                "set-option",
                "-p",
                "-t",
                &name,
                "remain-on-exit",
                "on",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        wait_for_pane_dead(&only_pane_id(&name));
        crate::tmux::refresh_session_cache();
        guard
    }

    #[test]
    #[serial]
    fn a_native_launch_records_the_executable_it_ran() {
        const PROFILE: &str = "launch-executable";
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let _claude = install_fake_claude(temp.path(), "#!/bin/sh\nsleep 30\n");
        let mut inst = Instance::new("launch-executable", project.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.command = "claude".to_string();
        inst.source_profile = PROFILE.to_string();
        let storage = crate::session::storage::Storage::new_unwatched(PROFILE).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name);

        inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();

        let recorded = inst.launch_executable.clone().expect("recorded on the row");
        assert!(recorded.is_absolute());
        assert_eq!(recorded.file_name().unwrap(), "claude");
        let rows = storage.load().unwrap();
        let row = rows.iter().find(|row| row.id == inst.id).unwrap();
        assert_eq!(row.launch_executable.as_deref(), Some(recorded.as_path()));
    }

    #[test]
    #[serial]
    fn start_with_resume_fallback_uses_launch_sid_for_probe_decision() {
        use crate::session::instance::start::test_support::{FinalizeObserver, FinalizePhase};
        const PROFILE: &str = "launch-sid-probe";
        const LAUNCHED_SID: &str = "11111111-1111-1111-1111-111111111111";
        const PEER_SID: &str = "22222222-2222-2222-2222-222222222222";

        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let argv_path = temp.path().join("argv");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 1\n",
            shell_escape(&argv_path.to_string_lossy())
        );
        let _claude = install_fake_claude(temp.path(), &script);
        let mut inst = Instance::new("launch-sid-probe", project.to_str().unwrap());
        inst.tool = "claude".to_string();
        inst.command = "claude".to_string();
        inst.source_profile = PROFILE.to_string();
        inst.agent_session_id = Some(LAUNCHED_SID.to_string());
        seed_claude_transcript(&mut inst, LAUNCHED_SID);
        let storage = crate::session::storage::Storage::new_unwatched(PROFILE).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name.clone());
        let finalized = std::rc::Rc::new(std::cell::Cell::new(false));
        let finalized_in_observer = finalized.clone();
        let _observer = FinalizeObserver::install(inst.id.clone(), move |instance, phase| {
            match phase {
                FinalizePhase::Before => {
                    let pane = crate::tmux::test_helpers::only_pane_id(&tmux_name);
                    crate::tmux::test_helpers::wait_for_pane_dead(&pane);
                    let argv = std::fs::read_to_string(&argv_path).unwrap();
                    let args: Vec<_> = argv.lines().collect();
                    assert!(
                        args.windows(2)
                            .any(|pair| pair == ["--resume", LAUNCHED_SID]),
                        "actual agent argv: {args:?}"
                    );
                    assert_eq!(instance.agent_session_id.as_deref(), Some(LAUNCHED_SID));
                    let peer_storage =
                        crate::session::storage::Storage::new_unwatched(PROFILE).unwrap();
                    peer_storage
                        .update(|rows, _| {
                            let row = rows.iter_mut().find(|row| row.id == instance.id).unwrap();
                            row.agent_session_id = Some(PEER_SID.to_string());
                            Ok(())
                        })
                        .unwrap();
                }
                FinalizePhase::After => {
                    assert_eq!(instance.agent_session_id.as_deref(), Some(PEER_SID), "real finalize CAS skip must reload peer identity before producing the launch outcome");
                    finalized_in_observer.set(true);
                }
            }
        });
        let outcome = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert!(finalized.get(), "native launch must reach finalization");
        assert_eq!(
            outcome,
            StartOutcome::ResumeFailed {
                sid: LAUNCHED_SID.to_string()
            }
        );
        let rows = storage.load().unwrap();
        let row = rows.iter().find(|row| row.id == inst.id).unwrap();
        assert_eq!(row.agent_session_id.as_deref(), Some(PEER_SID));
        assert_eq!(
            row.resume_probe_failed_sid, None,
            "failure of A must not mark the peer's B as failed"
        );
        assert!(!inst.tmux_session().unwrap().exists());
    }

    #[test]
    #[serial]
    fn resume_probe_failure_marks_before_cleanup() {
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let mut inst = Instance::new("marker-before-cleanup", "/tmp/test");
        inst.tool = "claude".to_string();
        inst.source_profile = "marker-before-cleanup".to_string();
        let launched_sid = "11111111-1111-1111-1111-111111111111";
        inst.agent_session_id = Some(launched_sid.to_string());
        let storage =
            crate::session::storage::Storage::new_unwatched(&inst.source_profile).unwrap();
        assert!(storage.load().unwrap().is_empty());
        let _pane = dead_resume_fixture(&inst);
        let result = inst.finish_resume_launch(
            LaunchSidOutcome::Existing {
                sid: launched_sid.to_string(),
            },
            None,
            &storage,
        );
        assert!(
            result.is_err(),
            "the missing durable row must reject the failure marker"
        );
        assert_eq!(inst.resume_probe_failed_sid.as_deref(), Some(launched_sid));
        assert!(
            inst.tmux_session().unwrap().exists(),
            "failed marker persistence must not clean up the pane"
        );
        assert!(inst.tmux_session().unwrap().is_pane_dead());
    }

    #[test]
    #[serial]
    fn restart_outcome_for_acp_session_is_fresh() {
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());

        let mut inst = Instance::new("acp_test", "/tmp/x");
        inst.view = crate::session::instance::View::Structured;
        inst.agent_session_id = Some("11111111-1111-1111-1111-111111111111".to_string());
        inst.tool = "claude".to_string();

        let outcome = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(outcome, StartOutcome::Fresh);
    }

    #[test]
    #[serial]
    fn resume_fallback_marks_failed_and_preserves_sid_instead_of_launching_fresh() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // (sid, fake agent): one dies on any launch; one would live, but only without the stale
        // sid, and the fallback must still not launch fresh.
        for (stale_sid, script) in [
            ("11111111-1111-1111-1111-111111111111", "#!/bin/sh\nexit 1\n"),
            (
                "22222222-2222-2222-2222-222222222222",
                "#!/bin/sh\ncase \"$*\" in *22222222-2222-2222-2222-222222222222*) exit 1 ;; esac\nexec sleep 30\n",
            ),
        ] {
            let temp = tempdir().unwrap();
            let project_dir = temp.path().join("project");
            std::fs::create_dir_all(&project_dir).unwrap();
            let _env = isolate_resume_environment(temp.path());
            let storage = crate::session::storage::Storage::new_unwatched("fb-test").unwrap();

            let mut inst = Instance::new("fallback_test", project_dir.to_str().unwrap());
            inst.tool = "claude".to_string();
            inst.source_profile = "fb-test".to_string();
            let _fake_claude = install_fake_claude(temp.path(), script);
            inst.command = "claude".to_string();
            inst.agent_session_id = Some(stale_sid.to_string());
            inst.status = Status::Idle;
            // Real prior conversation on disk so acquire takes the --resume path.
            seed_claude_transcript(&mut inst, stale_sid);

            let xs = vec![inst.clone()];
            storage
                .update(|i, g| {
                    *i = xs.to_vec();
                    *g = crate::session::GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                    Ok(())
                })
                .unwrap();

            let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _ = crate::tmux::tmux_command()
                .args(["kill-session", "-t", &tmux_name])
                .output();
            let outcome = inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow);
            let _ = crate::tmux::tmux_command()
                .args(["kill-session", "-t", &tmux_name])
                .output();

            assert_eq!(
                outcome.unwrap(),
                StartOutcome::ResumeFailed {
                    sid: stale_sid.to_string(),
                }
            );
            assert_eq!(inst.agent_session_id.as_deref(), Some(stale_sid));
            assert_eq!(inst.resume_probe_failed_sid.as_deref(), Some(stale_sid));
            assert_eq!(inst.status, Status::Error);
            assert_eq!(
                inst.last_error.as_deref(),
                Some(
                    format!("resume failed for sid {stale_sid}; preserved for explicit retry")
                        .as_str()
                )
            );
            assert!(inst.last_error_check.is_some());
            let loaded = storage.load().unwrap();
            let row = loaded.iter().find(|i| i.id == inst.id).expect("instance");
            assert_eq!(row.agent_session_id.as_deref(), Some(stale_sid));
            assert_eq!(row.resume_probe_failed_sid.as_deref(), Some(stale_sid));
        }
    }

    #[test]
    #[serial]
    fn moved_known_default_restart_probes_sid_without_rebinding_history() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let _claude = install_fake_claude(temp.path(), "#!/bin/sh\nexit 1\n");
        let before = temp.path().join("before");
        let after = temp.path().join("after");
        std::fs::create_dir_all(&before).unwrap();
        std::fs::create_dir_all(&after).unwrap();
        let profile = "moved-known-default-restart";
        let sid = "11111111-2222-4333-8444-555555555555";
        let mut inst = Instance::new("moved-known", before.to_str().unwrap());
        inst.source_profile = profile.into();
        inst.tool = "claude".into();
        inst.command = "claude".into();
        seed_claude_transcript(&mut inst, sid);
        let known = inst.agent_session_binding.clone();
        inst.project_path = after.to_str().unwrap().into();
        for intent in [
            ResumeIntent::Use(sid.into()),
            ResumeIntent::Fork { from: sid.into() },
        ] {
            let mut explicit = inst.clone();
            explicit.resume_intent = intent;
            explicit.resume_binding = known.clone();
            assert!(explicit
                .prepare_launch_command(explicit.conversation_state())
                .is_err());
        }
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        // The pane the failed resume discards has its scope released while
        // the launch reservation still fences a replacement.
        let held_at_release = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = std::rc::Rc::clone(&held_at_release);
        let _probe = crate::process::systemd::release_probe::install(move |id| {
            let held = crate::session::storage::Storage::new_unwatched(profile)
                .unwrap()
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == id)
                .and_then(|row| row.lifecycle_reservation)
                .map(|reservation| reservation.op);
            seen.borrow_mut().push((id.to_string(), held));
        });
        let outcome = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(outcome, StartOutcome::ResumeFailed { sid: sid.into() });
        assert_eq!(
            *held_at_release.borrow(),
            [(inst.id.clone(), Some(LifecycleOperation::Launch))]
        );
        assert_eq!(inst.agent_session_binding, known);
        assert_eq!(inst.resume_probe_failed_sid.as_deref(), Some(sid));
        let saved = storage.load().unwrap();
        assert_eq!(saved[0].agent_session_binding, known);
        assert_eq!(saved[0].agent_session_id.as_deref(), Some(sid));
        assert_eq!(saved[0].resume_probe_failed_sid.as_deref(), Some(sid));
    }

    #[test]
    #[serial]
    fn restart_policy_honors_opt_out_and_prior_probe_failure() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux unavailable");
            return;
        }
        let temp = tempdir().unwrap();
        let _env = isolate_resume_environment(temp.path());
        let sid = "44444444-4444-4444-4444-444444444444";
        let script = format!("#!/bin/sh\ncase \"$*\" in *{sid}*) exit 1 ;; esac\nexec sleep 30\n");
        let _claude = install_fake_claude(temp.path(), &script);
        for (policy, failed_probe, expected_resume) in [
            (ResumeAttemptPolicy::HonorAutoResumeSetting, false, false),
            (ResumeAttemptPolicy::Allow, false, true),
            (ResumeAttemptPolicy::HonorAutoResumeSetting, true, false),
            (ResumeAttemptPolicy::Allow, true, false),
        ] {
            let profile = format!("restart-policy-{policy:?}-{failed_probe}");
            let project = temp.path().join(&profile);
            std::fs::create_dir_all(&project).unwrap();
            let config =
                crate::session::config::profile_config::get_profile_config_path(&profile).unwrap();
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            std::fs::write(config, "[session]\nauto_resume_on_restart = false\n").unwrap();
            let mut inst = Instance::new("policy", project.to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = "claude".into();
            inst.command = "claude".into();
            seed_claude_transcript(&mut inst, sid);
            inst.resume_probe_failed_sid = failed_probe.then(|| sid.into());
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
            let outcome = inst.start_with_resume_fallback(None, true, policy).unwrap();
            if failed_probe {
                assert_eq!(
                    outcome,
                    StartOutcome::FreshAfterFailedResume { sid: sid.into() }
                );
                assert_ne!(inst.agent_session_id.as_deref(), Some(sid));
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(stored.conversation_state(), inst.conversation_state());
                assert_eq!(stored.resume_probe_failed_sid, None);
            } else if expected_resume {
                assert_eq!(outcome, StartOutcome::ResumeFailed { sid: sid.into() });
                assert_eq!(
                    storage.load().unwrap()[0].agent_session_id.as_deref(),
                    Some(sid)
                );
            } else {
                assert_eq!(outcome, StartOutcome::Fresh);
                assert_ne!(inst.agent_session_id.as_deref(), Some(sid));
            }
            inst.kill_clean_in(&storage).unwrap();
        }
    }

    #[test]
    #[serial]
    fn fresh_after_failed_resume_requires_durable_conversation_publication() {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _env = isolate_resume_environment(temp.path());
        let sid = "77777777-7777-4777-8777-777777777777";
        for tool in ["claude", "copilot"] {
            let _agent = crate::session::test_support::install_login_shell_path_command(
                temp.path(),
                tool,
                "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nexec /bin/sleep 60\n",
            );
            let project = temp.path().join(tool);
            std::fs::create_dir(&project).unwrap();
            let profile = format!("fresh-publication-{tool}");
            let mut instance = Instance::new(tool, project.to_str().unwrap());
            instance.tool = tool.into();
            instance.command = tool.into();
            instance.source_profile = profile.clone();
            instance.agent_session_id = Some(sid.into());
            instance.resume_probe_failed_sid = Some(sid.into());
            assert!(instance.supports_native_resume());
            let before = instance.conversation_state();
            let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
                instance.tmux_session().unwrap().name(),
            );
            {
                let _fault = super::super::sid_persist::test_support::WriteFailures::install(
                    instance.id.clone(),
                    false,
                    true,
                );
                let error = instance
                    .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
                    .expect_err("fresh success requires its conversation transition to commit");
                assert!(
                    error.to_string().contains("durable publication"),
                    "{tool}: {error:#}"
                );
                let stored = storage.load().unwrap().remove(0);
                assert_eq!(stored.conversation_state(), before);
                assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(sid));
                assert!(stored.lifecycle_reservation.is_none());
                assert!(!instance.tmux_session().unwrap().exists_live());
            }
            let outcome = instance
                .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
                .unwrap();
            assert_eq!(
                outcome,
                StartOutcome::FreshAfterFailedResume { sid: sid.into() }
            );
            assert_eq!(instance.agent_session_id.is_some(), tool == "claude");
            assert_ne!(instance.agent_session_id.as_deref(), Some(sid));
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.conversation_state(), instance.conversation_state());
            assert_eq!(stored.resume_intent, ResumeIntent::Default);
            assert_eq!(stored.resume_probe_failed_sid, None);
            assert!(stored.lifecycle_reservation.is_none());
            instance.kill_clean_in(&storage).unwrap();
        }
    }

    /// A sid whose resume probe already failed is never retried automatically (#2609).
    #[test]
    #[serial]
    fn stale_probe_failed_sid_is_not_retried_on_next_attempt() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let project_dir = temp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_str().unwrap();
        let _env = isolate_resume_environment(temp.path());

        let storage = crate::session::storage::Storage::new_unwatched("fb-loop-break").unwrap();

        let stale_sid = "66666666-6666-6666-6666-666666666666".to_string();
        let mut inst = Instance::new("fallback_loop_break_test", project_path);
        inst.tool = "claude".to_string();
        inst.source_profile = "fb-loop-break".to_string();
        let ready = temp.path().join("fresh-agent-ready");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\ncase \"$*\" in *{stale_sid}*) exit 1 ;; esac\nprintf '%s\\n' \"$$\" > {}\nexec /bin/sleep 60\n",
            shell_escape(ready.to_str().unwrap())
        );
        let _fake_claude = install_fake_claude(temp.path(), &script);
        inst.command = "claude".to_string();
        inst.agent_session_id = Some(stale_sid.clone());
        inst.status = Status::Idle;
        // Seed real history so the first attempt exercises native resume.
        seed_claude_transcript(&mut inst, &stale_sid);
        let transcript = temp
            .path()
            .join(".claude/projects")
            .join(crate::session::capture::encode_claude_project_path(
                &project_dir.canonicalize().unwrap().to_string_lossy(),
            ))
            .join(format!("{stale_sid}.jsonl"));
        let original_transcript = std::fs::read(&transcript).unwrap();

        let xs = vec![inst.clone()];
        storage
            .update(|i, g| {
                *i = xs.to_vec();
                *g = crate::session::GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();

        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &tmux_name])
            .output();

        // The first attempt preserves the conversation and marks the failure.
        let first = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(
            first,
            StartOutcome::ResumeFailed {
                sid: stale_sid.clone(),
            }
        );
        assert_eq!(
            inst.resume_probe_failed_sid.as_deref(),
            Some(stale_sid.as_str())
        );

        let second = inst
            .start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
            .unwrap();
        assert_eq!(
            second,
            StartOutcome::FreshAfterFailedResume {
                sid: stale_sid.clone(),
            }
        );
        assert_ne!(inst.agent_session_id.as_deref(), Some(stale_sid.as_str()));
        assert_eq!(inst.resume_probe_failed_sid, None);
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.conversation_state(), inst.conversation_state());
        assert_eq!(stored.resume_probe_failed_sid, None);
        assert_eq!(
            std::fs::read(&transcript).unwrap(),
            original_transcript,
            "fresh launch must preserve old history"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&ready)
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fresh native agent did not start"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(crate::process::worker::is_pid_alive(pid));
        assert!(!inst.tmux_session().unwrap().is_pane_dead());
        inst.kill_clean_in(&storage).unwrap();
    }

    #[test]
    #[serial]
    fn resume_failed_fires_when_pane_dies_inside_post_shell_grace_window() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempdir().unwrap();
        let project_dir = temp.path().join("project");
        std::fs::create_dir_all(&project_dir).unwrap();
        let project_path = project_dir.to_str().unwrap();
        let _env = isolate_resume_environment(temp.path());

        let storage = crate::session::storage::Storage::new_unwatched("fb-test-grace").unwrap();

        let stale_sid = "33333333-3333-3333-3333-333333333333".to_string();
        let mut inst = Instance::new("fallback_grace_test", project_path);
        inst.tool = "claude".to_string();
        inst.source_profile = "fb-test-grace".to_string();
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *{stale}*) exec sleep 30 ;; esac\nexec sleep 30\n",
            stale = stale_sid,
        );
        let _fake_claude = install_fake_claude(temp.path(), &script);
        inst.command = "claude".to_string();
        inst.agent_session_id = Some(stale_sid.clone());
        inst.status = Status::Idle;
        // Real prior conversation on disk so acquire takes the --resume path.
        seed_claude_transcript(&mut inst, &stale_sid);

        let xs = vec![inst.clone()];
        storage
            .update(|i, g| {
                *i = xs.to_vec();
                *g = crate::session::GroupTree::new_with_groups(&xs, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();

        let tmux_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &tmux_name])
            .output();

        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(tmux_name.clone());
        let observed = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed_in_probe = observed.clone();
        let probe_name = tmux_name.clone();
        POST_SHELL_OBSERVER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |session| {
                assert!(session.exists());
                assert!(!session.is_pane_dead());
                assert!(!session.is_pane_running_shell());
                observed_in_probe.set(true);
                let pane = crate::tmux::test_helpers::only_pane_id(&probe_name);
                let mut kill = crate::tmux::tmux_command();
                kill.args(["send-keys", "-t", &pane, "C-c"]);
                assert!(kill.output().unwrap().status.success());
                crate::tmux::test_helpers::wait_for_pane_dead(&pane);
            }))
        });
        let _observer = PostShellObserver;
        let outcome = inst.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow);
        assert!(
            observed.get(),
            "the observer must enter the post-shell grace branch before death"
        );

        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &tmux_name])
            .output();

        assert_eq!(
            outcome.unwrap(),
            StartOutcome::ResumeFailed {
                sid: stale_sid.clone()
            }
        );
        assert_eq!(inst.agent_session_id.as_deref(), Some(stale_sid.as_str()));
        assert_eq!(
            inst.resume_probe_failed_sid.as_deref(),
            Some(stale_sid.as_str())
        );
    }

    #[test]
    fn pinned_fresh_probe_uses_resolved_alias_capability() {
        const PROFILE: &str = "pinned-probe-alias";
        let _registry = install_aliases(PROFILE, &[("work-claude", "claude")]);
        let mut inst = Instance::new("alias", "/tmp/x");
        inst.source_profile = PROFILE.to_string();
        inst.tool = "work-claude".to_string();
        inst.command = "claude".to_string();
        assert!(inst.should_probe_pinned_fresh_launch(Some("11111111-2222-3333-4444-555555555555")));
    }

    #[test]
    #[serial]
    fn resume_capture_recovers_a_pending_fork_child_but_not_its_parent() {
        use crate::session::instance::test_helpers::{write_sidecar, SIDECAR_TEST_FRESH_UUID};
        let parent = "018f47a6-7b80-7cc3-98a2-37b5f486b2a1";
        for (published, child) in [(SIDECAR_TEST_FRESH_UUID, true), (parent, false)] {
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());
            let mut inst = Instance::new("fork", "/tmp/x");
            inst.tool = "claude".to_string();
            inst.resume_intent = ResumeIntent::Fork {
                from: parent.to_string(),
            };
            let storage = crate::session::storage::Storage::new_unwatched("default").unwrap();
            let dir = write_sidecar(&inst.id, published);

            inst.capture_resume_launch_target_in(CaptureStorage::Scoped(&storage));

            std::fs::remove_dir_all(&dir).ok();
            assert_eq!(inst.resume_intent.is_default(), child, "{published}");
            assert_eq!(
                inst.agent_session_id.as_deref(),
                child.then_some(published),
                "{published}"
            );
        }
    }

    #[test]
    #[serial]
    fn recovered_fork_child_skips_the_resume_policy() {
        use crate::session::instance::test_helpers::{write_sidecar, SIDECAR_TEST_FRESH_UUID};
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let profile = "recovered-fork-policy";
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "[session]\nauto_resume_on_restart = false\n").unwrap();
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.tool = "claude".to_string();
        inst.source_profile = profile.to_string();
        inst.resume_intent = ResumeIntent::Fork {
            from: "018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string(),
        };
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let dir = write_sidecar(&inst.id, SIDECAR_TEST_FRESH_UUID);

        let skipped = inst.capture_then_apply_resume_policy(
            &storage,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
        );

        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(skipped, None);
        assert!(inst.resume_intent.is_default());
        assert!(!inst.force_fresh_next_launch);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(SIDECAR_TEST_FRESH_UUID)
        );
    }

    /// Restart through the real prepare step (flush + capture), then the
    /// finish-side reload and policy, with `auto_resume_on_restart = false`.
    fn restart_with_auto_resume_off(
        root: &std::path::Path,
        profile: &str,
        mut inst: Instance,
        published: Option<&str>,
        daemon_style: bool,
    ) -> (Instance, Option<String>) {
        use crate::session::instance::test_helpers::{seed_disk_for_sidecar_test, write_sidecar};
        let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        let _agent = install_fake_claude(root, "#!/bin/sh\nexec sleep 60\n");
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(config, "[session]\nauto_resume_on_restart = false\n").unwrap();
        inst.tool = "claude".to_string();
        inst.source_profile = profile.to_string();
        let launch_id = uuid::Uuid::new_v4().to_string();
        let dir = published.map(|sid| {
            let dir = write_sidecar(&inst.id, sid);
            std::fs::remove_file(dir.join("session_id")).unwrap();
            crate::hooks::write_session_id_via_guard(&inst.id, sid, Some(&launch_id)).unwrap();
            let leaf = crate::hooks::session_id_leaf(Some(&launch_id)).unwrap();
            inst.active_execution = Some(ActiveExecution {
                launch_id: launch_id.clone(),
                binding: inst.resolve_native_execution(None).unwrap().binding,
                capture: Some(CaptureContext::Hooks(dir.join(leaf.as_ref()))),
                container: None,
                container_cwd: None,
            });
            dir
        });
        seed_disk_for_sidecar_test(profile, &inst);
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let reservation = LaunchReservation {
            generation: inst.lifecycle_generation,
            title_lock: crate::session::acquire_session_title_lock(&inst.id).unwrap(),
            lifecycle_lock: storage.acquire_instance_lifecycle_lock(&inst.id).unwrap(),
        };
        if daemon_style {
            // Capture on the outgoing row, then launch a reloaded row that inherits it.
            inst.capture_before_restart_in(&storage).unwrap();
            let mut started = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == inst.id)
                .unwrap();
            started.inherit_process_runtime(inst);
            inst = started;
            inst.prepare_reserved_launch_hooks(&storage, false, reservation)
                .unwrap();
        } else {
            inst.prepare_reserved_launch_hooks(&storage, true, reservation)
                .unwrap();
        }
        inst.reconcile_from_store(&storage).unwrap();
        let skipped = inst.capture_then_apply_resume_policy(
            &storage,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
        );
        if let Some(dir) = dir {
            std::fs::remove_dir_all(dir).ok();
        }
        (inst, skipped)
    }

    #[test]
    #[serial]
    fn child_recovered_before_the_final_capture_survives_auto_resume_off() {
        use crate::session::instance::test_helpers::SIDECAR_TEST_FRESH_UUID;
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new(
            "fork",
            &crate::session::test_support::project_dir(temp.path()),
        );
        inst.resume_intent = ResumeIntent::Fork {
            from: "018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string(),
        };

        let (inst, skipped) = restart_with_auto_resume_off(
            temp.path(),
            "recovered-fork-restart",
            inst,
            Some(SIDECAR_TEST_FRESH_UUID),
            false,
        );

        assert_eq!(skipped, None);
        assert!(inst.resume_intent.is_default());
        assert!(!inst.force_fresh_next_launch);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(SIDECAR_TEST_FRESH_UUID)
        );
    }

    #[test]
    #[serial]
    fn default_row_with_an_old_child_still_goes_fresh_when_auto_resume_is_off() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new("plain", "/tmp/x");
        inst.agent_session_id = Some("018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string());

        let (inst, _) =
            restart_with_auto_resume_off(temp.path(), "old-child-restart", inst, None, false);

        assert!(inst.force_fresh_next_launch);
    }

    #[test]
    #[serial]
    fn daemon_restart_keeps_a_child_recovered_on_the_outgoing_row() {
        use crate::session::instance::test_helpers::SIDECAR_TEST_FRESH_UUID;
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new(
            "fork",
            &crate::session::test_support::project_dir(temp.path()),
        );
        inst.resume_intent = ResumeIntent::Fork {
            from: "018f47a6-7b80-7cc3-98a2-37b5f486b2a1".to_string(),
        };

        let (inst, skipped) = restart_with_auto_resume_off(
            temp.path(),
            "daemon-recovered-fork",
            inst,
            Some(SIDECAR_TEST_FRESH_UUID),
            true,
        );

        assert_eq!(skipped, None);
        assert!(inst.resume_intent.is_default());
        assert!(!inst.force_fresh_next_launch);
        assert_eq!(
            inst.agent_session_id.as_deref(),
            Some(SIDECAR_TEST_FRESH_UUID)
        );
    }

    #[test]
    #[serial]
    fn failed_launch_drops_the_recovered_fork_marker() {
        let temp = tempdir().unwrap();
        let _home_guard = crate::session::test_support::isolate_home(temp.path());
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.recovered_fork_child = Some("child".to_string());
        crate::session::instance::test_helpers::seed_disk_for_sidecar_test("default", &inst);
        let storage = crate::session::storage::Storage::new_unwatched("default").unwrap();
        inst.acquire_lifecycle_reservation(
            &storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )
        .unwrap();

        inst.fail_reserved_launch(
            &storage,
            inst.lifecycle_generation,
            &anyhow::anyhow!("boom"),
            false,
        );

        assert_eq!(inst.recovered_fork_child, None);
    }
}
