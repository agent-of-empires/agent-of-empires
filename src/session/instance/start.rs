//! The launch path: reserving, spawning, and finalizing a tmux session.

use super::*;

#[cfg(test)]
pub(super) mod test_support {
    use super::Instance;

    #[derive(Clone, Copy)]
    pub(in crate::session::instance) enum FinalizePhase {
        Before,
        After,
    }

    type Callback = Box<dyn FnMut(&Instance, FinalizePhase)>;
    thread_local! {
        static OBSERVER: std::cell::RefCell<Option<(String, Callback)>> = const { std::cell::RefCell::new(None) };
    }

    pub(in crate::session::instance) struct FinalizeObserver;

    impl FinalizeObserver {
        pub(in crate::session::instance) fn install(
            id: String,
            callback: impl FnMut(&Instance, FinalizePhase) + 'static,
        ) -> Self {
            OBSERVER.with(|slot| {
                assert!(
                    slot.borrow().is_none(),
                    "one launch observer per test thread"
                );
                *slot.borrow_mut() = Some((id, Box::new(callback)));
            });
            Self
        }
    }

    impl Drop for FinalizeObserver {
        fn drop(&mut self) {
            OBSERVER.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    pub(super) fn observe(instance: &Instance, phase: FinalizePhase) {
        OBSERVER.with(|slot| {
            if let Some((id, callback)) = slot.borrow_mut().as_mut() {
                if *id == instance.id {
                    callback(instance, phase);
                }
            }
        });
    }
}

/// Outcome of `start_with_resume_fallback`.
///
/// Tmux/process failures propagate as `Err` so callers keep the existing
/// `Status::Error` + `last_error` path. Resume-probe death is represented
/// explicitly as `ResumeFailed` because it preserves durable state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    /// Session ID was set and resume succeeded; pane is alive.
    Resumed,
    /// Resume was attempted, but the pane died during the probe before AoE
    /// observed an explicit invalid-resume signal. The sid was preserved and
    /// marked so startup recovery does not retry it automatically.
    ResumeFailed { sid: String },
    /// Observation could not establish readiness. The launched runtime and
    /// conversation remain intact; callers must not send input or wake keys.
    Indeterminate { cause: LaunchIndeterminateCause },
    /// No resume cascade ran. Either no prior sid, the agent doesn't support
    /// resume, the sid was invalid, the session is structured view-mode (no tmux
    /// pane), or the tmux session was already alive when entered (so
    /// `start_with_size_opts` was a no-op and the probe had nothing to
    /// detect). The pane is alive on return; whether a fresh launch
    /// actually occurred this call depends on the caller having killed
    /// any pre-existing pane first.
    Fresh,
}

/// What `start_with_size_opts` did with the agent's session id this call.
/// `start_with_resume_fallback` matches on `Existing` to gate the Tier-1
/// settle probe; without the gate, fresh Claude launches mislabel as
/// `StartOutcome::Resumed` because `acquire_session_id` always assigns a
/// UUID for Claude. `Fresh` carries its own probe gate for the launches that
/// pin an already-stored id (see `pinned_prior_sid`).
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchSidOutcome {
    /// `acquire_session_id` reused a prior sid: `ResumeIntent::Use(sid)`,
    /// observed `agent_session_id`, or retroactive-capture hit. The launch
    /// command embedded the agent's resume flag.
    Existing { sid: String },

    Fresh {
        /// Set when the fresh launch pinned an id the session already had
        /// stored, rather than a UUID minted for a brand-new conversation:
        /// the #2700 empty-thread downgrade (`--session-id <sid>`) and a fork
        /// (whose child id is pre-generated at creation). Both can die on the
        /// spot, for a live id or an unresolvable parent, so both are worth
        /// probing; a genuinely new session cannot and skips the probe.
        /// See #3399.
        pinned_prior_sid: Option<String>,
    },
    /// `start_with_size_opts` short-circuited before `apply_session_flags`
    /// ran: structured view-mode session, or a pre-existing tmux pane that is
    /// still alive (kill_clean cache race). `agent_session_id` was not mutated
    /// this call. A pre-existing *dead* pane is not skipped; it is torn down
    /// and relaunched (#3399).
    Skipped,
}

impl Instance {
    pub fn start(&mut self) -> Result<()> {
        self.start_with_size(None)
    }

    pub fn start_with_size(&mut self, size: Option<(u16, u16)>) -> Result<()> {
        self.start_with_size_opts(size, false).map(|_| ())
    }

    /// Start the session, optionally skipping on_launch hooks (e.g. when they
    /// already ran in the background creation poller).
    pub fn start_with_size_opts(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
    ) -> Result<LaunchSidOutcome> {
        crate::session::validate_instance_id(&self.id)
            .context("refusing to launch: AOE_INSTANCE_ID failed validation")?;
        if self.is_structured() {
            return Ok(LaunchSidOutcome::Skipped);
        }
        let profile = self.effective_profile();
        let storage = crate::session::storage::Storage::new(&profile, self.resolve_file_watch())
            .context("failed to open lifecycle lock storage")?;
        self.start_with_size_opts_in(size, skip_on_launch, &storage, false, None)
    }

    pub fn start_with_size_opts_in(
        &mut self,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
        storage: &dyn crate::session::SessionStore,
        require_tracked_row: bool,
        mut handoff: Option<(TerminalHandoffKey, bool, ResumeAttemptPolicy)>,
    ) -> Result<LaunchSidOutcome> {
        storage.check_available()?;

        let title_lock = crate::session::storage::acquire_session_title_lock(&self.id)
            .context("failed to acquire instance launch title lock")?;
        let lifecycle_lock = storage
            .storage()
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to acquire instance launch lock")?;
        if require_tracked_row {
            self.reconcile_from_store(storage)?;
        }
        if handoff.is_none() && self.terminal_handoff.is_some() {
            return Err(LifecycleReservationError::Busy(LifecycleOperation::Launch).into());
        }
        if let Some((key, _, _)) = handoff {
            self.validate_terminal_handoff(storage, key)?;
        }
        if self.is_structured() {
            return Ok(LaunchSidOutcome::Skipped);
        }
        // Archived and trashed rows never launch, from any entry point. The
        // durable recheck after the pre-launch hooks (which run without this
        // lock) lives in `reacquire_launch_locks_after_hooks`.
        self.ensure_startable()?;
        // Capture state and identity together; a replacement after this observation
        // must not become the corpse this call is authorized to retire.
        let session = self.tmux_session()?;
        let revival = self.capture_revival_target()?;
        let corpse_pane = match revival.as_ref().map(|target| target.state) {
            Some(crate::tmux::utils::PaneProbe::Alive) => {
                let unproven_birth = if require_tracked_row {
                    self.unproven_native_birth_generation.is_some()
                } else {
                    storage.load()?.iter().any(|row| {
                        row.id == self.id && row.unproven_native_birth_generation.is_some()
                    })
                };
                anyhow::ensure!(!unproven_birth, LaunchIndeterminateCause::OwnershipUnproven);
                if let Some((key, _, _)) = handoff {
                    self.complete_terminal_handoff_live_in(storage, key)?;
                }
                return Ok(LaunchSidOutcome::Skipped);
            }
            Some(crate::tmux::utils::PaneProbe::Dead) => {
                if let Some((key, _, _)) = handoff {
                    if let Some(launch) = self
                        .validate_terminal_handoff(storage, key)?
                        .launch
                        .as_ref()
                    {
                        Self::ensure_terminal_handoff_pane_matches(session.name(), key, launch)?;
                    }
                }
                true
            }
            None => false,
            Some(_) => return Err(LaunchIndeterminateCause::ObservationFailed.into()),
        };
        if !require_tracked_row {
            // A default-store no-op on a live pane needs no durable launch row.
            // A real launch still requires and rechecks its authoritative row.
            self.reconcile_from_store(storage)?;
            if self.is_structured() {
                return Ok(LaunchSidOutcome::Skipped);
            }
            self.ensure_startable()?;
        }
        crate::session::config::enforce_sandbox(self.is_sandboxed())?;
        let policy = handoff.map_or(
            ResumeAttemptPolicy::ExplicitTerminalStart,
            |(_, _, policy)| policy,
        );
        self.check_resume_attempt(policy)?;
        if let Some((key, allow_retry, _)) = handoff {
            anyhow::ensure!(allow_retry || !self.validate_terminal_handoff(storage, key)?.launch_started,
                "previous terminal launch did not remain live; retry disable explicitly after correcting its error");
            self.prepare_terminal_handoff_retry_in(storage, key)?;
            self.validate_terminal_handoff_target(storage, key)?;
        }
        let generation = if let Some((key, allow_retry, policy)) = handoff {
            let generation = self.acquire_terminal_handoff_launch_reservation(storage, key)?;
            handoff = Some((
                TerminalHandoffKey {
                    id: key.id,
                    generation,
                },
                allow_retry,
                policy,
            ));
            generation
        } else {
            self.acquire_lifecycle_reservation(
                storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )?
        };

        // Hooks may invoke aoe; retain the token, not the flocks, across them.
        drop(lifecycle_lock);
        drop(title_lock);
        let hook_result =
            self.run_agent_launch_hooks(skip_on_launch, storage, None, Some(generation));
        let (_title_lock, _lifecycle_lock) =
            self.reacquire_launch_locks_after_hooks(storage, generation, hook_result)?;
        let current = crate::tmux::unique_agent_session_presence(&self.id).and_then(|presence| {
            anyhow::ensure!(
                revival.is_some() == (presence == crate::tmux::SessionExistence::Present),
                LaunchIndeterminateCause::OwnershipUnproven
            );
            Ok(())
        });
        if let Err(error) = current {
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        if let Some((key, _, _)) = handoff {
            self.validate_terminal_handoff_target(storage, key)?;
        }
        self.reconcile_sidecar_into_disk_in(storage)?;
        let expected = self.conversation_state();
        if let Err(error) = self.capture_then_apply_resume_policy(storage, policy) {
            self.adopt_conversation_state(expected);
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }
        self.apply_fresh_launch_intent();
        if let Err(error) = self.preflight_resume_launch() {
            self.adopt_conversation_state(expected);
            self.fail_reserved_launch(storage, generation, &error, None, None);
            return Err(error);
        }

        let mut prepared =
            match self.prepare_launch_command_in(CaptureStorage::Scoped(storage), expected) {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.fail_reserved_launch(storage, generation, &error, None, None);
                    return Err(error);
                }
            };
        let mut failed_birth: Option<(resume::LaunchProbe, Option<ConversationState>)> = None;
        let result: Result<LaunchSidOutcome> = (|| {
            if corpse_pane {
                let publication = self.prime_root_publication(true);
                if let Err(error) = self.kill_for_revival_locked(revival.as_ref()) {
                    self.adopt_conversation_state(prepared.expected_conversation);
                    return Err(error);
                }
                prepared = self.refresh_prepared_prime_launch_after_pane_stop_in(
                    CaptureStorage::Scoped(storage),
                    prepared,
                    publication,
                )?;
            }
            let (outcome, probe) = match self.spawn_prepared_launch(size, storage, prepared) {
                Ok(spawned) => spawned,
                Err(failure) => {
                    let resume::LaunchFailure { error, born } = *failure;
                    failed_birth = born.map(|(probe, prior)| (probe, Some(prior)));
                    return Err(error);
                }
            };
            if let Err(error) = self.commit_lifecycle_launch(storage, generation, false, None) {
                failed_birth = Some((probe, None));
                return Err(error);
            }
            Ok(outcome)
        })();
        if let Err(error) = result {
            if error.is::<LaunchIndeterminateCause>() {
                let released = storage.update(|rows, _| {
                    Ok(rows
                        .iter_mut()
                        .find(|row| row.id == self.id)
                        .is_some_and(|row| {
                            row.release_lifecycle_reservation_if_owned(
                                LifecycleOperation::Launch,
                                generation,
                            )
                        }))
                });
                match released {
                    Ok(true) if self.lifecycle_generation == generation => {
                        self.lifecycle_reservation = None;
                    }
                    Ok(_) => {}
                    Err(release) => {
                        tracing::warn!(target: "session.store", session = %self.id, %release,
                            "indeterminate direct-start reservation release failed; runtime and handoff retained");
                    }
                }
                return Err(error);
            }
            let (probe, prior) = if handoff.is_none() {
                failed_birth
                    .as_ref()
                    .map(|(probe, prior)| (Some(probe), prior.as_ref()))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
            self.fail_reserved_launch(storage, generation, &error, probe, prior);
            return Err(error);
        }
        result
    }

    pub fn start_terminal_handoff_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        key: TerminalHandoffKey,
        driver: &crate::session::TerminalHandoffDriver,
        allow_retry: bool,
        policy: ResumeAttemptPolicy,
    ) -> Result<()> {
        crate::session::validate_instance_id(&self.id)?;
        anyhow::ensure!(
            driver.session_id() == self.id.as_str(),
            LifecycleReservationError::Superseded
        );
        self.start_with_size_opts_in(None, false, storage, true, Some((key, allow_retry, policy)))
            .map(|_| ())
    }

    fn validate_terminal_handoff(
        &self,
        storage: &dyn crate::session::SessionStore,
        key: TerminalHandoffKey,
    ) -> Result<&TerminalHandoffIntent> {
        let intent = self
            .terminal_handoff
            .as_ref()
            .ok_or(LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            self.runtime == View::Terminal
                && self.lifecycle_generation == key.generation
                && intent.id == key.id
                && intent.generation == key.generation
                && intent.target_generation <= key.generation
                && intent.stage == TerminalHandoffStage::TerminalLaunchOwed
                && intent.profile == storage.storage().profile()
                && intent.profile_identity == storage.storage().bound_profile_identity()?,
            LifecycleReservationError::Superseded
        );
        anyhow::ensure!(
            intent.final_event_seq.is_some(),
            "terminal handoff has no completed original retirement"
        );
        intent.ensure_original_stopped(&self.id)?;
        Ok(intent)
    }

    fn normalized_handoff_launch_state(&self, launch: &TerminalHandoffLaunch) -> ConversationState {
        let mut desired = launch.launched.clone();
        desired.promote_on_launch(
            self.launch_has_session_publisher(),
            self.plugin_captures(
                launch.launched.active.as_ref(),
                launch.launched.unresolved_launch.as_ref(),
            ),
        );
        desired
    }

    fn prepare_terminal_handoff_retry_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        key: TerminalHandoffKey,
    ) -> Result<()> {
        let intent = self.validate_terminal_handoff(storage, key)?.clone();
        let Some(launch) = intent.launch else {
            if matches!(intent.context, TerminalHandoffContext::Keep { .. }) {
                anyhow::ensure!(
                    matches!(self.resume_intent, ResumeIntent::Use(_)),
                    "kept handoff requires its explicit native resume target"
                );
            }
            return Ok(());
        };
        if launch.generation < intent.target_generation {
            let target = intent
                .terminal
                .as_ref()
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(target.matches(self), LifecycleReservationError::Superseded);
            return Ok(());
        }
        anyhow::ensure!(
            launch.receipt.is_some(),
            "terminal handoff has no proven physical birth; close its exact pane explicitly in tmux, then use aoe session set-session-id SESSION ID --store /absolute/store, or aoe session set-session-id SESSION \"\" to select a new terminal target"
        );
        let normalized = self.normalized_handoff_launch_state(&launch);
        let current_execution = launch.launched.active.is_some()
            && self.runs(&launch.launched.tool, launch.launched.active.as_ref());
        anyhow::ensure!(
            launch.prior.matches(self)
                || launch.launched.matches(self)
                || normalized.matches(self)
                || current_execution,
            LifecycleReservationError::Superseded
        );
        let observed = if current_execution {
            self.agent_session_id
                .as_ref()
                .zip(self.agent_session_binding.as_ref())
                .filter(|(sid, binding)| {
                    binding.session_id.as_str() == sid.as_str()
                        && binding.is_known()
                        && binding
                            .execution
                            .as_ref()
                            .zip(self.active_execution.as_ref())
                            .is_some_and(|(binding, active)| {
                                Self::execution_identity_matches(binding, &active.binding)
                            })
                })
                .map(|(sid, binding)| {
                    let mut state = self.conversation_state();
                    state.intent = ResumeIntent::Use(sid.clone());
                    state.resume_binding = Some(binding.clone());
                    state
                })
        } else {
            None
        };
        let mut target = match (observed, intent.context) {
            (Some(observed), _) => observed,

            (None, TerminalHandoffContext::Keep { .. }) => intent
                .terminal
                .ok_or_else(|| anyhow::anyhow!("kept handoff has no native target"))?,
            (None, TerminalHandoffContext::Discard) => {
                let ambiguous = "terminal launch outcome has no proven exact native target; close its exact pane explicitly in tmux, then use aoe session set-session-id SESSION ID --store /absolute/store, or aoe session set-session-id SESSION \"\" to select a new terminal target";
                let sid = launch.launched.session_id.as_ref().context(ambiguous)?;
                let binding = launch
                    .launched
                    .binding
                    .as_ref()
                    .filter(|binding| {
                        binding.session_id.as_str() == sid.as_str()
                            && binding.is_known()
                            && binding
                                .execution
                                .as_ref()
                                .zip(launch.launched.active.as_ref())
                                .is_some_and(|(binding, active)| {
                                    Self::execution_identity_matches(binding, &active.binding)
                                })
                    })
                    .context(ambiguous)?;
                let mut exact = launch.launched.clone();
                exact.intent = ResumeIntent::Use(sid.clone());
                exact.resume_binding = Some(binding.clone());
                exact
            }
        };
        target.active = self.active_execution.clone();
        target.unresolved_launch.clone_from(&self.unresolved_launch);
        let profile = storage.storage().profile().to_owned();
        let identity = storage.storage().bound_profile_identity()?;
        storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.id)
                .ok_or(LifecycleReservationError::Superseded)?;
            let pending = row
                .terminal_handoff
                .as_ref()
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_generation == key.generation
                    && pending.id == key.id
                    && pending.generation == key.generation
                    && pending.profile == profile
                    && pending.profile_identity == identity
                    && pending.stage == TerminalHandoffStage::TerminalLaunchOwed
                    && (launch.prior.matches(row)
                        || launch.launched.matches(row)
                        || normalized.matches(row)
                        || (current_execution
                            && row.runs(&self.tool, self.active_execution.as_ref())
                            && self.conversation_state().matches(row))),
                LifecycleReservationError::Superseded
            );
            row.adopt_conversation_state(target.clone());
            row.terminal_handoff
                .as_mut()
                .expect("validated handoff")
                .set_terminal(Some(target.clone()));
            Ok(())
        })?;
        self.adopt_conversation_state(target);
        Ok(())
    }

    fn acquire_terminal_handoff_launch_reservation(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        key: TerminalHandoffKey,
    ) -> Result<u64> {
        self.validate_terminal_handoff(storage, key)?;
        let id = self.id.clone();
        let profile = storage.storage().profile().to_owned();
        let identity = storage.storage().bound_profile_identity()?;
        let mut candidate = None;
        let result = storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == id)
                .ok_or(LifecycleReservationError::Superseded)?;
            let pending = row
                .terminal_handoff
                .as_ref()
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_generation == key.generation
                    && pending.id == key.id
                    && pending.generation == key.generation
                    && pending.profile == profile
                    && pending.profile_identity == identity
                    && pending.stage == TerminalHandoffStage::TerminalLaunchOwed,
                LifecycleReservationError::Superseded
            );
            row.ensure_startable()?;
            let generation = row
                .lifecycle_generation
                .checked_add(1)
                .ok_or(LifecycleReservationError::GenerationOverflow)?;
            row.lifecycle_generation = generation;
            row.lifecycle_reservation = Some(LifecycleReservation {
                op: LifecycleOperation::Launch,
                generation,
                at: Timestamp::now(),
                owner: None,
            });
            row.status = Status::Starting;
            row.set_idle_entry(None);
            let pending = row.terminal_handoff.as_mut().expect("validated handoff");
            pending.generation = generation;
            pending.launch_started = true;
            candidate = Some(generation);
            Ok(())
        });
        let landed = match &result {
            Ok(()) => true,
            Err(error) if error.is::<crate::session::SessionCommitApplied>() => true,
            Err(_) => {
                crate::migrations::ensure_schema_supported().is_ok()
                    && candidate.is_some_and(|generation| {
                        storage
                            .storage()
                            .load_complete_with_groups()
                            .is_ok_and(|(rows, _)| {
                                rows.iter().any(|row| {
                                    row.id == id
                                        && row.lifecycle_reservation_is_owned(
                                            LifecycleOperation::Launch,
                                            generation,
                                        )
                                        && row.terminal_handoff.as_ref().is_some_and(|pending| {
                                            pending.id == key.id
                                                && pending.generation == generation
                                                && pending.profile == profile
                                                && pending.profile_identity == identity
                                        })
                                })
                            })
                    })
            }
        };
        if landed {
            self.lifecycle_generation =
                candidate.ok_or_else(|| anyhow::anyhow!("launch mutation not invoked"))?;
        }
        result?;
        self.reconcile_from_store(storage)?;
        Ok(self.lifecycle_generation)
    }

    pub fn ensure_terminal_handoff_pane_matches(
        session_name: &str,
        key: TerminalHandoffKey,
        launch: &TerminalHandoffLaunch,
    ) -> Result<crate::tmux::utils::PaneProbe> {
        anyhow::ensure!(
            launch.generation <= key.generation,
            LifecycleReservationError::Superseded
        );
        let receipt = launch
            .receipt
            .as_deref()
            .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
        let observed = crate::tmux::utils::probe_owned_pane(
            session_name,
            receipt,
            &crate::tmux::TmuxCommandDeadline::new(),
        )?
        .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
        anyhow::ensure!(
            observed.exclusive
                && matches!(
                    observed.state,
                    crate::tmux::utils::PaneProbe::Alive | crate::tmux::utils::PaneProbe::Dead
                ),
            LaunchIndeterminateCause::OwnershipUnproven
        );
        let id = key.id.to_string();
        let generation = launch.generation.to_string();
        anyhow::ensure!(
            crate::tmux::env::get_env(session_name, crate::tmux::env::AOE_TERMINAL_HANDOFF_ID_KEY)
                .as_deref()
                == Some(id.as_str())
                && crate::tmux::env::get_env(
                    session_name,
                    crate::tmux::env::AOE_TERMINAL_HANDOFF_GENERATION_KEY
                )
                .as_deref()
                    == Some(generation.as_str()),
            "pane does not match the original terminal handoff attempt; replacement retained"
        );
        if let Some(metadata) = launch.omp_capture_metadata.as_ref() {
            anyhow::ensure!(
                crate::tmux::env::get_env(session_name, crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY)
                    .as_deref()
                    == Some(metadata.launch_id.as_str()),
                "pane has different OMP launch identity"
            );
        }
        Ok(observed.state)
    }

    fn complete_terminal_handoff_live_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        key: TerminalHandoffKey,
    ) -> Result<()> {
        let intent = self.validate_terminal_handoff(storage, key)?;
        let launch = intent
            .launch
            .clone()
            .ok_or(crate::session::UnreceiptedTerminalPane)?;
        anyhow::ensure!(launch.generation >= intent.target_generation,
        "previous handoff pane is live but does not apply the explicitly selected target; pane retained");
        let session = self.tmux_session()?;
        anyhow::ensure!(
            Self::ensure_terminal_handoff_pane_matches(session.name(), key, &launch)?
                == crate::tmux::utils::PaneProbe::Alive,
            LaunchIndeterminateCause::OwnershipUnproven
        );
        let normalized = self.normalized_handoff_launch_state(&launch);
        if launch.prior.matches(self) || launch.launched.matches(self) {
            self.adopt_conversation_state(launch.launched.clone());
            self.capture_started_at = launch.capture_started_at;
            self.launch_declaration = launch.launch_declaration;
            self.sandbox_launch = launch.sandbox_launch;
            self.finalize_launch_with_store(
                session.name(),
                storage,
                &launch.prior,
                launch.omp_capture_metadata,
                launch.confirm_desired_conversation,
            )?;
        } else {
            anyhow::ensure!(
                normalized.matches(self)
                    || (launch.launched.active.is_some()
                        && self.runs(&launch.launched.tool, launch.launched.active.as_ref())),
                LifecycleReservationError::Superseded
            );
            self.capture_started_at = launch.capture_started_at;
            self.launch_declaration = launch.launch_declaration;
            self.sandbox_launch = launch.sandbox_launch;
            self.maybe_start_poller_since_in(CaptureStorage::Scoped(storage))?;
        }
        if self.lifecycle_reservation_is_owned(LifecycleOperation::Launch, key.generation) {
            return self.commit_lifecycle_launch(storage, key.generation, false, None);
        }
        // The recovery's claim releases in the background and may be gone already; the next
        // restart needs the records all the same.
        storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.id && row.lifecycle_generation == key.generation)
                .ok_or(LifecycleReservationError::Superseded)?;
            row.launch_declaration.clone_from(&self.launch_declaration);
            row.sandbox_launch.clone_from(&self.sandbox_launch);
            Ok(())
        })
    }

    fn validate_terminal_handoff_target(
        &self,
        storage: &dyn crate::session::SessionStore,
        key: TerminalHandoffKey,
    ) -> Result<()> {
        let intent = self.validate_terminal_handoff(storage, key)?;
        let target = intent
            .terminal
            .as_ref()
            .ok_or(LifecycleReservationError::Superseded)?;
        anyhow::ensure!(
            target.tool == self.tool,
            LifecycleReservationError::Superseded
        );
        if matches!(intent.context, TerminalHandoffContext::Keep { .. })
            || matches!(&target.intent, ResumeIntent::Use(_))
        {
            anyhow::ensure!(
                matches!(&self.resume_intent, ResumeIntent::Use(id)
                if matches!(&target.intent, ResumeIntent::Use(target_id) if target_id == id))
                    && self.resume_binding == target.resume_binding,
                "exact terminal handoff target changed; set an explicit native target to recover"
            );
        }
        Ok(())
    }

    /// The conversation a fresh launch abandons, for the capture-exclusion log.
    ///
    /// A launch keeps the id it started from if it still holds it, bound to its
    /// execution when it resolved one. A kept id is not abandoned, and a stale
    /// exclusion for it is dropped instead.
    fn abandoned_prior_conversation(
        &self,
        expected: &ConversationState,
        prior_sid: &str,
    ) -> Option<ConversationBinding> {
        let kept = self.agent_session_id.as_deref() == Some(prior_sid)
            && self.active_execution.as_ref().is_none_or(|execution| {
                self.agent_session_binding.as_ref().is_some_and(|binding| {
                    binding.session_id == prior_sid
                        && Self::same_execution(
                            binding.execution.as_ref(),
                            Some(&execution.binding),
                        )
                })
            });
        if kept {
            return None;
        }
        Some(
            expected
                .binding
                .as_ref()
                .filter(|binding| binding.session_id == prior_sid)
                .cloned()
                .unwrap_or_else(|| ConversationBinding::unknown(prior_sid.to_string())),
        )
    }

    pub(super) fn spawn_prepared_launch(
        &mut self,
        size: Option<(u16, u16)>,
        storage: &dyn crate::session::SessionStore,
        mut prepared: PreparedLaunch,
    ) -> std::result::Result<(LaunchSidOutcome, resume::LaunchProbe), Box<resume::LaunchFailure>>
    {
        let prior_capture_started_at = self.capture_started_at;
        let mut prior_launch = None;
        let mut born = None;
        let result: Result<(LaunchSidOutcome, resume::LaunchProbe)> = (|| {
            crate::session::config::enforce_sandbox(self.is_sandboxed())?;
            let profile = storage.storage().profile();
            let handoff_key = self
                .terminal_handoff
                .as_ref()
                .map(|intent| TerminalHandoffKey {
                    id: intent.id,
                    generation: self.lifecycle_generation,
                });
            anyhow::ensure!(
                crate::tmux::unique_agent_session_presence(&self.id)?
                    == crate::tmux::SessionExistence::Absent,
                LaunchIndeterminateCause::OwnershipUnproven
            );
            let session = self.tmux_session()?;

            // A takeover can replace the pane without changing the agent or the execution, and a poller
            // for either would then be watching the pane this launch is replacing.
            self.capture_poller.clear();
            if !self.is_sandboxed() {
                let launch = prepared
                    .execution
                    .as_ref()
                    .map(|execution| &execution.binding);
                self.recheck_hook_path_before_install();
                self.with_hook_agent(|this, agent| this.install_agent_hooks(agent, launch));
                // A plugin-declared tool's extension ships with the plugin, so core
                // installs no hook file that would mark it launched.
                if self.resolved_capture_backend()
                    == Some(crate::agents::SessionCaptureBackend::ExtensionSidecar)
                {
                    self.identity_publisher_launched = true;
                }
            }
            self.report_store_override(prepared.execution.as_ref());
            let canonicalized = prepared.canonical_conversation.is_some();
            let launch_sid = if prepared.is_existing {
                Some(
                    prepared
                        .canonical_conversation
                        .as_ref()
                        .and_then(|state| state.session_id.clone())
                        .or_else(|| self.agent_session_id.clone())
                        .expect("existing launch command carries agent_session_id"),
                )
            } else {
                None
            };
            // Read before `finalize_launch`, which may replace `agent_session_id`.
            let pinned_prior_sid = self.agent_session_id.clone().filter(|sid| {
                prepared.expected_conversation.session_id.as_deref() == Some(sid.as_str())
            });

            tracing::debug!(
                target: "session.store",
                sandboxed = self.is_sandboxed(),
                has_command = prepared.command.is_some(),
                "agent launch command prepared"
            );

            // No pane is left to write it, and this launch's own file must be read again.
            if self.session_id_file_tool.is_some() {
                self.session_id_file_tool = crate::hooks::unlink_session_id_via_guard(&self.id)
                    .err()
                    .map(|error| {
                        tracing::warn!(target: "session.store", session = %self.id, %error,
                            "could not remove the previous tool's session id file");
                        // This launch may write it too, so from here it is no tool's to read.
                        String::new()
                    });
            }
            self.clear_pane_identity_sidecar();
            // The outgoing process is gone, so its last status says nothing about this launch.
            if let Err(error) = crate::hooks::unlink_status_via_guard(&self.id) {
                tracing::warn!(target: "hooks.status", session = %self.id, %error,
                    "could not clear the previous process's status");
            }

            let mut omp_capture_metadata = if let Some(plan) = prepared.omp_capture_plan.take() {
                let launched_at_ms = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .context("system clock predates UNIX_EPOCH during OMP launch")
                    .and_then(|elapsed| {
                        u64::try_from(elapsed.as_millis())
                            .context("OMP launch timestamp does not fit in u64")
                    })?;
                Some(OmpCaptureMetadata {
                    layout: plan.layout,
                    launched_at_ms,
                    launch_id: plan.launch_id,
                    launch_marker: plan.launch_marker,
                    routing_fingerprint: plan.routing_fingerprint,
                    container_runtime: plan.container_runtime,
                })
            } else {
                None
            };
            let omp_generation_published = self.publish_omp_launch_generation_with_store(
                storage,
                omp_capture_metadata.as_ref(),
                prepared.expected_prior_omp_generation.as_deref(),
            )?;
            if let Some(metadata) = omp_capture_metadata.as_ref() {
                // The launch preamble (`wrap_omp_launch`) rewrites OMP's breadcrumb and writes the
                // capture marker only if the store's terminal-sessions directory already exists.
                if !self.is_sandboxed() {
                    if let Err(error) = std::fs::create_dir_all(&metadata.layout.terminal_sessions)
                    {
                        tracing::warn!(
                            target: "session.store",
                            instance = %self.id,
                            "OMP capture may no-op: could not ensure terminal-sessions dir: {error}"
                        );
                    }
                }
                prepared.launch_env.pane.push(tmux::PaneEnvMutation::set(
                    crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY.to_string(),
                    metadata.launch_id.clone(),
                ));
            }
            if let (Some((reason, _)), Some(command)) = (
                prepared.sandbox_context_reset.as_ref(),
                prepared.command.as_mut(),
            ) {
                *command = format!(
                    "{}\n{command}",
                    crate::session::environment::native_context_notice_command(reason)
                );
            }
            if let (Some(notice), Some(command)) = (
                self.sandbox_notice.take().flatten(),
                prepared.command.as_mut(),
            ) {
                *command = format!(
                    "{}\n{command}",
                    crate::session::environment::native_context_notice_command(&notice)
                );
            }
            self.capture_started_at = Some(SystemTime::now());
            let handoff_launch = if let Some(key) = handoff_key {
                self.validate_terminal_handoff(storage, key)?;
                anyhow::ensure!(
                    omp_capture_metadata.is_none() || omp_generation_published,
                    "handoff OMP launch generation was not durably published"
                );
                let birth_inventory = crate::tmux::utils::capture_pane_birth_inventory(
                    None,
                    &crate::tmux::TmuxCommandDeadline::new(),
                )?;
                prior_launch = Some((
                    self.launch_executable.take(),
                    self.launch_declaration.take(),
                    self.sandbox_launch.take(),
                ));
                self.apply_prepared_launch_state(&mut prepared, omp_capture_metadata.as_ref());
                prepared.launch_env.pane.push(tmux::PaneEnvMutation::set(
                    crate::tmux::env::AOE_TERMINAL_HANDOFF_ID_KEY.to_owned(),
                    key.id.to_string(),
                ));
                prepared.launch_env.pane.push(tmux::PaneEnvMutation::set(
                    crate::tmux::env::AOE_TERMINAL_HANDOFF_GENERATION_KEY.to_owned(),
                    key.generation.to_string(),
                ));
                Some(TerminalHandoffLaunch {
                    generation: key.generation,
                    prior: prepared.expected_conversation.clone(),
                    launched: self.conversation_state(),
                    capture_started_at: self.capture_started_at,
                    omp_capture_metadata: omp_capture_metadata.clone(),
                    confirm_desired_conversation: canonicalized
                        || prepared.require_conversation_publication,
                    receipt: None,
                    birth_inventory: Some(birth_inventory),
                    launch_declaration: self.launch_declaration.clone(),
                    sandbox_launch: self.sandbox_launch.clone(),
                })
            } else {
                None
            };
            let scope = crate::process::systemd::scope_prefix_for(&self.id, &self.id, profile);
            let recorded_scopes = self.terminal_scopes.clone();
            let resolved_scopes = match recorded_scopes.as_deref() {
                Some(scopes)
                    if !scopes
                        .contains(&crate::process::worker_registry::ScopeOwnership::Unresolved) =>
                {
                    None
                }
                recorded => {
                    crate::process::systemd::resolve_unknown_scopes(&self.id, recorded).ok()
                }
            };
            let generation = self.lifecycle_generation;
            self.terminal_scopes = Some(storage.update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == self.id)
                    .ok_or(LifecycleReservationError::Superseded)?;
                anyhow::ensure!(
                    row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                    LifecycleReservationError::Superseded
                );
                if let Some(key) = handoff_key {
                    row.validate_terminal_handoff(storage, key)?;
                    row.terminal_handoff
                        .as_mut()
                        .expect("validated handoff")
                        .launch = handoff_launch.clone();
                }
                row.session_id_file_tool
                    .clone_from(&self.session_id_file_tool);
                if handoff_key.is_none() {
                    row.unproven_native_birth_generation = Some(generation);
                    row.native_birth_checkpoint = None;
                }
                if let Some(resolved) = resolved_scopes.as_ref() {
                    if row.terminal_scopes == recorded_scopes {
                        row.terminal_scopes = Some(resolved.clone());
                    }
                }
                let scopes = row.terminal_scopes.get_or_insert_with(|| {
                    vec![crate::process::worker_registry::ScopeOwnership::Unresolved]
                });
                if let Some(scope) = &scope {
                    let owned = scope.ownership();
                    if !scopes.contains(&owned) {
                        scopes.push(owned);
                    }
                }
                Ok(scopes.clone())
            })?);
            if handoff_key.is_none() {
                self.unproven_native_birth_generation = Some(generation);
            }
            if handoff_key.is_some() {
                self.terminal_handoff
                    .as_mut()
                    .ok_or(LifecycleReservationError::Superseded)?
                    .launch = handoff_launch;
            }
            let mut retain_declaration = true;
            let pane = session
                .create_with_pane_spawn(
                    &self.project_path,
                    prepared.command.as_deref(),
                    size,
                    profile,
                    &prepared.launch_env.pane,
                    &prepared.launch_env.container,
                    scope.as_ref(),
                    self.created_from,
                    |command| match prepared
                        .execution
                        .as_ref()
                        .map(|execution| &execution.agent)
                    {
                        Some(super::execution::NativeAgent::Declared(agent)) => agent
                            .dispatch_with_host_terminal_grant(|approved| {
                                retain_declaration = approved;
                                command.spawn()
                            }),
                        _ => command.spawn(),
                    },
                )?
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
            if !retain_declaration {
                prepared.launch_declaration = None;
            }
            // The pane runs the command from here on, so its startup prompt may be read before
            // any later step of this launch can still fail.
            self.launch_created_pane = true;
            if let Some(metadata) = omp_capture_metadata.as_ref() {
                let pane_generation = crate::tmux::env::get_env(
                    session.name(),
                    crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY,
                );
                if !omp_generation_published
                    || pane_generation.as_deref() != Some(metadata.launch_id.as_str())
                {
                    omp_capture_metadata = None;
                }
            }

            if handoff_key.is_none() {
                self.apply_prepared_launch_state(&mut prepared, omp_capture_metadata.as_ref());
            }
            let pane = std::sync::Arc::new(pane);
            let receipt = handoff_key.map(|_| std::sync::Arc::clone(&pane));
            born = Some(resume::LaunchProbe {
                tmux_session: session.name().to_owned(),
                pane: Some(pane),
                expected: self.published_launch_conversation(),
            });
            self.record_abandoned_launch_conversation(&prepared);
            if let Some(key) = handoff_key {
                let receipt = receipt.ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
                storage.update(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == self.id)
                        .ok_or(LifecycleReservationError::Superseded)?;
                    row.validate_terminal_handoff(storage, key)?;
                    let launch = row
                        .terminal_handoff
                        .as_ref()
                        .and_then(|intent| intent.launch.as_ref())
                        .ok_or(LifecycleReservationError::Superseded)?;
                    anyhow::ensure!(
                        row.lifecycle_reservation_is_owned(
                            LifecycleOperation::Launch,
                            key.generation
                        ) && launch.generation == key.generation
                            && launch.receipt.is_none()
                            && (launch.prior.matches(row) || launch.launched.matches(row)),
                        LifecycleReservationError::Superseded
                    );
                    row.terminal_handoff
                        .as_mut()
                        .and_then(|intent| intent.launch.as_mut())
                        .ok_or(LifecycleReservationError::Superseded)?
                        .receipt = Some(std::sync::Arc::clone(&receipt));
                    row.sandbox_launch.clone_from(&self.sandbox_launch);
                    // The receipt proves this launch ran, so recovery must retain its absence
                    // consumption decision even if conversation publication never happens.
                    row.consume_checkpointed_absence(&prepared);
                    Ok(())
                })?;
                self.terminal_handoff
                    .as_mut()
                    .and_then(|intent| intent.launch.as_mut())
                    .ok_or(LifecycleReservationError::Superseded)?
                    .receipt = Some(receipt);
            }
            if let Some((_, transactions)) = prepared.sandbox_context_reset.as_ref() {
                crate::migrations::v033_isolate_sandbox_content::acknowledge_context_reset(
                    storage.storage(),
                    &self.id,
                    crate::migrations::v033_isolate_sandbox_content::NativeContextView::Terminal,
                    self.lifecycle_generation,
                    transactions,
                    None,
                )?;
            }
            if handoff_key.is_none() {
                let checkpoint = NativeBirthCheckpoint {
                    generation,
                    session_name: session.name().to_owned(),
                    receipt: born
                        .as_ref()
                        .and_then(|probe| probe.pane.clone())
                        .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?,
                    prior: prepared.expected_conversation.clone(),
                    launched: self.published_launch_conversation(),
                    capture_started_at: self.capture_started_at,
                    launch_executable: self.launch_executable.clone(),
                    launch_declaration: self.launch_declaration.clone(),
                    sandbox_launch: self.sandbox_launch.clone(),
                    omp_capture_metadata: omp_capture_metadata.clone(),
                };
                storage.update(|rows, _| {
                    let row = rows
                        .iter_mut()
                        .find(|row| row.id == self.id)
                        .ok_or(LifecycleReservationError::Superseded)?;
                    anyhow::ensure!(
                        row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
                            && row.unproven_native_birth_generation == Some(generation)
                            && checkpoint.prior.matches(row),
                        LifecycleReservationError::Superseded
                    );
                    row.native_birth_checkpoint = Some(Box::new(checkpoint));
                    row.unwritten_retry = None;
                    // The checkpoint and consumed absence must land together: recovery reloads
                    // the row before adopting the launched conversation snapshot.
                    row.consume_checkpointed_absence(&prepared);
                    row.sandbox_launch.clone_from(&self.sandbox_launch);
                    Ok(())
                })?;
                self.unwritten_retry = None;
            }
            #[cfg(test)]
            test_support::observe(self, test_support::FinalizePhase::Before);

            self.finalize_launch_with_store(
                session.name(),
                storage,
                &prepared.expected_conversation,
                omp_capture_metadata,
                canonicalized || prepared.require_conversation_publication,
            )?;

            #[cfg(test)]
            test_support::observe(self, test_support::FinalizePhase::After);
            let outcome = match launch_sid {
                Some(sid) => LaunchSidOutcome::Existing { sid },
                None => LaunchSidOutcome::Fresh { pinned_prior_sid },
            };
            let probe = born
                .take()
                .ok_or(LaunchIndeterminateCause::OwnershipUnproven)?;
            Ok((outcome, probe))
        })();
        result.map_err(|error| {
            let prior = prepared.expected_conversation;
            let born = match born {
                Some(probe) => Some((probe, prior)),
                None => {
                    self.adopt_conversation_state(prior);
                    self.capture_started_at = prior_capture_started_at;
                    if let Some((executable, declaration, sandbox_launch)) = prior_launch {
                        self.launch_executable = executable;
                        self.launch_declaration = declaration;
                        self.sandbox_launch = sandbox_launch;
                    }
                    None
                }
            };
            Box::new(resume::LaunchFailure { error, born })
        })
    }

    pub fn recover_native_birth_in(
        &mut self,
        storage: &dyn crate::session::SessionStore,
    ) -> Result<()> {
        let _title = crate::session::acquire_session_title_lock(&self.id)?;
        let _lifecycle = storage
            .storage()
            .acquire_instance_lifecycle_lock(&self.id)?;
        let Some(row) = storage.load()?.into_iter().find(|row| row.id == self.id) else {
            return Ok(());
        };
        *self = row;
        let Some(checkpoint) = self.native_birth_checkpoint.take() else {
            return Ok(());
        };
        let generation = checkpoint.generation;
        if self.is_structured()
            || self.terminal_handoff.is_some()
            || self.ensure_startable().is_err()
            || self.unproven_native_birth_generation != Some(generation)
            || !self.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation)
            || !(checkpoint.prior.matches(self) || checkpoint.launched.matches(self))
        {
            return Ok(());
        }
        let probe = resume::LaunchProbe {
            tmux_session: checkpoint.session_name.clone(),
            pane: Some(checkpoint.receipt),
            expected: checkpoint.launched.clone(),
        };
        if !probe.probe_birth()? {
            return Ok(());
        }
        self.capture_started_at = checkpoint.capture_started_at;
        self.launch_executable = checkpoint.launch_executable;
        self.record_launch_declaration(checkpoint.launch_declaration);
        self.sandbox_launch = checkpoint.sandbox_launch;
        if !checkpoint.launched.matches(self) {
            self.adopt_conversation_state(checkpoint.launched);
            self.finalize_launch_with_store(
                &checkpoint.session_name,
                storage,
                &checkpoint.prior,
                checkpoint.omp_capture_metadata,
                true,
            )?;
        }
        self.release_indeterminate_launch(storage, generation, &probe, None)
    }

    /// Persist consumption only with proven birth, matching the prior launch's exact absence.
    fn consume_checkpointed_absence(&mut self, prepared: &PreparedLaunch) {
        let prior = &prepared.expected_conversation;
        let consumed = prepared.is_existing
            && self.unwritten_pin.as_ref().is_some_and(|pin| {
                prior.session_id.as_ref() == Some(&pin.session_id)
                    && prior
                        .active
                        .as_ref()
                        .map(|active| active.launch_id.as_str())
                        .or_else(|| {
                            prior
                                .unresolved_launch
                                .as_ref()
                                .map(|launch| launch.launch_id.as_str())
                        })
                        == Some(pin.launch_id.as_str())
            });
        if consumed {
            self.unwritten_pin = None;
        }
    }

    fn published_launch_conversation(&self) -> ConversationState {
        let mut desired = self.conversation_state();
        desired.promote_on_launch(
            self.launch_has_session_publisher(),
            self.plugin_captures_last_launch(),
        );
        desired
    }

    fn apply_prepared_launch_state(
        &mut self,
        prepared: &mut PreparedLaunch,
        omp_capture_metadata: Option<&OmpCaptureMetadata>,
    ) {
        if let Some(canonical) = prepared.canonical_conversation.take() {
            self.adopt_conversation_state(canonical);
        }
        // Before the `take` below consumes the execution.
        self.launch_executable = prepared
            .execution
            .as_ref()
            .filter(|execution| execution.inputs.container.is_none())
            .map(|execution| execution.program.clone());
        self.sandbox_launch = prepared.sandbox_launch.take();
        let recorded = prepared.unresolved_launch.take();
        let minted_unresolved = recorded.is_some();
        // Without new launch evidence, keep the stored id's owner so another plugin cannot
        // receive it. A resume consumes absence evidence independently of that ownership.
        if prepared.is_existing {
            self.unwritten_pin = None;
        }
        let retains_owner = prepared.execution.is_none()
            && matches!(self.resume_intent, ResumeIntent::Default)
            && self.agent_session_id.is_some()
            && self.agent_session_id == prepared.expected_conversation.session_id;
        self.unresolved_launch = recorded.or_else(|| {
            self.unresolved_launch
                .take()
                .filter(|_| retains_owner)
                .map(|mut launch| {
                    launch.capture_current = false;
                    launch
                })
        });
        self.record_launch_declaration(prepared.launch_declaration.take());
        if let Some(execution) = prepared.execution.take() {
            let attested = self.attested_claude_store_route(&execution);
            let plugin_captures = execution.agent.capture_backend()
                == Some(crate::agents::SessionCaptureBackend::ExtensionSidecar);
            let container_cwd = execution
                .inputs
                .container
                .is_some()
                .then(|| execution.inputs.cwd.to_string_lossy().into_owned());
            let launch_id = execution.inputs.launch_id.clone();
            let capture_plugin = match &execution.agent {
                super::execution::NativeAgent::Declared(declared)
                    if declared.captures_launches() =>
                {
                    Some(declared.plugin_id().to_string())
                }
                _ => None,
            };
            self.active_execution = Some(ActiveExecution {
                capture_plugin,
                launch_id: execution.inputs.launch_id,
                binding: execution.binding.clone(),
                capture: execution
                    .capture
                    .or_else(|| omp_capture_metadata.cloned().map(CaptureContext::Omp)),
                container: execution.inputs.container,
                container_cwd: container_cwd.clone(),
            });

            debug_assert!(
                prepared.fork_mints_child
                    || !matches!(self.resume_intent, ResumeIntent::Fork { .. })
                    || self.agent_session_id.is_some(),
                "a non-minting fork must be seeded with its child"
            );
            if prepared.fork_mints_child {
                self.set_agent_conversation(None, None, None);
                if !prepared.fork_child_capturable {
                    self.resume_intent = ResumeIntent::Default;
                    self.resume_binding = None;
                }
            } else if let Some(sid) = self.agent_session_id.clone() {
                let existing = self.agent_session_binding.as_ref().filter(|binding| {
                    binding.session_id == sid
                        && (Self::same_execution(
                            binding.execution.as_ref(),
                            Some(&execution.binding),
                        ) || (matches!(self.resume_intent, ResumeIntent::Default)
                            && binding.is_known()
                            && binding
                                .execution
                                .as_ref()
                                .is_some_and(|prior| prior.agent == execution.binding.agent)))
                });
                let mut binding =
                    if matches!(prepared.expected_conversation.intent, ResumeIntent::Use(_)) {
                        self.resume_binding.clone()
                    } else {
                        existing.cloned()
                    }
                    .unwrap_or(ConversationBinding {
                        session_id: sid.clone(),
                        execution: Some(execution.binding.clone()),
                        provenance: ConversationProvenance::Preallocated,
                        transcript_path: None,
                    });
                if !plugin_captures
                    && matches!(prepared.expected_conversation.intent, ResumeIntent::Default)
                    && super::execution::transcript_confirms_reserved_claude_conversation(
                        &binding,
                        container_cwd.as_deref(),
                    )
                {
                    binding.provenance = ConversationProvenance::Observed;
                }
                // #4127: a legacy binding adopts the route this launch
                // attested, so the marker stops being derived from the
                // configuration as it stands the moment a launch settles it.
                // Both the binding being adopted and the ones still held are
                // stamped, and the save below carries whichever persists.
                // Sync compares observations against this record, so it must not stay storeless.
                if let Some(recorded) = binding.execution.as_mut().filter(|recorded| {
                    recorded.stores.is_empty()
                        && Self::execution_identity_matches(recorded, &execution.binding)
                }) {
                    recorded.stores.clone_from(&execution.binding.stores);
                }
                super::execution::attest_observed_default_store(&mut binding, attested.as_ref());
                self.attest_launch_default_store(attested.as_ref());
                self.record_minted_launch(prepared, &sid, &launch_id);
                self.set_agent_conversation(Some(sid), Some(binding), self.pi_session_path.clone());
            } else {
                self.minted_launch = None;
            }
        } else {
            self.active_execution = None;
            if !matches!(self.resume_intent, ResumeIntent::Default)
                || self.agent_session_binding.as_ref().is_none_or(|binding| {
                    self.agent_session_id.as_deref() != Some(binding.session_id.as_str())
                        || !binding.is_known()
                })
            {
                self.agent_session_binding = None;
            }
            if let (Some(sid), Some(launch), true) = (
                self.agent_session_id.clone(),
                self.unresolved_launch.clone(),
                minted_unresolved,
            ) {
                self.record_minted_launch(prepared, &sid, &launch.launch_id);
            }
        }
    }

    /// A launch that resumes the id leaves the minting launch's record alone; one that starts it
    /// fresh mints it again, whatever its provenance.
    fn record_minted_launch(&mut self, prepared: &PreparedLaunch, sid: &str, launch_id: &str) {
        if !prepared.is_existing
            && !matches!(prepared.expected_conversation.intent, ResumeIntent::Use(_))
        {
            self.minted_launch = Some(super::MintedLaunch {
                session_id: sid.to_owned(),
                launch_id: launch_id.to_owned(),
                confirmed: false,
            });
        } else if self
            .minted_launch
            .as_ref()
            .is_some_and(|minted| minted.session_id != sid)
        {
            self.minted_launch = None;
        }
    }

    fn record_abandoned_launch_conversation(&mut self, prepared: &PreparedLaunch) {
        if !prepared.is_existing {
            if let Some(prior_sid) = prepared.expected_conversation.session_id.as_deref() {
                match self.abandoned_prior_conversation(&prepared.expected_conversation, prior_sid)
                {
                    Some(abandoned) => {
                        self.retroactive_capture_excludes.insert(abandoned);
                    }
                    None => {
                        let source = self.active_execution.as_ref().map(|active| &active.binding);
                        self.retroactive_capture_excludes
                            .retain(|binding| !binding.excludes_capture(prior_sid, source));
                    }
                }
            }
        }
    }
    /// Name both stores when a recorded one outranks what a new session would
    /// use. Reported at the launch, not in the resolver, because a restart
    /// resolves twice and only the launch is one event.
    pub(super) fn report_store_override(
        &self,
        execution: Option<&super::execution::NativeExecution>,
    ) {
        if let Some((launch, new_session, source)) =
            execution.and_then(|execution| execution.store_override.as_ref())
        {
            tracing::warn!(target: "session.store",
                session = %self.id,
                launch_store = %launch.display(),
                new_session_store = %new_session.display(),
                new_session_store_source = %source,
                "the recorded Claude store overrides the store a new session would use here, so this launch runs on the account it recorded"
            );
        }
    }

    /// Post-launch setup: persist state, start pollers, and apply tmux options.
    pub(super) fn finalize_launch_with_store(
        &mut self,
        session_name: &str,
        storage: &dyn crate::session::SessionStore,
        expected: &ConversationState,
        omp_capture_metadata: Option<OmpCaptureMetadata>,
        confirm_desired_conversation: bool,
    ) -> Result<()> {
        let profile = storage.storage().profile();
        if let Some(metadata) = omp_capture_metadata.as_ref() {
            let published = serde_json::to_string(metadata).ok().and_then(|encoded| {
                crate::tmux::env::set_hidden_env(
                    session_name,
                    crate::tmux::env::AOE_OMP_CAPTURE_META_KEY,
                    &encoded,
                )
                .and_then(|()| {
                    crate::tmux::env::set_hidden_env(
                        session_name,
                        crate::tmux::env::AOE_OMP_CAPTURE_READY_KEY,
                        &metadata.launch_id,
                    )
                })
                .ok()
            });
            let _ = published;
        }

        self.launched_startup_turns = self.startup_turns().and_then(|declared| {
            crate::session::capture::launched_startup_turns(
                &self.get_tool_command(),
                &self.extra_args,
                &declared,
            )
        });
        let desired = confirm_desired_conversation.then(|| self.published_launch_conversation());
        let outcome = self.persist_session_id_with_storage(storage, expected);
        if desired.is_some_and(|desired| {
            !matches!(outcome, SidPersistOutcome::Published) || !desired.matches(self)
        }) {
            self.reconcile_from_store(storage)?;
            anyhow::bail!("durable publication was not confirmed; durable reconciliation was attempted but may be unavailable, and the pane may remain if reservation verification or teardown fails");
        }

        // Skip outcomes leave AOE_CAPTURED_SESSION_ID untouched: this path
        // runs before any poller publish, so env is empty for fresh sessions.
        let publish_sid = matches!(outcome, SidPersistOutcome::Published);
        let previous_captured = if publish_sid {
            None
        } else {
            crate::tmux::env::get_hidden_env(
                session_name,
                crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
            )
        };
        let captured_sid: Option<String> = if publish_sid {
            self.agent_session_id.clone()
        } else {
            None
        };

        let mut entries: Vec<(&str, &str, &str)> = vec![(
            session_name,
            crate::tmux::env::AOE_INSTANCE_ID_KEY,
            &self.id,
        )];
        if let Some(sid) = &captured_sid {
            entries.push((
                session_name,
                crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
                sid.as_str(),
            ));
        }
        if let Err(e) = crate::tmux::env::set_hidden_env_batch(&entries) {
            let keys: Vec<&str> = entries.iter().map(|(_, k, _)| *k).collect();
            tracing::warn!(target: "session.store",
            "Failed to set tmux env keys [{}] at finalize_launch: {}", keys.join(", "), e);
        }
        if let Some(previous) = previous_captured {
            if let Err(error) = crate::tmux::env::set_hidden_env(
                session_name,
                crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
                &previous,
            ) {
                tracing::warn!(target: "session.store", instance = %self.id, %error, "failed to restore the prior captured sid in tmux env");
            }
        }

        if publish_sid && self.agent_session_id.is_none() {
            if let Err(e) = crate::tmux::env::remove_hidden_env(
                session_name,
                crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
            ) {
                tracing::warn!(target: "session.store",
                instance = %self.id,
                "Failed to clear captured sid in tmux env: {}", e);
            }
        }

        // A launch re-evaluates the row, so its schedule goes. Clearing the working copy is not
        // enough: the live row keeps its own until the relaunch merge sees the stamp below.
        self.capture_poller.reset_repair();
        self.maybe_start_poller_since_in(CaptureStorage::Scoped(storage))?;

        self.status = Status::Starting;
        self.last_start_time = Some(std::time::Instant::now());

        // Apply status bar options in a background thread to avoid blocking
        // the TUI on the multiple tmux subprocess calls they require.
        let session_name = session_name.to_string();
        let instance_id_for_log = self.id.clone();
        let title = self.title.clone();
        let branch = self.worktree_info.as_ref().map(|w| w.branch.clone());
        let sandbox = self.sandbox_display();
        let options_profile = profile.to_string();
        match std::thread::Builder::new()
            .name(format!("finalize-tmux-{}", instance_id_for_log))
            .spawn(move || {
                if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::tmux::status_bar::apply_all_tmux_options(
                        &session_name,
                        &title,
                        branch.as_deref(),
                        sandbox.as_ref(),
                        &options_profile,
                    );
                })) {
                    tracing::error!(target: "session.store", "finalize-tmux thread panicked: {:?}", panic);
                }
            })
        {
            Ok(_handle) => {}
            Err(e) => {
                tracing::error!(target: "session.store",
                    session = %instance_id_for_log,
                    error = %e,
                    "Failed to spawn finalize-tmux thread"
                );
            }
        }
        Ok(())
    }
    /// The store route this launch actually applied, as a binding the stamp
    /// helper accepts (#4127).
    fn attested_claude_store_route(
        &self,
        execution: &super::execution::NativeExecution,
    ) -> Option<ExecutionBinding> {
        // A container routes to its own store; the host's Claude namespace says
        // nothing about it.
        if execution.inputs.container.is_some() {
            return None;
        }
        let home = super::hooks::host_home(&self.resolved_host_environment())?;
        let attested = attested_default_store(&execution.binding, &execution.routing, &home)?;
        Some(ExecutionBinding {
            exported_default_store: Some(attested),
            ..execution.binding.clone()
        })
    }

    #[cfg(test)]
    pub(super) fn finalize_launch(
        &mut self,
        session_name: &str,
        profile: &str,
        expected: &ConversationState,
        omp_capture_metadata: Option<OmpCaptureMetadata>,
        confirm_desired_conversation: bool,
    ) -> Result<()> {
        let storage = crate::session::storage::Storage::new_unwatched(profile)?;
        self.finalize_launch_with_store(
            session_name,
            &storage,
            expected,
            omp_capture_metadata,
            confirm_desired_conversation,
        )
    }
}
/// The store route a terminal launch attested, read off the routing table the
/// worker is about to be launched with (#4127).
///
/// That table, not the configuration as it stands, says whether the
/// default store was exported explicitly, so it is the only thing consulted
/// here: a launch that routed the store's variable at its default store
/// attested `true`, one that left it implicit attested `false`, and a launch
/// that attested nothing returns `None` so the binding keeps deriving its
/// route at read time until one does.
fn attested_default_store(
    binding: &ExecutionBinding,
    routing: &[(String, Option<String>)],
    home: &std::path::Path,
) -> Option<bool> {
    let declared = crate::session::capture::store::declared_store(&binding.agent)?;
    if binding.filesystem != "host" || binding.stores.len() != 1 {
        return None;
    }
    // A launch that recorded no route attested nothing.
    binding.exported_default_store?;
    let store = binding.stores.first()?;
    let routed = routing
        .iter()
        .find(|(key, _)| *key == declared.config_dir_env)
        .and_then(|(_, value)| value.as_deref())
        .and_then(|value| {
            crate::session::capture::canonicalize_allowing_missing_leaf(std::path::Path::new(value))
        })
        .zip(crate::session::capture::canonicalize_allowing_missing_leaf(
            store,
        ));
    Some(
        routed.is_some_and(|(routed, store)| routed == store)
            && crate::session::capture::store::is_default(declared, store, home),
    )
}

#[cfg(test)]
mod tests {
    use super::super::execution::{ExecutionBinding, NativeAgent, NativeExecution};
    use super::*;

    fn restart_execution(binding: ExecutionBinding, launch_id: &str) -> NativeExecution {
        let cwd = binding.cwd.clone();
        NativeExecution {
            agent: NativeAgent::Builtin(crate::agents::get_agent("claude").unwrap()),
            binding,
            routing: Vec::new(),
            case_insensitive_routing: &[],
            omp: None,
            inputs: super::super::execution::NativeLaunchInputs {
                launch_id: launch_id.into(),
                environment: Default::default(),
                raw_environment: Vec::new(),
                cwd,
                profile: "default".into(),
                container: None,
                docker_env: None,
                pane_env: Vec::new(),
                identity_extension: None,
            },
            program: "claude".into(),
            capture: None,
            pi_transcript_path: None,
            namespace_arguments: Vec::new(),
            target_session_id: None,
            resolved_target_session_id: None,
            pi_pinnable: false,
            opencode_preassign: false,
            opencode_schema: None,
            store_override: None,
        }
    }

    /// Each launch replaces the sandbox launch record: a launch with no execution stores its own, and one
    /// that brings none (an execution, or a capture that failed) leaves none behind.
    #[test]
    fn a_launch_replaces_the_sandbox_launch_record() {
        let dir = tempfile::tempdir().unwrap();
        let record = |launch_id: &str| super::super::SandboxLaunch {
            launch_id: launch_id.into(),
            container: crate::containers::launch_stop::fake_container(dir.path(), "docker", ""),
        };
        for (prior, launched, want) in [
            (None, Some(record("launch-2")), Some(record("launch-2"))),
            (
                Some(record("launch-1")),
                Some(record("launch-2")),
                Some(record("launch-2")),
            ),
            (Some(record("launch-1")), None, None),
        ] {
            let mut inst = Instance::new("record", "/tmp");
            inst.sandbox_launch = prior;
            let mut prepared = PreparedLaunch {
                command: None,
                is_existing: false,
                omp_capture_plan: None,
                fork_mints_child: false,
                fork_child_capturable: false,
                launch_env: Default::default(),
                expected_conversation: inst.conversation_state(),
                sandbox_context_reset: None,
                canonical_conversation: None,
                expected_prior_omp_generation: None,
                execution: None,
                sandbox_launch: launched.clone(),
                unresolved_launch: None,
                launch_declaration: None,
                require_conversation_publication: false,
            };
            inst.apply_prepared_launch_state(&mut prepared, None);
            assert_eq!(inst.sandbox_launch, want, "{launched:?}");
            assert!(inst.active_execution.is_none());
        }
    }

    /// The launch that restarts a reported-absent observed id is the one a second absence report names.
    #[test]
    fn a_reported_absent_observed_id_is_minted_by_its_restarting_launch() {
        use super::super::execution::ExecutionBinding;
        let cwd = std::path::PathBuf::from("/tmp");
        let mut inst = Instance::new("restart", "/tmp");
        inst.tool = "claude".into();
        inst.agent_session_id = Some("sid".into());
        let binding = ExecutionBinding {
            agent: "claude".into(),
            stores: Vec::new(),
            configuration: Vec::new(),
            cwd,
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        };
        inst.agent_session_binding = Some(ConversationBinding {
            session_id: "sid".into(),
            execution: Some(binding.clone()),
            provenance: ConversationProvenance::Observed,
            transcript_path: None,
        });
        inst.unwritten_pin = Some(super::super::UnwrittenPin {
            session_id: "sid".into(),
            launch_id: "launch-1".into(),
        });
        inst.minted_launch = Some(super::super::MintedLaunch {
            session_id: "sid".into(),
            launch_id: "launch-1".into(),
            confirmed: true,
        });
        let execution = restart_execution(binding, "launch-2");
        let mut prepared = PreparedLaunch {
            command: None,
            is_existing: false,
            omp_capture_plan: None,
            fork_mints_child: false,
            fork_child_capturable: false,
            launch_env: Default::default(),
            expected_conversation: inst.conversation_state(),
            sandbox_context_reset: None,
            canonical_conversation: None,
            expected_prior_omp_generation: None,
            execution: Some(execution),
            sandbox_launch: None,
            unresolved_launch: None,
            launch_declaration: None,
            require_conversation_publication: false,
        };
        inst.apply_prepared_launch_state(&mut prepared, None);
        let minted = inst.minted_launch.unwrap();
        assert_eq!(
            (minted.launch_id.as_str(), minted.confirmed),
            ("launch-2", false)
        );
    }

    /// An accepted absence report survives reload, makes the next declared launch start the same id
    /// fresh, and is consumed by the commit that publishes that launch, whose own absence is then
    /// reportable.
    #[test]
    #[serial_test::serial]
    fn an_accepted_absence_report_is_consumed_by_the_next_launchs_publication() {
        use crate::plugin::host_api::tests::{
            install_capture_plugin_at, report, seed_reserved, state,
        };
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _path = crate::session::test_support::install_login_shell_path_command(
            tmp.path(),
            "capture-helper",
            "#!/bin/sh\nexit 1\n",
        );
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let state = state(tmp.path());
        let id = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let load = || {
            storage
                .load()
                .unwrap()
                .into_iter()
                .find(|inst| inst.id == id)
                .unwrap()
        };
        let applied = serde_json::json!({ "applied": true });

        assert_eq!(report(&state, &id, "launch-1", false).unwrap(), applied);
        let mut inst = load();
        let pin = inst.unwritten_pin.clone().unwrap();
        assert_eq!(
            (pin.session_id.as_str(), pin.launch_id.as_str()),
            ("minted", "launch-1")
        );

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        let command = prepared.command.clone().unwrap();
        assert!(
            !prepared.is_existing
                && command.contains("--session-id minted")
                && !command.contains("--resume"),
            "the reported id starts a new session under the same id: {command}"
        );
        let launch = prepared
            .execution
            .as_ref()
            .unwrap()
            .inputs
            .launch_id
            .clone();
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert!(inst.unwritten_pin.is_some(), "memory only until the commit");
        assert_eq!(
            inst.persist_session_id_with_storage(&storage, &prepared.expected_conversation),
            SidPersistOutcome::Published
        );

        let published = load();
        assert!(published.unwritten_pin.is_none());
        let minted = published.minted_launch.unwrap();
        assert_eq!(
            (minted.launch_id.as_str(), minted.confirmed),
            (launch.as_str(), false)
        );
        assert_eq!(
            report(&state, &id, "launch-1", false).unwrap(),
            serde_json::json!({ "applied": false, "reason": "stale" })
        );
        assert_eq!(report(&state, &id, &launch, false).unwrap(), applied);
    }

    /// A tool only a plugin declares passes the fork gate and launches with its declared arguments.
    #[test]
    #[serial_test::serial]
    fn a_plugin_only_agent_forks_with_its_declared_arguments() {
        use crate::plugin::host_api::tests::{
            install_plugin_manifest, report, seed_reserved, set_capture, state,
        };
        use crate::session::fork::{apply_terminal_fork_seed, terminal_fork_seed, ForkSeed};
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _path = crate::session::test_support::install_login_shell_path_command(
            tmp.path(),
            "fork-helper",
            "#!/bin/sh\nexit 1\n",
        );
        install_plugin_manifest(
            "acme.capture",
            r#"id = "acme.capture"
name = "Fork"
version = "1.0.0"
api_version = 75
capabilities = ["runtime.worker", "session.write"]
[runtime]
kind = "command"
system = true
command = ["node"]
[[agent_integrations]]
tool = "fork-helper"
command = "fork-helper"
[agent_integrations.session_id]
method = "fork-helper.session_id"
[agent_integrations.launch.fork]
args = "--from {parent} --branch --as {child}"
[agent_integrations.launch.resume]
kind = "flag_pair"
existing = "--from"
new_session = "--as-new"
[agent_integrations.launch.capture]
backend = "extension_sidecar"
host = "pane_scoped"
sandbox = "unsupported"
preassign = true
"#,
        );
        seed_reserved(tmp.path(), "fork-helper", crate::session::Status::Stopped);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        // The child takes `minted`, the id `report` and `set_capture` name.
        storage
            .update(|rows, _| {
                rows[0].agent_session_id = Some("source".into());
                let binding = rows[0].agent_session_binding.as_mut().unwrap();
                binding.session_id = "source".into();
                binding.provenance = ConversationProvenance::Observed;
                Ok(())
            })
            .unwrap();
        let parent = storage.load().unwrap().remove(0);

        let seed = terminal_fork_seed(parent.fork_parent_ref().unwrap(), "minted".into(), &parent);
        let Ok(ForkSeed::Terminal {
            parent: binding,
            child_session_id,
            ..
        }) = seed
        else {
            panic!("the declared agent must fork: {seed:?}");
        };
        let mut child = Instance::new("child", &tmp.path().to_string_lossy());
        child.tool = "fork-helper".into();
        child.status = crate::session::Status::Stopped;
        let config = crate::session::config::SessionConfig::default();
        apply_terminal_fork_seed(
            &mut child,
            &config,
            "default",
            *binding,
            child_session_id,
            None,
            None,
        )
        .unwrap();
        let id = child.id.clone();
        storage
            .update(|rows, _| {
                rows.push(child.clone());
                Ok(())
            })
            .unwrap();
        let load = || {
            let rows = storage.load().unwrap();
            rows.into_iter().find(|row| row.id == id).unwrap()
        };
        let prepare = || {
            let mut row = load();
            let mut prepared = row
                .prepare_launch_command(row.conversation_state())
                .unwrap();
            row.apply_prepared_launch_state(&mut prepared, None);
            row.record_abandoned_launch_conversation(&prepared);
            (row, prepared)
        };
        let publish = |(mut row, prepared): (Instance, PreparedLaunch)| {
            assert_eq!(
                row.persist_session_id_with_storage(&storage, &prepared.expected_conversation),
                SidPersistOutcome::Published
            );
            let launch_id = row.active_execution.unwrap().launch_id;
            (prepared.command.unwrap(), launch_id)
        };
        let launch = || publish(prepare());
        let reserve = |held: bool| {
            storage
                .update(|rows, _| {
                    let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                    row.lifecycle_reservation =
                        held.then(|| crate::session::LifecycleReservation {
                            op: crate::session::LifecycleOperation::Launch,
                            generation: row.lifecycle_generation,
                            at: crate::time::Timestamp::now(),
                            owner: None,
                        });
                    Ok(())
                })
                .unwrap();
        };
        let recorded_parent = || load().resume_binding.map(|parent| parent.session_id);
        let state = state(tmp.path());
        let applied = serde_json::json!({ "applied": true });
        let fork = "--from source --branch --as minted";

        let (command, first) = launch();
        assert!(command.contains(fork), "{command}");
        assert_eq!(recorded_parent().as_deref(), Some("source"));

        assert_eq!(report(&state, &id, &first, false).unwrap(), applied);
        // A delayed report naming the old launch must not change the row under the retry.
        reserve(true);
        let retry = prepare();
        let before = load().conversation_state();
        assert_eq!(
            set_capture(&state, &id, &first).unwrap(),
            serde_json::json!({ "applied": false, "reason": "active" })
        );
        assert!(before.matches(&load()));
        let (command, second) = publish(retry);
        assert!(command.contains(fork), "{command}");
        assert_eq!(load().active_execution.unwrap().launch_id, second);
        reserve(false);

        // A restart before any report resumes the child, so no absence can be reported for it.
        let (command, resumed) = launch();
        assert!(
            command.contains("--from minted") && !command.contains("--branch"),
            "{command}"
        );
        let stale = serde_json::json!({ "applied": false, "reason": "stale" });
        assert_eq!(report(&state, &id, &second, false).unwrap(), stale);
        assert_eq!(report(&state, &id, &resumed, false).unwrap(), stale);
        let (command, latest) = launch();
        assert!(
            command.contains("--from minted") && !command.contains("--branch"),
            "{command}"
        );

        assert_eq!(set_capture(&state, &id, &latest).unwrap(), applied);
        assert!(!load().minted_launch.unwrap().confirmed);
        assert!(load().agent_session_binding.unwrap().is_known());
        assert_eq!(recorded_parent().as_deref(), Some("source"));

        assert_eq!(report(&state, &id, &latest, true).unwrap(), applied);
        let (command, _) = launch();
        assert!(
            command.contains("--from minted") && !command.contains("--branch"),
            "{command}"
        );
        assert_eq!(recorded_parent(), None);
        let row = load();
        terminal_fork_seed(row.fork_parent_ref().unwrap(), "next".into(), &row).unwrap();
    }

    /// A reported-absent observed id whose recorded cwd is a symlink to the launch's cwd is the
    /// same execution: its binding is kept, nothing is excluded from capture, and the replacement
    /// launch's own report is accepted.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_reported_absent_id_keeps_its_binding_when_the_cwd_is_a_symlink_to_the_launch() {
        use crate::plugin::host_api::tests::{
            install_capture_plugin_at, report, seed_reserved, state,
        };
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _path = crate::session::test_support::install_login_shell_path_command(
            tmp.path(),
            "capture-helper",
            "#!/bin/sh\nexit 1\n",
        );
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let (real, link) = (tmp.path().join("real"), tmp.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let state = state(tmp.path());
        let id = seed_reserved(&real, "capture-helper", crate::session::Status::Stopped);
        report(&state, &id, "launch-1", false).unwrap();
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        storage
            .update(|instances, _| {
                for inst in instances.iter_mut().filter(|inst| inst.id == id) {
                    let binding = inst.agent_session_binding.as_mut().unwrap();
                    binding.provenance = ConversationProvenance::Observed;
                    binding.execution.as_mut().unwrap().cwd = link.clone();
                }
                Ok(())
            })
            .unwrap();
        let load = || {
            storage
                .load()
                .unwrap()
                .into_iter()
                .find(|i| i.id == id)
                .unwrap()
        };

        let mut inst = load();
        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        let launch = prepared
            .execution
            .as_ref()
            .unwrap()
            .inputs
            .launch_id
            .clone();
        inst.apply_prepared_launch_state(&mut prepared, None);
        inst.record_abandoned_launch_conversation(&prepared);
        assert_eq!(
            inst.persist_session_id_with_storage(&storage, &prepared.expected_conversation),
            SidPersistOutcome::Published
        );

        let published = load();
        let binding = published.agent_session_binding.as_ref().unwrap();
        assert_eq!(
            (
                &binding.provenance,
                binding.execution.as_ref().unwrap().cwd.as_path()
            ),
            (&ConversationProvenance::Observed, link.as_path())
        );
        assert!(inst.retroactive_capture_excludes.is_empty());
        assert_eq!(
            report(&state, &id, &launch, false).unwrap(),
            serde_json::json!({ "applied": true })
        );
    }

    /// A fresh declared launch puts the minted id on the launch line and records it as that
    /// launch's reservation.
    #[test]
    #[serial_test::serial]
    fn a_fresh_preassigned_launch_names_its_minted_id_on_the_line_and_reserves_it() {
        use crate::plugin::host_api::tests::install_capture_plugin_at;
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _path = crate::session::test_support::install_login_shell_path_command(
            tmp.path(),
            "capture-helper",
            "#!/bin/sh\nexit 1\n",
        );
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let mut inst = Instance::new("fresh", tmp.path().to_str().unwrap());
        inst.tool = "capture-helper".into();

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        let command = prepared.command.clone().unwrap();
        let launch = prepared
            .execution
            .as_ref()
            .unwrap()
            .inputs
            .launch_id
            .clone();
        inst.apply_prepared_launch_state(&mut prepared, None);

        let sid = inst.agent_session_id.clone().unwrap();
        assert!(
            command.contains(&format!("--session-id {sid}")) && !command.contains("--resume"),
            "{command}"
        );
        assert_eq!(
            inst.agent_session_binding.unwrap().provenance,
            ConversationProvenance::Preallocated
        );
        let minted = inst.minted_launch.unwrap();
        assert_eq!(
            (minted.session_id, minted.launch_id, minted.confirmed),
            (sid, launch, false)
        );
    }

    /// A Claude row whose first launch, in an Apple Container, minted the returned id.
    fn minted_in_apple_container(root: &std::path::Path) -> (impl Sized, Instance, String) {
        let home = crate::session::test_support::isolate_app_dir_at(root);
        let (path, mut inst) = super::super::test_helpers::apple_container_instance(root, "claude");

        let mut first = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        assert!(first.execution.is_none());
        let command = first.command.clone().unwrap();
        inst.apply_prepared_launch_state(&mut first, None);
        let sid = inst.agent_session_id.clone().unwrap();
        assert!(
            command.contains(&format!("--session-id {sid}")),
            "{command}"
        );
        ((path, home), inst, sid)
    }

    /// Apple Container resolves no execution, so the id its first launch minted has none to check,
    /// and the next start must resume it rather than refuse.
    #[test]
    #[serial_test::serial]
    fn an_apple_container_restart_resumes_the_id_its_first_launch_minted() {
        let tmp = tempfile::tempdir().unwrap();
        let (_guards, mut inst, sid) = minted_in_apple_container(tmp.path());
        let second = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap_or_else(|error| panic!("the second start was refused: {error:#}"));
        let command = second.command.unwrap();
        assert!(
            second.is_existing && command.contains(&format!("--resume {sid}")),
            "{command}"
        );
    }

    /// What the row does record, or the user chose, still refuses, and so does another failure.
    #[test]
    #[serial_test::serial]
    fn an_apple_container_restart_refuses_a_bound_or_pinned_id() {
        let tmp = tempfile::tempdir().unwrap();
        let (_guards, mut inst, sid) = minted_in_apple_container(tmp.path());
        let mut bound = inst.clone();
        bound.agent_session_binding = Some(ConversationBinding {
            session_id: sid.clone(),
            execution: Some(ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: "/workspace/project".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: ConversationProvenance::Preallocated,
            transcript_path: None,
        });
        let mut pinned = inst.clone();
        pinned.resume_intent = ResumeIntent::Use(sid);
        for mut refused in [bound, pinned] {
            assert!(refused
                .prepare_launch_command(refused.conversation_state())
                .is_err());
        }
        super::super::execution::FAIL_NEXT_NATIVE_RESOLUTION.with(|fail| fail.set(true));
        assert!(inst
            .prepare_launch_command(inst.conversation_state())
            .is_err());
    }

    /// Prime needs its execution attested, so a stored id stays a managed refusal there.
    #[test]
    #[serial_test::serial]
    fn an_apple_container_prime_resume_is_a_managed_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let (_path, mut inst) =
            super::super::test_helpers::apple_container_instance(tmp.path(), "prime-agent");
        inst.agent_session_id = Some("11111111-2222-3333-4444-555555555555".into());
        let error = inst
            .prepare_launch_command(inst.conversation_state())
            .err()
            .expect("the resume is refused");
        assert!(error.is::<ManagedResumeRefused>(), "{error:#}");
    }

    /// A stopped row whose tool `plugin` preassigns ids for and captures, on the host or in an
    /// Apple Container.
    fn preassigned_row(
        root: &std::path::Path,
        plugin: &str,
        tool: &str,
        sandboxed: bool,
    ) -> (impl Sized, String) {
        use crate::plugin::host_api::tests::{install_capture_plugin_at, install_plugin_manifest};
        let reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir_at(root);
        install_capture_plugin_at(plugin, tool, 75);
        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join(plugin)
            .join("aoe-plugin.toml");
        let manifest = std::fs::read_to_string(path)
            .unwrap()
            .replace("sandbox = \"unsupported\"", "sandbox = \"pane_scoped\"")
            .replace(
                "[\"runtime.worker\"]",
                "[\"runtime.worker\", \"session.write\"]",
            )
            .replace(
                "preassign = true\n",
                "preassign = true\n[agent_integrations.launch.env]\nLAUNCH = \"{launch_id}\"\n",
            );
        install_plugin_manifest(plugin, &manifest);
        let (runtime, mut inst) = super::super::test_helpers::apple_container_instance(root, tool);
        let agent = crate::session::test_support::install_login_shell_path_command(
            root,
            tool,
            "#!/bin/sh\nexit 1\n",
        );
        if !sandboxed {
            inst.sandbox_info = None;
        }
        inst.status = Status::Stopped;
        let id = inst.id.clone();
        crate::session::Storage::new_unwatched("default")
            .unwrap()
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        ((agent, runtime, home, reload), id)
    }

    /// Prepare, apply and publish one start of the stored row. A host launch resolves an execution
    /// unless `unresolved` injects the failure; an Apple Container one never does.
    fn publish_start(id: &str, unresolved: bool) -> (PreparedLaunch, Instance) {
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let load = || {
            let rows = storage.load().unwrap();
            rows.into_iter().find(|row| row.id == id).unwrap()
        };
        let mut inst = load();
        super::super::execution::FAIL_NEXT_NATIVE_RESOLUTION
            .with(|fail| fail.set(unresolved && !inst.is_sandboxed()));
        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap_or_else(|error| panic!("the start was refused: {error:#}"));
        assert_eq!(prepared.execution.is_none(), unresolved);
        inst.apply_prepared_launch_state(&mut prepared, None);
        inst.record_abandoned_launch_conversation(&prepared);
        assert_eq!(
            inst.persist_session_id_with_storage(&storage, &prepared.expected_conversation),
            SidPersistOutcome::Published
        );
        // The launch commit stores the owner and the sandbox launch.
        storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.launch_declaration.clone_from(&inst.launch_declaration);
                row.sandbox_launch.clone_from(&inst.sandbox_launch);
                Ok(())
            })
            .unwrap();
        (prepared, load())
    }

    /// A preassigned launch that resolves no execution still names a minted id, and its
    /// environment, its record and the mint share one launch id.
    #[test]
    #[serial_test::serial]
    fn an_unresolved_preassigned_launch_mints_and_records_its_id() {
        for sandboxed in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let (_guards, id) =
                preassigned_row(tmp.path(), "acme.capture", "capture-helper", sandboxed);

            let (prepared, row) = publish_start(&id, true);

            let sid = row.agent_session_id.clone().unwrap();
            let launch = row.unresolved_launch.clone().unwrap();
            let command = prepared.command.unwrap();
            assert!(
                command.contains(&format!("--session-id {sid}")),
                "{command}"
            );
            let named = ("LAUNCH".to_owned(), launch.launch_id.clone());
            assert!(
                prepared.launch_env.container.contains(&named)
                    || command.contains(&format!("LAUNCH='{}'", launch.launch_id)),
                "{command}"
            );
            assert_eq!(launch.plugin, "acme.capture");
            assert_eq!(
                crate::plugin::agent_integration::active_launch(&row),
                Some(launch.launch_id.as_str())
            );
            let minted = row.minted_launch.unwrap();
            assert_eq!(
                (minted.session_id, minted.launch_id, minted.confirmed),
                (sid, launch.launch_id, false)
            );
            assert!(row.agent_session_binding.is_none());
        }
    }

    /// The next start resumes the id, also for a takeover of a bundled tool, and the plugin can
    /// confirm it from that launch without the following start being refused.
    #[test]
    #[serial_test::serial]
    fn an_unresolved_preassigned_id_resumes_before_and_after_it_is_confirmed() {
        use crate::plugin::host_api::tests::{report_as, state};
        for (plugin, tool, sandboxed) in [
            ("acme.capture", "capture-helper", true),
            ("aoe.capture", "claude", true),
            ("aoe.capture", "claude", false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (_guards, id) = preassigned_row(tmp.path(), plugin, tool, sandboxed);
            let (_, first) = publish_start(&id, true);
            let sid = first.agent_session_id.unwrap();

            for confirmed in [false, true] {
                let (prepared, row) = publish_start(&id, true);
                let command = prepared.command.unwrap();
                assert!(
                    prepared.is_existing && command.contains(&format!("--resume {sid}")),
                    "{tool} {command}"
                );
                assert_eq!(row.minted_launch.unwrap().confirmed, confirmed);
                let launch = row.unresolved_launch.unwrap().launch_id;
                assert_eq!(
                    report_as(&state(tmp.path()), plugin, &id, &sid, &launch, true).unwrap(),
                    serde_json::json!({ "applied": true })
                );
            }
        }
    }

    /// Whatever takes the tool over from the plugin is not handed the id its launch left
    /// unresolved, whether or not the new launch resolves an execution.
    #[test]
    #[serial_test::serial]
    fn an_unresolved_id_is_not_resumed_by_another_provider() {
        let (declared, bundled) = ("capture-helper", "claude");
        for (tool, next, sandboxed, resolves) in [
            (declared, Some("acme.other"), false, false),
            (declared, Some("acme.other"), false, true),
            (declared, Some("acme.other"), true, false),
            (bundled, None, false, false),
            (bundled, None, false, true),
            (bundled, None, true, false),
            (declared, None, false, false),
        ] {
            let case = format!("{tool} to {next:?} sandboxed={sandboxed} resolves={resolves}");
            let tmp = tempfile::tempdir().unwrap();
            let plugin = if tool == bundled {
                "aoe.capture"
            } else {
                "acme.capture"
            };
            let (_guards, id) = preassigned_row(tmp.path(), plugin, tool, sandboxed);
            let (_, mut row) = publish_start(&id, true);
            let sid = row.agent_session_id.clone().unwrap();
            replace_plugin(plugin, next);
            let provider = row.declared_agent();
            assert_eq!(provider.as_ref().map(|agent| agent.plugin_id()), next);

            super::super::execution::FAIL_NEXT_NATIVE_RESOLUTION
                .with(|fail| fail.set(!sandboxed && !resolves));
            match row.prepare_launch_command(row.conversation_state()) {
                Err(error) => assert_eq!(
                    error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                    ManagedResumeCause::PluginReplaced,
                    "{case}: {error:#}"
                ),
                Ok(prepared) => {
                    // Nothing that takes an id provides the tool any more.
                    assert!(tool == declared && next.is_none(), "{case}: handed over");
                    assert!(
                        !prepared.command.unwrap_or_default().contains(&sid),
                        "{case}"
                    );
                }
            }
        }
    }

    /// A launch with no plugin for the tool hands the id to no agent, so its owner stays on record:
    /// another plugin that then provides the tool is refused, and the owner resumes it.
    #[test]
    #[serial_test::serial]
    fn a_launch_without_the_plugin_keeps_the_owner_of_an_unresolved_id() {
        use crate::plugin::host_api::tests::{report_as, set_capture_as, state};
        let owner = "acme.capture";
        for (sandboxed, next) in [
            (false, "acme.other"),
            (true, "acme.other"),
            (false, owner),
            (true, owner),
        ] {
            let case = format!("{next} sandboxed={sandboxed}");
            let tmp = tempfile::tempdir().unwrap();
            let (_guards, id) = preassigned_row(tmp.path(), owner, "capture-helper", sandboxed);
            let path = crate::plugin::plugins_dir().unwrap().join(owner);
            let manifest = std::fs::read_to_string(path.join("aoe-plugin.toml")).unwrap();
            let (_, first) = publish_start(&id, true);
            let sid = first.agent_session_id.unwrap();
            let old_launch = first.unresolved_launch.unwrap().launch_id;

            replace_plugin(owner, None);
            let (fallback, mut row) = publish_start(&id, true);
            assert!(!fallback.command.unwrap_or_default().contains(&sid));
            assert_eq!(row.agent_session_id.as_ref(), Some(&sid), "{case}");
            let retained = row.unresolved_launch.as_ref().unwrap();
            assert_eq!(retained.plugin, owner, "{case}");
            assert_eq!(retained.launch_id, old_launch, "{case}");
            assert!(!retained.capture_current, "{case}");
            if sandboxed {
                let launch = &row.sandbox_launch.as_ref().unwrap().launch_id;
                let active = crate::plugin::agent_integration::active_launch(&row);
                assert_eq!(active, Some(launch.as_str()), "{case}");
            } else {
                assert_eq!(crate::plugin::agent_integration::active_launch(&row), None);
            }

            crate::plugin::host_api::tests::install_plugin_manifest(
                next,
                &manifest.replace(owner, next),
            );
            if next == owner {
                let state = state(tmp.path());
                let stale = serde_json::json!({ "applied": false, "reason": "stale" });
                let expected = row.conversation_state();
                let pin = row.unwritten_pin.clone();
                for launch in std::iter::once(old_launch.as_str()).chain(
                    row.sandbox_launch
                        .as_ref()
                        .map(|launch| launch.launch_id.as_str()),
                ) {
                    for reported in [sid.as_str(), "late-conversation"] {
                        assert_eq!(
                            set_capture_as(&state, owner, &id, reported, Some(launch)).unwrap(),
                            stale,
                            "{case} set {reported} {launch}"
                        );
                    }
                    for exists in [false, true] {
                        assert_eq!(
                            report_as(&state, owner, &id, &sid, launch, exists).unwrap(),
                            stale,
                            "{case} exists={exists} {launch}"
                        );
                    }
                }
                assert_eq!(
                    set_capture_as(&state, owner, &id, "late-conversation", None).unwrap(),
                    stale,
                    "{case} unnamed capture"
                );
                let reloaded = crate::session::Storage::new_unwatched("default")
                    .unwrap()
                    .load()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == id)
                    .unwrap();
                assert_eq!(reloaded.conversation_state(), expected, "{case}");
                assert_eq!(reloaded.unwritten_pin, pin, "{case}");
            }
            super::super::execution::FAIL_NEXT_NATIVE_RESOLUTION.with(|fail| fail.set(!sandboxed));
            match row.prepare_launch_command(row.conversation_state()) {
                Ok(prepared) => {
                    let resumes = prepared
                        .command
                        .unwrap()
                        .contains(&format!("--resume {sid}"));
                    assert!(next == owner && resumes, "{case}: handed over");
                }
                Err(error) => {
                    let refused = error.downcast_ref::<ManagedResumeRefused>();
                    let replaced =
                        refused.is_some_and(|r| r.0 == ManagedResumeCause::PluginReplaced);
                    assert!(next != owner && replaced, "{case}: {error:#}");
                }
            }
            if next == owner {
                let (prepared, resumed) = publish_start(&id, true);
                assert!(prepared
                    .command
                    .unwrap()
                    .contains(&format!("--resume {sid}")));
                let current = resumed.unresolved_launch.unwrap();
                assert!(current.capture_current);
                assert_ne!(current.launch_id, old_launch);
                assert_eq!(
                    report_as(
                        &state(tmp.path()),
                        owner,
                        &id,
                        &sid,
                        &current.launch_id,
                        true
                    )
                    .unwrap(),
                    serde_json::json!({ "applied": true }),
                    "{case} current capture after reload"
                );
            }
        }
    }

    /// A fallback consumes neither the stored id nor an absence its owner already reported.
    #[test]
    #[serial_test::serial]
    fn an_unresolved_absence_survives_a_launch_without_its_plugin() {
        use crate::plugin::host_api::tests::{install_plugin_manifest, report_as, state};
        let owner = "acme.capture";
        for sandboxed in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (_guards, id) = preassigned_row(tmp.path(), owner, "capture-helper", sandboxed);
            let manifest = std::fs::read_to_string(
                crate::plugin::plugins_dir()
                    .unwrap()
                    .join(owner)
                    .join("aoe-plugin.toml"),
            )
            .unwrap();
            let (_, first) = publish_start(&id, true);
            let sid = first.agent_session_id.unwrap();
            let old_launch = first.unresolved_launch.unwrap().launch_id;
            let state = state(tmp.path());
            assert_eq!(
                report_as(&state, owner, &id, &sid, &old_launch, false).unwrap(),
                serde_json::json!({ "applied": true })
            );

            replace_plugin(owner, None);
            let (_, fallback) = publish_start(&id, true);
            let pin = fallback.unwritten_pin.unwrap();
            assert_eq!(pin.session_id, sid);
            assert_eq!(pin.launch_id, old_launch);
            assert!(!fallback.unresolved_launch.unwrap().capture_current);

            install_plugin_manifest(owner, &manifest);
            assert_eq!(
                report_as(&state, owner, &id, &sid, &old_launch, true).unwrap(),
                serde_json::json!({ "applied": false, "reason": "stale" })
            );
            let (prepared, retried) = publish_start(&id, true);
            let command = prepared.command.unwrap();
            assert!(!prepared.is_existing && command.contains(&format!("--session-id {sid}")));
            assert!(!command.contains("--resume"), "{command}");
            assert_eq!(retried.agent_session_id.as_deref(), Some(sid.as_str()));
            assert!(retried.unwritten_pin.is_none());
            let current = retried.unresolved_launch.unwrap();
            assert!(current.capture_current);
            assert_ne!(current.launch_id, old_launch);
            let minted = retried.minted_launch.unwrap();
            assert_eq!(minted.launch_id, current.launch_id);
            assert!(!minted.confirmed);
            assert_eq!(
                report_as(&state, owner, &id, &sid, &current.launch_id, true).unwrap(),
                serde_json::json!({ "applied": true })
            );
        }
    }

    const UNCAPTURED_RESUME: &str = r#"
            id = "acme.capture"
            name = "Capture"
            version = "1.0.0"
            api_version = 75
            capabilities = []
            [[agent_integrations]]
            tool = "capture-helper"
            command = "capture-helper"
            [agent_integrations.launch.resume]
            kind = "flag_pair"
            existing = "--resume"
            new_session = "--session-id"
            [agent_integrations.launch.capture]
            backend = "extension_sidecar"
            host = "pane_scoped"
            sandbox = "pane_scoped"
            preassign = false
        "#;

    /// A declaration that stopped capturing can still consume the id with its resume selector.
    #[test]
    #[serial_test::serial]
    fn an_uncaptured_resume_consumes_the_previous_launchs_absence() {
        use crate::plugin::host_api::tests::{install_plugin_manifest, report_as, state};
        let owner = "acme.capture";
        for sandboxed in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let (_guards, id) = preassigned_row(tmp.path(), owner, "capture-helper", sandboxed);
            let manifest = std::fs::read_to_string(
                crate::plugin::plugins_dir()
                    .unwrap()
                    .join(owner)
                    .join("aoe-plugin.toml"),
            )
            .unwrap();
            let (_, first) = publish_start(&id, true);
            let sid = first.agent_session_id.unwrap();
            let launch = first.unresolved_launch.unwrap().launch_id;
            assert_eq!(
                report_as(&state(tmp.path()), owner, &id, &sid, &launch, false).unwrap(),
                serde_json::json!({ "applied": true })
            );

            install_plugin_manifest(owner, UNCAPTURED_RESUME);
            let (prepared, mut consumed) = publish_start(&id, true);
            let command = prepared.command.unwrap();
            assert!(prepared.is_existing && command.contains(&format!("--resume {sid}")));
            let retained = consumed.unresolved_launch.as_ref().unwrap();
            assert_eq!(retained.plugin, owner);
            assert_eq!(retained.launch_id, launch);
            assert!(!retained.capture_current);
            assert!(consumed.unwritten_pin.is_none());
            assert_eq!(consumed.agent_session_id.as_deref(), Some(sid.as_str()));

            replace_plugin(owner, Some("acme.other"));
            let error = consumed
                .prepare_launch_command(consumed.conversation_state())
                .err()
                .expect("a replacement plugin must not receive the retained conversation");
            assert_eq!(
                error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                ManagedResumeCause::PluginReplaced
            );
            replace_plugin("acme.other", None);
            install_plugin_manifest(owner, &manifest);
            let (prepared, resumed) = publish_start(&id, true);
            let command = prepared.command.unwrap();
            assert!(prepared.is_existing && command.contains(&format!("--resume {sid}")));
            assert!(!command.contains("--session-id"), "{command}");
            assert_eq!(resumed.agent_session_id.as_deref(), Some(sid.as_str()));
        }
    }

    /// A crash between proven birth and conversation publication must not replay old absence.
    #[test]
    #[serial_test::serial]
    fn a_recovered_uncaptured_resume_keeps_its_absence_consumed() {
        use crate::plugin::host_api::tests::{install_plugin_manifest, report_as, state};
        let tmp = tempfile::tempdir().unwrap();
        let owner = "acme.capture";
        let (_guards, id) = preassigned_row(tmp.path(), owner, "capture-helper", false);
        let Some(_tmux) = hook_launch_env(tmp.path()) else {
            return;
        };
        let manifest = std::fs::read_to_string(
            crate::plugin::plugins_dir()
                .unwrap()
                .join(owner)
                .join("aoe-plugin.toml"),
        )
        .unwrap();
        let (_, first) = publish_start(&id, true);
        let sid = first.agent_session_id.unwrap();
        let launch = first.unresolved_launch.unwrap().launch_id;
        assert_eq!(
            report_as(&state(tmp.path()), owner, &id, &sid, &launch, false).unwrap(),
            serde_json::json!({ "applied": true })
        );
        install_plugin_manifest(owner, UNCAPTURED_RESUME);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut row = storage.load().unwrap().remove(0);
        row.acquire_lifecycle_reservation(
            &storage,
            LifecycleOperation::Launch,
            Some(Status::Starting),
        )
        .unwrap();
        super::super::execution::FAIL_NEXT_NATIVE_RESOLUTION.with(|fail| fail.set(true));
        let mut prepared = row
            .prepare_launch_command(row.conversation_state())
            .unwrap();
        assert!(prepared.is_existing);
        assert!(prepared
            .command
            .as_ref()
            .unwrap()
            .contains(&format!("--resume {sid}")));
        // Keep the proven pane available while the interrupted publication is recovered.
        prepared.command = Some("exec sleep 60".into());
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            row.tmux_session().unwrap().name(),
        );
        let observer = test_support::FinalizeObserver::install(id.clone(), |_, phase| {
            if matches!(phase, test_support::FinalizePhase::Before) {
                panic!("interrupt after the durable birth checkpoint");
            }
        });
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            row.spawn_prepared_launch(None, &storage, prepared)
        }));
        drop(observer);
        assert!(interrupted.is_err());
        let checkpointed = storage.load().unwrap().remove(0);
        assert!(checkpointed.native_birth_checkpoint.is_some());
        assert!(checkpointed.unwritten_pin.is_none());

        row.recover_native_birth_in(&storage).unwrap();
        let recovered = storage.load().unwrap().remove(0);
        assert!(recovered.lifecycle_reservation.is_none());
        assert!(recovered.unwritten_pin.is_none());
        let retained = recovered.unresolved_launch.unwrap();
        assert_eq!(retained.plugin, owner);
        assert!(!retained.capture_current);
        install_plugin_manifest(owner, &manifest);
        let (prepared, _) = publish_start(&id, true);
        assert!(prepared.is_existing);
        assert!(prepared
            .command
            .unwrap()
            .contains(&format!("--resume {sid}")));
    }

    /// Switching tools parks an unresolved id with its launch, so switching back resumes it.
    #[test]
    #[serial_test::serial]
    fn an_unresolved_id_resumes_after_a_switch_to_another_tool_and_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (_guards, id) = preassigned_row(tmp.path(), "aoe.capture", "claude", false);
        let (_, first) = publish_start(&id, true);
        let sid = first.agent_session_id.unwrap();

        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        for (tool, held) in [("codex", None), ("claude", Some(&sid))] {
            let row = storage
                .update(|rows, _| {
                    rows[0].swap_tool(tool);
                    Ok(rows[0].clone())
                })
                .unwrap();
            assert_eq!(row.agent_session_id.as_ref(), held);
            assert!(held.is_some() || row.unresolved_launch.is_none());
            if let Some(launch) = row.unresolved_launch.as_ref() {
                assert!(!launch.capture_current);
                assert_eq!(
                    crate::plugin::host_api::tests::set_capture_as(
                        &crate::plugin::host_api::tests::state(tmp.path()),
                        "aoe.capture",
                        &id,
                        "late-conversation",
                        Some(&launch.launch_id),
                    )
                    .unwrap(),
                    serde_json::json!({ "applied": false, "reason": "stale" })
                );
            }
        }
        let (prepared, mut row) = publish_start(&id, true);
        assert!(prepared.command.unwrap().contains(&sid));
        assert_eq!(row.agent_session_id, Some(sid));

        // Another row took the parked id over: its launch must not describe the next one.
        row.acp_session_id = Some("acp".into());
        row.swap_tool("codex");
        let parked = row.prior_tool_session_ids.get_mut("claude").unwrap();
        parked.agent_session_id = None;
        row.swap_tool("claude");
        assert!(row.unresolved_launch.is_none());
    }

    /// An absence report starts the id fresh only while launches stay unresolved: a resolved one
    /// has a store the report says nothing about.
    #[test]
    #[serial_test::serial]
    fn an_unresolved_absent_id_starts_fresh_only_on_another_unresolved_launch() {
        use crate::plugin::host_api::tests::{report_as, state};
        let tmp = tempfile::tempdir().unwrap();
        let plugin = "acme.capture";
        let (_guards, id) = preassigned_row(tmp.path(), plugin, "capture-helper", false);
        let (_, mut row) = publish_start(&id, true);
        let sid = row.agent_session_id.clone().unwrap();

        for (unresolved, flag) in [(true, "--session-id"), (false, "--resume")] {
            let launch = row.unresolved_launch.unwrap().launch_id;
            assert_eq!(
                report_as(&state(tmp.path()), plugin, &id, &sid, &launch, false).unwrap(),
                serde_json::json!({ "applied": true })
            );
            let (prepared, next) = publish_start(&id, unresolved);
            let command = prepared.command.unwrap();
            assert!(command.contains(&format!("{flag} {sid}")), "{command}");
            assert_eq!(next.unresolved_launch.is_some(), unresolved);
            let excluded = &next.retroactive_capture_excludes;
            assert!(excluded.is_empty(), "the held id is excluded: {excluded:?}");
            assert_eq!(next.active_execution.is_some(), !unresolved);
            assert_eq!(
                next.minted_launch.as_ref().unwrap().launch_id == launch,
                !unresolved
            );
            row = next;
        }
    }

    /// Reinstall `plugin` with `from` replaced by `to` in its manifest.
    fn rewrite_manifest(plugin: &str, (from, to): (&str, &str)) {
        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join(plugin)
            .join("aoe-plugin.toml");
        let manifest = std::fs::read_to_string(path).unwrap();
        assert!(manifest.contains(from), "{manifest}");
        crate::plugin::host_api::tests::install_plugin_manifest(
            plugin,
            &manifest.replace(from, to),
        );
    }

    /// Uninstall `from`, and install the same manifest as `to` if named.
    fn replace_plugin(from: &str, to: Option<&str>) {
        let path = crate::plugin::plugins_dir().unwrap().join(from);
        let manifest = std::fs::read_to_string(path.join("aoe-plugin.toml")).unwrap();
        crate::session::config::update_config(|config| {
            config.plugins.remove(from);
        })
        .unwrap();
        std::fs::remove_dir_all(path).unwrap();
        match to {
            Some(to) => crate::plugin::host_api::tests::install_plugin_manifest(
                to,
                &manifest.replace(from, to),
            ),
            None => drop(crate::plugin::reload_registry()),
        }
    }

    /// Make the fake Apple Container runtime at `root` run the agent on the host.
    fn run_container_agent_on_host(root: &std::path::Path) {
        let shim = root.join("bin/container");
        let script = std::fs::read_to_string(&shim)
            .unwrap()
            .replace("[{", "[{\"status\":\"running\",")
            .replace(
                "\"mounts\":[]",
                "\"mounts\":[],\"labels\":{\"com.agent-of-empires.sandbox-store-generation\":\"2\"}",
            )
            .replace(
                "case \"$last\" in\n",
                "case \"$last\" in\n  *--resume*|*--session-id*) exec sh -c \"$(echo \"$last\" | sed s,/workspace/project,/,)\" ;;\n",
            );
        std::fs::write(&shim, script).unwrap();
    }

    /// The fixture succeeds if AoE mistakenly starts the same ID fresh instead of returning
    /// the failed resume; argv and the durable generation must both show that it never did.
    fn assert_failed_preassigned_resume(
        root: &std::path::Path,
        plugin: &str,
        tool: &str,
        sandboxed: bool,
        restart: bool,
        edit: impl FnOnce(&mut Instance),
    ) -> Instance {
        let (_guards, id) = preassigned_row(root, plugin, tool, sandboxed);
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.auto_resume_on_restart = true;
        })
        .unwrap();
        let log = root.join("launches");
        let _agent = crate::session::test_support::install_login_shell_path_command(
            root,
            tool,
            &format!(
                "#!/bin/sh\ncase \"$*\" in *--resume*|*--session-id*) echo \"$*\" >> '{}' ;; esac\ncase \"$*\" in *--session-id*) exec /bin/sleep 60 ;; esac\nexit 1\n",
                log.display()
            ),
        );
        if sandboxed {
            run_container_agent_on_host(root);
        }
        let (_, mut row) = publish_start(&id, sandboxed);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let prior = storage
            .update(|rows, _| {
                edit(&mut rows[0]);
                Ok(rows[0].clone())
            })
            .unwrap();
        let sid = prior.agent_session_id.as_deref().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
            row.tmux_session().unwrap().name(),
        );
        let outcome = if restart {
            row.restart_with_resume_policy(None, true, ResumeAttemptPolicy::Allow)
        } else {
            row.start_with_resume_fallback(None, true, ResumeAttemptPolicy::Allow)
        };
        assert_eq!(
            outcome.unwrap(),
            StartOutcome::ResumeFailed { sid: sid.into() }
        );
        let failed = storage.load().unwrap().remove(0);
        assert_eq!(failed.status, Status::Error);
        assert_eq!(failed.agent_session_id.as_deref(), Some(sid));
        assert_eq!(failed.resume_probe_failed_sid.as_deref(), Some(sid));
        assert_eq!(failed.minted_launch, prior.minted_launch);
        assert_eq!(failed.resume_binding, prior.resume_binding);
        assert_eq!(failed.unresolved_launch.is_some(), sandboxed);
        assert!(failed.lifecycle_reservation.is_none());

        for policy in [
            ResumeAttemptPolicy::Automatic,
            ResumeAttemptPolicy::Allow,
            ResumeAttemptPolicy::HonorAutoResumeSetting,
            ResumeAttemptPolicy::ExplicitTerminalStart,
        ] {
            let result = if policy == ResumeAttemptPolicy::HonorAutoResumeSetting {
                row.restart_with_resume_policy(None, true, policy)
            } else {
                row.start_with_resume_fallback(None, true, policy)
            };
            let error = result.unwrap_err();
            assert_eq!(
                error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
                ManagedResumeCause::PreviousProbeFailed,
            );
        }
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.conversation_state(), failed.conversation_state());
        assert_eq!(stored.lifecycle_generation, failed.lifecycle_generation);
        assert_eq!(stored.resume_failure(), failed.resume_failure());
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().trim(),
            format!("--resume {sid}")
        );
        assert!(!row.tmux_session().unwrap().exists_live());
        stored
    }

    #[test]
    #[serial_test::serial]
    fn failed_preassigned_resume_never_spawns_again() {
        crate::tmux::test_helpers::require_tmux!();
        for (sandboxed, restart, confirmed) in [
            (false, true, false),
            (false, false, false),
            (true, true, false),
            (false, true, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            assert_failed_preassigned_resume(
                tmp.path(),
                "acme.capture",
                "capture-helper",
                sandboxed,
                restart,
                |row| row.minted_launch.as_mut().unwrap().confirmed = confirmed,
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn failed_preassigned_fork_resume_does_not_refork_the_parent() {
        crate::tmux::test_helpers::require_tmux!();
        let tmp = tempfile::tempdir().unwrap();
        let parent = "11111111-2222-3333-4444-555555555555";
        let failed = assert_failed_preassigned_resume(
            tmp.path(),
            "aoe.capture",
            "claude",
            false,
            true,
            |row| {
                let mut binding = row.agent_session_binding.clone().unwrap();
                binding.session_id = parent.into();
                binding.provenance = ConversationProvenance::Observed;
                row.resume_binding = Some(binding);
            },
        );
        assert_eq!(failed.resume_intent, ResumeIntent::Default);
        assert_eq!(failed.resume_binding.unwrap().session_id, parent);
    }

    /// A declaration may preassign without a worker that reports: its unresolved launch is still
    /// on record, so the next one resumes.
    #[test]
    #[serial_test::serial]
    fn a_workerless_unresolved_id_is_recorded_and_resumes() {
        let tmp = tempfile::tempdir().unwrap();
        let (_guards, id) = preassigned_row(tmp.path(), "aoe.capture", "claude", true);
        rewrite_manifest(
            "aoe.capture",
            (
                "[agent_integrations.session_id]\nmethod = \"claude.session_id\"\n",
                "",
            ),
        );
        let (_, first) = publish_start(&id, true);
        assert_eq!(first.unresolved_launch.unwrap().plugin, "aoe.capture");
        assert!(publish_start(&id, true).0.is_existing);
    }

    /// A `claude` conversation recorded in `store` by the fallback, then a sidecar takeover.
    fn sidecar_takeover(
        root: &std::path::Path,
        store: &std::path::Path,
        sid: &str,
    ) -> (impl Sized, impl Sized, impl Sized, impl Sized, Instance) {
        use crate::session::test_support::{
            install_login_shell_path_command, isolate_app_dir_at, EnvGuard,
        };
        let reload = crate::plugin::ReloadRegistryOnDrop;
        let home = isolate_app_dir_at(root);
        let path = install_login_shell_path_command(root, "claude", "#!/bin/sh\nexit 1\n");
        let env = EnvGuard::set(&[("CLAUDE_CONFIG_DIR", store)]);
        let mut inst = Instance::new("takeover", root.to_str().unwrap());
        inst.tool = "claude".into();
        super::super::test_helpers::seed_claude_transcript(&mut inst, sid);
        inst.agent_session_binding.as_mut().unwrap().provenance = ConversationProvenance::Observed;
        crate::plugin::host_api::tests::install_capture_plugin_at("aoe.capture", "claude", 75);
        (reload, home, path, env, inst)
    }

    /// A takeover with sidecar capture launches a conversation the fallback recorded on its
    /// recorded store, and leaves confirming the id to the plugin although a transcript exists.
    #[test]
    #[serial_test::serial]
    fn a_sidecar_takeover_keeps_the_recorded_store_and_confirms_no_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let [recorded, ambient] = ["recorded", "ambient"].map(|name| {
            let store = tmp.path().join(name);
            std::fs::create_dir(&store).unwrap();
            store.canonicalize().unwrap()
        });
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, inst) = sidecar_takeover(tmp.path(), &recorded, sid);

        for (provenance, configured) in [
            (ConversationProvenance::Observed, &ambient),
            (ConversationProvenance::Preallocated, &recorded),
        ] {
            let _store = crate::session::test_support::EnvGuard::set(&[(
                "CLAUDE_CONFIG_DIR",
                configured.clone(),
            )]);
            let mut inst = inst.clone();
            inst.agent_session_binding.as_mut().unwrap().provenance = provenance.clone();
            let mut prepared = inst
                .prepare_launch_command(inst.conversation_state())
                .unwrap();
            let execution = prepared.execution.as_ref().unwrap();
            assert!(matches!(execution.agent, NativeAgent::Declared(_)));
            assert_eq!(&execution.binding.stores, std::slice::from_ref(&recorded));
            assert!(execution.routing.contains(&(
                "CLAUDE_CONFIG_DIR".into(),
                Some(recorded.to_str().unwrap().into())
            )));
            inst.apply_prepared_launch_state(&mut prepared, None);
            assert_eq!(
                inst.agent_session_binding.as_ref().unwrap().provenance,
                provenance
            );
            assert!(
                super::super::execution::ReservedClaudeConfirmation::for_instance(&inst).is_none()
            );
        }
    }

    /// Core sees that an id the fallback's launch published was never written, so the takeover
    /// starts it fresh and records the mint the plugin's own absence report needs from then on.
    #[test]
    #[serial_test::serial]
    fn a_sidecar_takeover_mints_an_unwritten_fallback_conversation_again() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, mut inst) = sidecar_takeover(tmp.path(), &store, sid);
        std::fs::remove_dir_all(store.join("projects")).unwrap();

        for resumes in [false, true] {
            let mut prepared = inst
                .prepare_launch_command(inst.conversation_state())
                .unwrap();
            assert_eq!(prepared.is_existing, resumes);
            let launch_id = prepared
                .execution
                .as_ref()
                .unwrap()
                .inputs
                .launch_id
                .clone();
            inst.apply_prepared_launch_state(&mut prepared, None);
            assert!(inst.launch_declaration.is_some());
            assert_eq!(
                inst.active_execution
                    .as_ref()
                    .unwrap()
                    .capture_plugin
                    .as_deref(),
                Some("aoe.capture")
            );
            let minted = inst.minted_launch.as_ref().unwrap();
            assert_eq!(minted.session_id, sid);
            assert_eq!(minted.launch_id == launch_id, !resumes);
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_takeover_without_session_write_records_no_capture_plugin() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, mut inst) = sidecar_takeover(tmp.path(), &store, sid);
        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.capture/aoe-plugin.toml");
        let manifest = std::fs::read_to_string(path).unwrap();
        crate::plugin::host_api::tests::install_plugin_manifest(
            "aoe.capture",
            // API 75 refuses this manifest; older ones still load.
            &manifest
                .replace(", \"session.write\"", "")
                .replace("api_version = 75", "api_version = 74"),
        );

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert!(inst.launch_declaration.is_some());
        assert_eq!(inst.active_execution.as_ref().unwrap().capture_plugin, None);
    }

    /// Launches recorded before the takeover's store was routed carry none. An accepted
    /// absence report and an explicit rebind still apply to them.
    #[test]
    #[serial_test::serial]
    fn a_binding_recorded_without_a_store_matches_the_routed_launch() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, mut inst) = sidecar_takeover(tmp.path(), &store, sid);
        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        inst.apply_prepared_launch_state(&mut prepared, None);
        let active = inst.active_execution.as_mut().unwrap();
        active.binding.stores.clear();
        let launch_id = active.launch_id.clone();
        let binding = inst.agent_session_binding.as_mut().unwrap();
        binding.execution.as_mut().unwrap().stores.clear();
        let binding = binding.clone();

        let mut reported = inst.clone();
        reported.unwritten_pin = Some(crate::session::UnwrittenPin {
            session_id: sid.into(),
            launch_id,
        });
        let prepared = reported
            .prepare_launch_command(reported.conversation_state())
            .unwrap();
        assert!(!prepared.is_existing);

        inst.resume_intent = ResumeIntent::Use(sid.into());
        inst.resume_binding = Some(binding);
        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        // The launch records the store, so later observations compare it.
        inst.apply_prepared_launch_state(&mut prepared, None);
        let recorded = inst.agent_session_binding.unwrap().execution.unwrap();
        assert_eq!(recorded.stores, std::slice::from_ref(&store));
    }

    /// A launch-only takeover captures nothing, so core still confirms the reserved id. It cannot
    /// resume either, so an explicit rebind is refused.
    #[test]
    #[serial_test::serial]
    fn a_launch_only_takeover_leaves_the_conversation_to_core() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, mut inst) = sidecar_takeover(tmp.path(), &store, sid);
        crate::plugin::host_api::tests::install_plugin_manifest(
            "aoe.capture",
            "id = \"aoe.capture\"\nname = \"Launch\"\nversion = \"1.0.0\"\napi_version = 75\n\
             [[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude\"\n\
             [agent_integrations.launch]\nmodel_flag = \"--model\"\n",
        );
        inst.agent_session_binding.as_mut().unwrap().provenance =
            ConversationProvenance::Preallocated;

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        assert!(matches!(
            prepared.execution.as_ref().unwrap().agent,
            NativeAgent::Declared(_)
        ));
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert!(inst.launch_declaration.is_some());
        assert_eq!(inst.active_execution.as_ref().unwrap().capture_plugin, None);
        assert_eq!(
            inst.agent_session_binding.as_ref().unwrap().provenance,
            ConversationProvenance::Observed
        );
        assert!(inst.asserted_resume_binding(sid, None).is_err());
        // The poller too: the transcript can appear after the launch.
        inst.agent_session_binding.as_mut().unwrap().provenance =
            ConversationProvenance::Preallocated;
        assert!(super::super::execution::ReservedClaudeConfirmation::for_instance(&inst).is_some());
    }

    /// A takeover that mints no id drops the unwritten one, since no launch of it could resume.
    #[test]
    #[serial_test::serial]
    fn a_sidecar_takeover_without_preassign_drops_an_unwritten_fallback_id() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, mut inst) = sidecar_takeover(tmp.path(), &store, sid);
        std::fs::remove_dir_all(store.join("projects")).unwrap();
        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join("aoe.capture/aoe-plugin.toml");
        let manifest = std::fs::read_to_string(path).unwrap();
        crate::plugin::host_api::tests::install_plugin_manifest(
            "aoe.capture",
            &manifest.replace("preassign = true", "preassign = false"),
        );

        // Another store says nothing about a reserved id recorded in this one.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        {
            let _env =
                crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", elsewhere)]);
            let mut moved = inst.clone();
            moved.agent_session_binding.as_mut().unwrap().provenance =
                ConversationProvenance::Preallocated;
            let prepared = moved
                .prepare_launch_command(moved.conversation_state())
                .unwrap();
            assert!(prepared.is_existing);
        }

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        assert!(!prepared.is_existing);
        assert!(!prepared.command.as_ref().unwrap().contains(sid));
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert!(inst.launch_declaration.is_some());
        assert_eq!(inst.agent_session_id, None);
    }

    #[test]
    #[serial_test::serial]
    fn a_launch_only_takeover_that_gains_capture_starts_an_unwritten_id_fresh() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        let (_reload, _home, _path, _env, mut inst) = sidecar_takeover(tmp.path(), &store, sid);
        std::fs::remove_dir_all(store.join("projects")).unwrap();
        inst.agent_session_binding.as_mut().unwrap().provenance =
            ConversationProvenance::Preallocated;
        crate::plugin::host_api::tests::install_plugin_manifest(
            "aoe.capture",
            "id = \"aoe.capture\"\nname = \"Launch\"\nversion = \"1.0.0\"\napi_version = 75\n\
             [[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude\"\n\
             [agent_integrations.launch]\nmodel_flag = \"--model\"\n",
        );
        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        assert!(!prepared.is_existing);
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert_eq!(inst.active_execution.as_ref().unwrap().capture_plugin, None);
        assert_eq!(inst.agent_session_id.as_deref(), Some(sid));

        crate::plugin::host_api::tests::install_capture_plugin_at("aoe.capture", "claude", 75);
        let prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        assert!(!prepared.is_existing, "no launch ever wrote this id");
    }

    /// A declaration updated to a resume-only flag after an accepted absence report resumes the
    /// id, so a failed launch keeps resume recovery and records no new mint.
    #[test]
    #[serial_test::serial]
    fn a_reported_absent_id_resumes_once_the_declaration_stops_preassigning() {
        use crate::plugin::host_api::tests::{
            install_capture_plugin_at, install_plugin_manifest, report, seed_reserved, state,
        };
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _path = crate::session::test_support::install_login_shell_path_command(
            tmp.path(),
            "capture-helper",
            "#!/bin/sh\nexit 1\n",
        );
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let state = state(tmp.path());
        let id = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        report(&state, &id, "launch-1", false).unwrap();
        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.capture/aoe-plugin.toml");
        let manifest = std::fs::read_to_string(path).unwrap();
        let resume_only = manifest
            .replace("kind = \"flag_pair\"\nexisting", "kind = \"flag\"\nflag")
            .replace("new_session = \"--session-id\"\n", "")
            .replace("preassign = true", "preassign = false");
        install_plugin_manifest("acme.capture", &resume_only);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut inst = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|i| i.id == id)
            .unwrap();
        assert!(inst.unwritten_pin.is_some());

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        let command = prepared.command.clone().unwrap();
        assert!(
            prepared.is_existing && command.contains("--resume minted"),
            "{command}"
        );
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert_eq!(inst.minted_launch.unwrap().launch_id, "launch-1");
    }

    /// A manifest update that moves pane capture to the sandbox stops a host launch from minting,
    /// so the host keeps resuming the reported id.
    #[test]
    #[serial_test::serial]
    fn a_reported_absent_id_keeps_resuming_when_the_host_context_stops_minting() {
        use crate::plugin::host_api::tests::{
            install_capture_plugin_at, install_plugin_manifest, report, seed_reserved, state,
        };
        let tmp = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _home = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _path = crate::session::test_support::install_login_shell_path_command(
            tmp.path(),
            "capture-helper",
            "#!/bin/sh\nexit 1\n",
        );
        install_capture_plugin_at("acme.capture", "capture-helper", 75);
        let state = state(tmp.path());
        let id = seed_reserved(
            tmp.path(),
            "capture-helper",
            crate::session::Status::Stopped,
        );
        report(&state, &id, "launch-1", false).unwrap();
        let path = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.capture/aoe-plugin.toml");
        let sandbox_only = std::fs::read_to_string(path)
            .unwrap()
            .replace("host = \"pane_scoped\"", "host = \"unsupported\"")
            .replace("sandbox = \"unsupported\"", "sandbox = \"pane_scoped\"");
        install_plugin_manifest("acme.capture", &sandbox_only);
        let storage = crate::session::Storage::new_unwatched("default").unwrap();
        let mut inst = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|i| i.id == id)
            .unwrap();

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        let command = prepared.command.clone().unwrap();
        assert!(
            prepared.is_existing && command.contains("--resume minted"),
            "{command}"
        );
        inst.apply_prepared_launch_state(&mut prepared, None);
        assert_eq!(inst.minted_launch.unwrap().launch_id, "launch-1");
    }

    /// A launch replaces the process whose hooks wrote `status`, so that value must not be served
    /// as the new process's, while the Session's other sidecars outlive it.
    #[test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    fn a_relaunch_drops_only_the_previous_processs_hook_status() {
        use crate::session::Status;
        use crate::tmux::test_helpers::{pane_field, tmux_available, TmuxTestSession};
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(root.path());
        let (_base, base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        crate::session::config::update_config(|config| config.systemd.enabled = false).unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        let mut inst = Instance::new("stale status", root.path().to_str().unwrap());
        inst.source_profile = "stale-status".into();
        inst.command = "sleep 60".into();
        crate::session::Storage::new_unwatched(&inst.source_profile)
            .unwrap()
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let name = inst.tmux_session().unwrap().name().to_owned();
        let _pane = TmuxTestSession::from_name(&name);
        _ = inst.start_with_size_opts(None, true).unwrap();

        let dir = base.join(&inst.id);
        for path in ["restart", "start over a dead pane"] {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .unwrap();
            std::fs::write(dir.join("status"), "running").unwrap();
            std::fs::write(dir.join("attention.json"), r#"{"urgent":true}"#).unwrap();
            std::fs::write(dir.join("session_path"), "/store/kept.jsonl").unwrap();
            assert_eq!(
                crate::hooks::read_hook_status(&inst.id),
                Some(Status::Running)
            );

            let pid = pane_field(&name, "#{pane_pid}");
            if path == "restart" {
                inst.restart_with_size_opts(None, true).unwrap();
            } else {
                nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid.parse().unwrap()),
                    nix::sys::signal::Signal::SIGKILL,
                )
                .unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while pane_field(&name, "#{pane_dead}") != "1" {
                    assert!(std::time::Instant::now() < deadline, "pane did not exit");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ = inst.start_with_size_opts(None, true).unwrap();
            }

            assert_ne!(pane_field(&name, "#{pane_pid}"), pid, "{path}");
            assert_eq!(crate::hooks::read_hook_status(&inst.id), None, "{path}");
            assert!(crate::hooks::read_hook_urgent(&inst.id), "{path}");
            assert_eq!(
                crate::hooks::read_hook_session_path(&inst.id).as_deref(),
                Some("/store/kept.jsonl"),
                "{path}"
            );
            std::fs::write(dir.join("status"), "waiting").unwrap();
            assert_eq!(
                crate::hooks::read_hook_status(&inst.id),
                Some(Status::Waiting),
                "{path}: the new process's report"
            );
        }
    }

    const FORK_PARENT: &str = "11111111-2222-4333-8444-555555555555";
    const FORK_CHILD: &str = "22222222-3333-4444-8555-666666666666";

    fn claude_row_in(root: &std::path::Path) -> (Instance, impl Sized) {
        let home = crate::session::test_support::isolate_app_dir_at(root);
        let path = crate::session::test_support::install_login_shell_path_command(
            root,
            "claude",
            "#!/bin/sh\nexit 1\n",
        );
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let mut row =
            super::super::test_helpers::tool_instance("claude", project.to_str().unwrap());
        row.source_profile = "unwritten-fork".into();
        (row, (path, home))
    }

    fn seed_pending_fork(row: &mut Instance) {
        row.resume_binding = row.agent_session_binding.clone();
        row.set_agent_conversation(Some(FORK_CHILD.into()), None, None);
        row.resume_intent = ResumeIntent::Fork {
            from: FORK_PARENT.into(),
        };
        super::super::test_helpers::seed_disk_for_sidecar_test(&row.source_profile, row);
    }

    fn launch_and_reload(row: &mut Instance) -> (String, Instance) {
        let mut prepared = row
            .prepare_launch_command(row.conversation_state())
            .unwrap();
        row.apply_prepared_launch_state(&mut prepared, None);
        let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
        assert_eq!(
            row.persist_session_id_with_storage(&storage, &prepared.expected_conversation),
            SidPersistOutcome::Published
        );
        let saved = storage.load().unwrap().remove(0);
        assert!(row.published_launch_conversation().matches(&saved));
        (prepared.command.unwrap(), saved)
    }

    fn assert_forks_parent(command: &str) {
        let fork = format!("--resume {FORK_PARENT} --fork-session --session-id {FORK_CHILD}");
        assert!(command.contains(&fork), "{command}");
    }

    fn fork_refusals(row: &mut Instance) -> [anyhow::Error; 2] {
        let live_pane = row.preflight_resume_launch().unwrap_err();
        let launch = row.prepare_launch_command(row.conversation_state());
        [live_pane, launch.err().unwrap()]
    }

    #[test]
    #[serial_test::serial]
    fn an_unwritten_claude_fork_forks_again_until_its_child_is_written() {
        use crate::session::instance::test_helpers::{
            seed_claude_transcript, write_reserved_claude_transcript,
        };
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        seed_claude_transcript(&mut row, FORK_PARENT);
        seed_pending_fork(&mut row);
        let (first, mut stopped) = launch_and_reload(&mut row);
        assert_forks_parent(&first);
        let forked = stopped.conversation_state();
        let mut cleared = forked.clone();
        cleared.session_id = Some("after-clear".into());
        let mut rebound = forked.clone();
        rebound.binding.as_mut().unwrap().session_id = "structured".into();
        let mut pi = forked.clone();
        let pi_binding = pi.binding.as_mut().unwrap();
        pi_binding.execution.as_mut().unwrap().agent = "pi".into();
        for (case, state, pending) in [
            ("claude", forked, true),
            ("cleared", cleared, false),
            ("rebound", rebound, false),
            ("pi", pi, false),
        ] {
            assert_eq!(
                state.pending_fork_parent(false).is_some(),
                pending,
                "{case}"
            );
        }

        let (second, mut restarted) = launch_and_reload(&mut stopped);
        assert_forks_parent(&second);

        write_reserved_claude_transcript(&restarted, FORK_CHILD);
        let projects = directory.path().join(".claude/projects");
        let launched_in = std::fs::read_dir(&projects).unwrap().next().unwrap();
        std::fs::rename(launched_in.unwrap().path(), projects.join("after-cd")).unwrap();
        let (resumed, written) = launch_and_reload(&mut restarted);
        assert!(
            resumed.contains(&format!("--resume {FORK_CHILD}")) && !resumed.contains(FORK_PARENT),
            "{resumed}"
        );
        assert_eq!(written.resume_binding, None);
    }

    #[test]
    #[serial_test::serial]
    fn an_unwritten_fork_with_a_missing_parent_is_refused_before_launch() {
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        super::super::test_helpers::seed_claude_transcript(&mut row, FORK_PARENT);
        seed_pending_fork(&mut row);
        let (_, mut stopped) = launch_and_reload(&mut row);
        let projects = directory.path().join(".claude/projects");
        let shared = directory.path().join("shared-projects");
        std::fs::rename(&projects, &shared).unwrap();
        std::os::unix::fs::symlink(&shared, &projects).unwrap();
        stopped.preflight_resume_launch().unwrap();

        let unreadable = shared.join("loop");
        std::os::unix::fs::symlink(&unreadable, &unreadable).unwrap();
        for error in fork_refusals(&mut stopped) {
            let refusal = error.downcast_ref::<ManagedResumeRefused>().unwrap();
            assert_eq!(refusal.0, ManagedResumeCause::ExecutionContextUnattested);
            assert!(format!("{error:#}").contains(FORK_CHILD), "{error:#}");
        }

        std::fs::remove_dir_all(&shared).unwrap();
        for error in fork_refusals(&mut stopped) {
            let refusal = error.downcast_ref::<ManagedResumeRefused>().unwrap();
            assert_eq!(refusal.0, ManagedResumeCause::ForkParentMissing);
            assert!(format!("{error:#}").contains(FORK_PARENT), "{error:#}");
        }
        let storage = crate::session::Storage::new_unwatched(&stopped.source_profile).unwrap();
        for row in [stopped, storage.load().unwrap().remove(0)] {
            assert_eq!(row.resume_binding.unwrap().session_id, FORK_PARENT);
        }
    }

    #[test]
    #[serial_test::serial]
    fn an_unwritten_fork_in_another_project_is_refused_with_a_reason() {
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        super::super::test_helpers::seed_claude_transcript(&mut row, FORK_PARENT);
        seed_pending_fork(&mut row);
        let (_, mut stopped) = launch_and_reload(&mut row);
        let moved = directory.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        stopped.project_path = moved.to_str().unwrap().into();

        for error in fork_refusals(&mut stopped) {
            let refusal = error.downcast_ref::<ManagedResumeRefused>();
            let cause = refusal.map(|refusal| refusal.0);
            assert_eq!(
                cause,
                Some(ManagedResumeCause::ExecutionContextUnattested),
                "{error:#}"
            );
        }
    }

    struct SandboxedFork {
        row: Instance,
        source: ConversationBinding,
        source_transcript: std::path::PathBuf,
        copied_transcript: std::path::PathBuf,
        _transport: crate::session::test_support::EnvGuard,
        _home: crate::session::test_support::AppDirGuard,
        _root: tempfile::TempDir,
    }

    const SOURCE_LINES: &str = "{\"n\":1}\n{\"n\":2}\n";

    /// A pending Claude fork whose parent is recorded in another sandbox's store.
    fn sandboxed_claude_fork() -> SandboxedFork {
        use super::super::test_helpers::*;
        let root = tempfile::tempdir().unwrap();
        let home = crate::session::test_support::isolate_app_dir_at(&root.path().join("app"));
        let project = crate::session::test_support::project_dir(root.path());
        let mut row = tool_instance("claude", &project);
        row.sandbox_info = Some(test_sandbox("claude-fork", Some("/workspace/project")));
        admit_sandbox_fixture(&row);
        let volumes = row.build_container_config_for_test().unwrap().volumes;
        let transport = install_container_transport(root.path(), "claude-fork", &volumes);
        let bin = root.path().join("native-bin");
        std::fs::copy(bin.join("prime-agent"), bin.join("claude")).unwrap();
        let execution = row.resolve_native_execution(None).unwrap().binding;
        let source_store = crate::session::config::container_config::sandbox_store_dir(
            "claude",
            &dirs::home_dir().unwrap().canonicalize().unwrap(),
            None,
            &Instance::new("source", &project).id,
        )
        .unwrap()
        .unwrap();
        let transcript = std::path::Path::new("projects")
            .join(crate::session::capture::encode_claude_project_path(
                "/workspace/project",
            ))
            .join(format!("{FORK_PARENT}.jsonl"));
        let source_transcript = source_store.join(&transcript);
        let copied_transcript = execution.stores[0].join(&transcript);
        let source = ConversationBinding {
            session_id: FORK_PARENT.into(),
            execution: Some(ExecutionBinding {
                stores: vec![source_store],
                ..execution
            }),
            provenance: ConversationProvenance::Observed,
            transcript_path: Some(source_transcript.clone()),
        };
        row.resume_binding = Some(source.clone());
        row.agent_session_id = Some(FORK_CHILD.into());
        row.resume_intent = ResumeIntent::Fork {
            from: FORK_PARENT.into(),
        };
        SandboxedFork {
            row,
            source,
            source_transcript,
            copied_transcript,
            _transport: transport,
            _home: home,
            _root: root,
        }
    }

    fn write_transcript(path: &std::path::Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn a_sandboxed_claude_fork_launches_from_a_copy_in_its_own_store() {
        let mut fork = sandboxed_claude_fork();
        let written = format!("{SOURCE_LINES}{{\"n\":");
        write_transcript(&fork.source_transcript, &written);

        fork.row.preflight_resume_launch().unwrap();
        let prepared = fork
            .row
            .prepare_launch_command(fork.row.conversation_state())
            .unwrap();

        assert_forks_parent(prepared.command.as_deref().unwrap());
        let read = |path| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(&fork.copied_transcript), SOURCE_LINES);
        assert_eq!(read(&fork.source_transcript), written);
        let rebound = prepared.canonical_conversation.unwrap().resume_binding;
        let rebound = rebound.unwrap();
        assert!(fork
            .copied_transcript
            .starts_with(&rebound.execution.as_ref().unwrap().stores[0]));
        assert_eq!(rebound.transcript_path, None);
        assert!(fork.row.retroactive_capture_excludes.contains(&rebound));

        std::fs::remove_dir_all(&fork.source.execution.unwrap().stores[0]).unwrap();
        fork.row.preflight_resume_launch().unwrap();
        let again = fork
            .row
            .prepare_launch_command(fork.row.conversation_state())
            .unwrap();
        assert_forks_parent(again.command.as_deref().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn a_sandboxed_claude_fork_that_cannot_copy_stays_pending() {
        let mut fork = sandboxed_claude_fork();
        fork.row.preflight_resume_launch().unwrap();
        let launch = fork
            .row
            .prepare_launch_command(fork.row.conversation_state());
        let error = format!("{:#}", launch.err().unwrap());
        assert!(
            error.contains("conversation folder no longer exists"),
            "{error}"
        );
        assert!(matches!(fork.row.resume_intent, ResumeIntent::Fork { .. }));
        assert_eq!(fork.row.resume_binding, Some(fork.source.clone()));

        write_transcript(&fork.source_transcript, SOURCE_LINES);
        let mut elsewhere = fork.row.clone();
        let parent = elsewhere.resume_binding.as_mut().unwrap();
        parent.execution.as_mut().unwrap().cwd = "/workspace/other".into();
        assert!(elsewhere.preflight_resume_launch().is_err());
        assert!(elsewhere
            .prepare_launch_command(elsewhere.conversation_state())
            .is_err());
        assert!(!fork.copied_transcript.exists());

        let retried = fork
            .row
            .prepare_launch_command(fork.row.conversation_state())
            .unwrap();
        assert_forks_parent(retried.command.as_deref().unwrap());
    }

    #[test]
    #[serial_test::serial]
    fn an_unwritten_fork_reported_by_a_claude_takeover_forks_again() {
        let directory = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (mut row, _env) = claude_row_in(directory.path());
        crate::plugin::host_api::tests::install_capture_plugin_at("aoe.capture", "claude", 75);
        let parent = row.clone().prepare_launch_command(row.conversation_state());
        let execution = parent.unwrap().execution.unwrap().binding;
        row.agent_session_binding = Some(ConversationBinding {
            session_id: FORK_PARENT.into(),
            execution: Some(execution),
            provenance: ConversationProvenance::Observed,
            transcript_path: None,
        });
        seed_pending_fork(&mut row);
        let (first, mut stopped) = launch_and_reload(&mut row);
        assert_forks_parent(&first);
        assert!(stopped.resume_binding.is_some());
        let unreported = stopped
            .clone()
            .prepare_launch_command(stopped.conversation_state());
        let unreported = unreported.unwrap().command.unwrap();
        assert!(!unreported.contains("--fork-session"), "{unreported}");
        let mut not_captured = stopped.clone();
        not_captured
            .active_execution
            .as_mut()
            .unwrap()
            .capture_plugin = None;
        for error in fork_refusals(&mut not_captured) {
            let refusal = error.downcast_ref::<ManagedResumeRefused>().unwrap();
            assert_eq!(refusal.0, ManagedResumeCause::ForkParentMissing);
        }
        let launch_id = stopped.minted_launch.clone().unwrap().launch_id;
        stopped.unwritten_pin = Some(super::super::UnwrittenPin {
            session_id: FORK_CHILD.into(),
            launch_id,
        });

        let (second, _) = launch_and_reload(&mut stopped);
        assert_forks_parent(&second);
    }

    fn swap_forked_account(
        prepare: impl FnOnce(&mut Instance),
    ) -> (Instance, String, Result<PreparedLaunch>) {
        use crate::session::conversation_carry::{classify, ToolSwap};
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("config.toml"),
            "[session.agent_detect_as]\nother = \"claude\"\n\
             [session.agent_config_dir]\nother = \"~/other-account\"\n",
        )
        .unwrap();
        row.command = "claude".into();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&row.source_profile);
        crate::session::config::profile_config::resolve_config_or_warn(&row.source_profile);
        super::super::test_helpers::seed_claude_transcript(&mut row, FORK_PARENT);
        seed_pending_fork(&mut row);
        let (_, mut stopped) = launch_and_reload(&mut row);
        stopped.agent_session_binding.as_mut().unwrap().provenance =
            ConversationProvenance::Observed;
        prepare(&mut stopped);

        let ToolSwap::KeepConversation(Some(carry)) =
            classify(&stopped, &stopped.source_profile, "other")
        else {
            panic!("the other account has its own store");
        };
        stopped.swap_account_from("other", false);
        carry.run_for(&mut stopped).unwrap();
        let other = directory.path().canonicalize().unwrap();
        let carried = std::fs::read_dir(other.join("other-account/projects"))
            .unwrap()
            .flat_map(|project| std::fs::read_dir(project.unwrap().path()).unwrap())
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(carried.len(), 1, "{carried:?}");
        let carried = carried[0].trim_end_matches(".jsonl").to_owned();
        let launch = stopped
            .clone()
            .prepare_launch_command(stopped.conversation_state());
        (stopped, carried, launch)
    }

    #[test]
    #[serial_test::serial]
    fn an_account_swap_carries_the_conversation_a_fork_continues() {
        use crate::session::instance::test_helpers::write_reserved_claude_transcript;
        let (unwritten, carried, launch) = swap_forked_account(|_| {});
        let launch = launch.unwrap();
        assert_forks_parent(&launch.command.unwrap());
        assert!(launch.execution.unwrap().binding.stores[0].ends_with("other-account"));
        assert_eq!(carried, FORK_PARENT);
        let parent = unwritten.resume_binding.unwrap().execution.unwrap();
        assert!(parent.stores[0].ends_with("other-account"));

        let (_, carried, launch) = swap_forked_account(|row| {
            let parent = row.resume_binding.as_mut().unwrap();
            parent.execution = None;
            parent.provenance = ConversationProvenance::Unknown;
            let config = crate::session::get_app_dir().unwrap().join("config.toml");
            let since_launch = std::fs::read_to_string(&config).unwrap() + "claude = \"~/new\"\n";
            std::fs::write(config, since_launch).unwrap();
        });
        assert_eq!(carried, FORK_PARENT);
        assert_forks_parent(&launch.unwrap().command.unwrap());

        let (written, carried, launch) = swap_forked_account(|row| {
            write_reserved_claude_transcript(row, FORK_CHILD);
            let parent = row.resume_binding.as_ref().unwrap().execution.as_ref();
            let projects = parent.unwrap().stores[0].join("projects");
            for project in std::fs::read_dir(projects).unwrap() {
                let transcript = project.unwrap().path().join(format!("{FORK_PARENT}.jsonl"));
                std::fs::remove_file(transcript).unwrap();
            }
        });
        assert_eq!(carried, FORK_CHILD);
        assert_eq!(written.resume_binding, None);
        let command = launch.unwrap().command.unwrap();
        assert!(
            command.contains(&format!("--resume {FORK_CHILD}")),
            "{command}"
        );

        let structured = "33333333-4444-4555-8666-777777777777";
        let (row, carried, _) = swap_forked_account(|row| {
            write_reserved_claude_transcript(row, structured);
            row.agent_session_binding.as_mut().unwrap().session_id = structured.into();
            row.acp_session_id = Some(structured.into());
        });
        assert_eq!(carried, structured);
        let live = row.agent_session_binding.unwrap().execution.unwrap();
        assert!(live.stores[0].ends_with("other-account"));

        // A child that may exist in an unreadable store stays there, and the launch refuses.
        let (row, _, launch) = swap_forked_account(|row| {
            let child = row.agent_session_binding.as_mut().unwrap();
            child.provenance = ConversationProvenance::Preallocated;
            let execution = child.execution.as_mut().unwrap();
            let locked = execution.stores[0].with_file_name("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::write(locked.join("projects"), "").unwrap();
            execution.stores = vec![locked];
        });
        let child = row.agent_session_binding.unwrap().execution.unwrap();
        assert!(child.stores[0].ends_with("locked"), "{:?}", child.stores);
        assert!(launch.is_err());
    }

    /// Launch `row` for real, with `CLAUDE_CONFIG_DIR` naming `store` if given.
    fn launch_in(row: &mut Instance, store: Option<&std::path::Path>) {
        let _store = store.map(|store| {
            crate::session::test_support::EnvGuard::set(&[(
                "CLAUDE_CONFIG_DIR",
                store.to_path_buf(),
            )])
        });
        let mut prepared = row
            .prepare_launch_command(row.conversation_state())
            .unwrap();
        row.apply_prepared_launch_state(&mut prepared, None);
    }

    /// An isolated tmux server with host hooks approved, or `None` without tmux.
    fn hook_launch_env(root: &std::path::Path) -> Option<impl Sized> {
        if !crate::tmux::test_helpers::tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return None;
        }
        let tmux = crate::session::test_support::EnvGuard::unset(&["TMUX", "TMUX_PANE"])
            .and_set("AOE_TMUX_SOCKET", root.join("tmux.sock"));
        crate::session::config::update_config(|config| config.systemd.enabled = false).unwrap();
        crate::session::config::update_app_state(|state| state.has_acknowledged_agent_hooks = true)
            .unwrap();
        Some(tmux)
    }

    /// One launch in the real order: approval check, preparation, spawn. Returns which of
    /// `stores` got hooks.
    fn hooked_by_launch(
        row: &mut Instance,
        stores: [&std::path::Path; 2],
        after_check: impl FnOnce(&mut Instance),
        after_prepare: impl FnOnce(),
    ) -> [bool; 2] {
        for store in stores {
            crate::session::test_support::remove_fixture_file_if_present(
                store.join("settings.json"),
            );
        }
        let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
        row.reconcile_from_store(&storage).unwrap();
        let generation = row
            .acquire_lifecycle_reservation(
                &storage,
                crate::session::LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
        row.run_agent_launch_hooks(true, &storage, None, Some(generation))
            .unwrap();
        let _locks = row
            .reacquire_launch_locks_after_hooks(&storage, generation, Ok(()))
            .unwrap();
        after_check(row);
        let mut prepared = row
            .prepare_launch_command(row.conversation_state())
            .unwrap();
        prepared.command = Some("exec sleep 60".into());
        let name = row.tmux_session().unwrap().name().to_owned();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        after_prepare();
        _ = row
            .spawn_prepared_launch(None, &storage, prepared)
            .unwrap_or_else(|failure| panic!("{:#}", failure.error));
        row.commit_lifecycle_launch(&storage, generation, false, None)
            .unwrap();
        stores.map(|store| store.join("settings.json").exists())
    }

    /// A Daemon that dies before the commit leaves recovery the id of the launch that runs.
    #[test]
    #[serial_test::serial]
    fn an_uncommitted_launch_already_replaced_the_sandbox_launch_record() {
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        let Some(_tmux) = hook_launch_env(directory.path()) else {
            return;
        };
        let record = |launch: &str| {
            crate::session::test_support::sandbox_launch_record(directory.path(), launch)
        };
        row.sandbox_launch = Some(record("launch-1"));
        super::super::test_helpers::seed_disk_for_sidecar_test(&row.source_profile, &row);
        let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
        row.acquire_lifecycle_reservation(
            &storage,
            crate::session::LifecycleOperation::Launch,
            Some(Status::Starting),
        )
        .unwrap();
        let mut prepared = row
            .prepare_launch_command(row.conversation_state())
            .unwrap();
        prepared.command = Some("exec sleep 60".into());
        prepared.execution = None;
        prepared.sandbox_launch = Some(record("launch-2"));
        let name = row.tmux_session().unwrap().name().to_owned();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        _ = row
            .spawn_prepared_launch(None, &storage, prepared)
            .unwrap_or_else(|failure| panic!("{:#}", failure.error));

        row.recover_native_birth_in(&storage).unwrap();
        let stored = storage.load().unwrap().remove(0);
        assert!(stored.lifecycle_reservation.is_none(), "recovery settled");
        assert_eq!(stored.sandbox_launch, Some(record("launch-2")));
    }

    #[test]
    #[serial_test::serial]
    fn hooks_land_in_the_store_the_prepared_command_opens() {
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        let Some(_tmux) = hook_launch_env(directory.path()) else {
            return;
        };
        let [old, new, redirect] = ["old", "new", "redirect"].map(|name| {
            let store = directory.path().join(name);
            std::fs::create_dir(&store).unwrap();
            store.canonicalize().unwrap()
        });
        launch_in(&mut row, Some(&old));
        let sid = row.agent_session_id.clone().unwrap();
        super::super::test_helpers::write_reserved_claude_transcript(&row, &sid);
        let _store =
            crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", new.clone())]);
        super::super::test_helpers::seed_disk_for_sidecar_test(&row.source_profile, &row);

        // The recorded transcript vanishes after preparation: the command still opens `old`.
        let vanish = || std::fs::remove_dir_all(old.join("projects")).unwrap();
        let hooked = hooked_by_launch(&mut row, [&old, &new], |_| {}, vanish);
        assert_eq!(hooked, [true, false], "[prepared store, other store]");

        // It vanishes between check and preparation, under a redirect the check never compared.
        super::super::test_helpers::write_reserved_claude_transcript(&row, &sid);
        let redirected = |row: &mut Instance| {
            vanish();
            let store = redirect.display().to_string();
            row.pending_host_env = vec![("CLAUDE_CONFIG_DIR".into(), store)];
        };
        let hooked = hooked_by_launch(&mut row, [&redirect, &old], redirected, || {});
        assert_eq!(hooked, [false, false], "[unchecked redirect, old store]");
    }

    #[test]
    #[serial_test::serial]
    fn an_unwritten_fork_restart_hooks_the_store_its_parent_runs_in() {
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        let Some(_tmux) = hook_launch_env(directory.path()) else {
            return;
        };
        let [parent, configured] = ["parent", "configured"].map(|name| {
            let store = directory.path().join(name);
            std::fs::create_dir(&store).unwrap();
            store.canonicalize().unwrap()
        });
        let recorded =
            crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", parent.clone())]);
        super::super::test_helpers::seed_claude_transcript(&mut row, FORK_PARENT);
        seed_pending_fork(&mut row);
        // The first fork launch consumes the intent and never writes its child.
        let (_, mut row) = launch_and_reload(&mut row);
        drop(recorded);
        let _store = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            configured.clone(),
        )]);

        let hooked = hooked_by_launch(&mut row, [&parent, &configured], |_| {}, || {});
        assert_eq!(hooked, [true, false], "[parent store, configured store]");
        assert!(row.identity_publisher_launched);
    }

    #[test]
    #[serial_test::serial]
    fn hooks_reach_a_command_named_store_only_once_the_check_has_seen_it() {
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        let Some(_tmux) = hook_launch_env(directory.path()) else {
            return;
        };
        let _store = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"]);
        let [named, default] = ["named", ".claude"].map(|name| {
            let store = directory.path().join(name);
            std::fs::create_dir_all(&store).unwrap();
            store.canonicalize().unwrap()
        });
        row.command = format!("CLAUDE_CONFIG_DIR={} claude", named.display());
        super::super::test_helpers::seed_disk_for_sidecar_test(&row.source_profile, &row);

        let hooked = hooked_by_launch(&mut row, [&named, &default], |_| {}, || {});
        assert_eq!(hooked, [false, true], "first launch");
        assert!(
            !row.identity_publisher_launched,
            "no publisher in the store it opens"
        );

        // Once the id is recorded as known there, the check compares that store.
        crate::session::Storage::new_unwatched(&row.source_profile)
            .unwrap()
            .update(|rows, _| {
                let binding = rows[0].agent_session_binding.as_mut().unwrap();
                binding.provenance = ConversationProvenance::Observed;
                Ok(())
            })
            .unwrap();
        let hooked = hooked_by_launch(&mut row, [&named, &default], |_| {}, || {});
        assert_eq!(hooked, [true, false], "recorded launch");
        assert!(row.identity_publisher_launched);
    }

    /// Swap a reserved session, launched in `recorded`, to a tool configured with `account`.
    /// Returns `run_for`'s answer if a carry ran, then the next launch's resume flag and store.
    fn swap_reserved(
        recorded: Option<&str>,
        account: Option<&str>,
        state: &str,
    ) -> (Option<bool>, bool, String) {
        use crate::session::conversation_carry::{classify, ToolSwap};
        let directory = tempfile::tempdir().unwrap();
        let (mut row, _env) = claude_row_in(directory.path());
        let mut config = "[session.agent_detect_as]\nother = \"claude\"\n".to_owned();
        if let Some(account) = account {
            config += &format!("[session.agent_config_dir]\nother = \"~/{account}\"\n");
        }
        if state.ends_with("outgoing dir") {
            config += "[session.agent_config_dir]\nclaude = \"~/outgoing\"\n";
        }
        let app = crate::session::get_app_dir().unwrap();
        std::fs::write(app.join("config.toml"), config).unwrap();
        row.command = "claude".into();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(&row.source_profile);
        crate::session::config::profile_config::resolve_config_or_warn(&row.source_profile);
        let recorded = recorded.map(|name| directory.path().join(name));
        if let Some(store) = &recorded {
            std::fs::create_dir(store).unwrap();
        }
        launch_in(&mut row, recorded.as_deref());
        let sid = row.agent_session_id.clone().unwrap();
        let unwritten = ["unwritten", "late", "observed", "link loop"];
        if !unwritten.contains(&state) && !state.ends_with("unreadable") {
            super::super::test_helpers::write_reserved_claude_transcript(&row, &sid);
        }
        // The recorded store's project folder, to seed and read the same file elsewhere.
        let leaf = format!("{sid}.jsonl");
        let folder = crate::session::capture::encode_claude_project_path(&row.project_path);
        let transcript = std::path::Path::new("projects").join(folder).join(leaf);
        // The configured source holds another transcript under the same id.
        if state.contains("stale") {
            let stale = directory.path().join(".claude").join(&transcript);
            std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
            std::fs::write(&stale, "stale").unwrap();
            if state.contains("newer") {
                let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
                let file = std::fs::File::options().write(true).open(stale).unwrap();
                file.set_modified(later).unwrap();
            }
        }
        // Past the carry cap, so the recorded store's copy fails.
        if state.contains("oversize") {
            let path = recorded.as_ref().unwrap().join(&transcript);
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_len(3 << 30).unwrap();
        }
        // Exactly the scan cap, so another segment could lie beyond it.
        if state.starts_with("capped") {
            let projects = recorded.as_ref().unwrap().join("projects");
            for folder in 1..4096 {
                std::fs::create_dir(projects.join(folder.to_string())).unwrap();
            }
        }
        match state {
            "link loop" => {
                let recorded = recorded.as_ref().unwrap();
                std::fs::remove_dir_all(recorded).unwrap();
                std::os::unix::fs::symlink(recorded, recorded).unwrap();
            }
            _ if state.ends_with("unreadable") => {
                std::fs::write(recorded.as_ref().unwrap().join("projects"), "").unwrap();
            }
            "renamed" => {
                let renamed = directory.path().join("renamed");
                std::fs::rename(&row.project_path, &renamed).unwrap();
                row.project_path = renamed.to_str().unwrap().into();
            }
            _ => {}
        }

        // A profile-changing restart whose incoming environment names its own store.
        let _incoming = crate::tmux::status_rules::ProfileRegistryGuard::take("incoming");
        let profile = if state.starts_with("new profile") {
            let path = crate::session::config::profile_config::get_profile_config_path("incoming")
                .unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let store = directory.path().join("incoming-account");
            let environment = format!(
                "environment = [\"CLAUDE_CONFIG_DIR={}\"]\n",
                store.display()
            );
            std::fs::write(path, environment).unwrap();
            crate::session::config::profile_config::resolve_config_or_warn("incoming");
            "incoming".to_owned()
        } else {
            row.source_profile.clone()
        };
        let ToolSwap::KeepConversation(carry) = classify(&row, &profile, "other") else {
            panic!("{state}: the swap parks");
        };
        // What the outgoing pane does between the plan and its retirement.
        match state {
            "late" => super::super::test_helpers::write_reserved_claude_transcript(&row, &sid),
            // Its sidecar names the id before anything is written.
            "observed" => {
                let binding = row.agent_session_binding.as_mut().unwrap();
                binding.provenance = ConversationProvenance::Observed;
            }
            "two stores" => {
                let binding = row.agent_session_binding.as_mut().unwrap();
                binding.provenance = ConversationProvenance::Observed;
                let execution = binding.execution.as_mut().unwrap();
                execution.stores.push(directory.path().join("second"));
            }
            // The destination attests when the swap is planned, not when the carry runs.
            _ if state.starts_with("unattested") => row.command = "codex".into(),
            _ => {}
        }
        row.source_profile = profile;
        row.swap_account_from("other", false);
        let mut refused = false;
        let recorded_binding = row.agent_session_binding.clone();
        let moved = carry.and_then(|mut carry| {
            if state.contains("required") {
                carry.require();
            }
            carry.run_for(&mut row).map_err(|_| refused = true).ok()
        });
        if state == "capped required" {
            let incoming = directory.path().join("other-account").join(&transcript);
            assert!(!incoming.exists(), "{state}: copied from a capped scan");
        }
        if state.starts_with("unattested") {
            row.command = "claude".into();
        }
        if state == "two stores" {
            let kept = row.agent_session_binding == recorded_binding;
            return (moved, kept, "binding".to_owned());
        }
        if refused {
            assert_eq!(row.agent_session_binding, recorded_binding, "{state}");
        }
        let launch = row
            .prepare_launch_command(row.conversation_state())
            .unwrap();
        let store = launch.execution.unwrap().binding.stores.remove(0);
        let landed = state.contains("stale")
            && std::fs::read_to_string(store.join(&transcript)).is_ok_and(|text| text == "stale");
        let mut store = store.file_name().unwrap().to_str().unwrap().to_owned();
        let copy = directory.path().join(".claude").join(&transcript);
        if (state.starts_with("unattested") || state.ends_with("outgoing dir")) && copy.exists() {
            store += " and a copy in .claude";
        }
        if landed {
            store += " holding the configured copy";
        }
        if refused {
            store += " refused";
        }
        (moved, launch.is_existing, store)
    }

    #[test]
    #[serial_test::serial]
    fn a_reserved_conversation_resumes_in_the_store_that_holds_it() {
        use crate::session::instance::test_helpers::write_reserved_claude_transcript;
        let directory = tempfile::tempdir().unwrap();
        // Declared before the isolated home, so it reloads after that is gone.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let (mut row, _env) = claude_row_in(directory.path());
        let [old, new] = ["old", "new"].map(|name| {
            let store = directory.path().join(name);
            std::fs::create_dir(&store).unwrap();
            store.canonicalize().unwrap()
        });
        launch_in(&mut row, Some(&old));
        let _store =
            crate::session::test_support::EnvGuard::set(&[("CLAUDE_CONFIG_DIR", new.clone())]);
        let projects = old.join("projects");
        let claude = crate::agents::get_agent("claude").unwrap();
        let (mut seen, mut expected) = (Vec::new(), Vec::new());
        #[rustfmt::skip]
        let cases = [
            // row state => resumes, stays in the recorded store
            ("unwritten", false, false),
            // A store path that no longer resolves would refuse every start.
            ("link loop", false, false),
            ("written", true, true),
            ("removed plugin", true, true),
            ("captured, found", true, true),
            ("after /cd", true, true),
            ("unreadable", true, true),
            ("captured, unreadable", true, false),
        ];
        for (case, resumes, kept) in cases {
            row.active_execution.as_mut().unwrap().capture_plugin = match case {
                "removed plugin" => Some("gone.capture".into()),
                "captured, found" | "captured, unreadable" => Some("aoe.capture".into()),
                _ => None,
            };
            match case {
                "written" => {
                    write_reserved_claude_transcript(&row, row.agent_session_id.as_deref().unwrap())
                }
                "captured, found" => {
                    crate::plugin::host_api::tests::install_capture_plugin_at(
                        "aoe.capture",
                        "claude",
                        75,
                    );
                }
                "after /cd" => {
                    let launched = std::fs::read_dir(&projects).unwrap().next().unwrap();
                    std::fs::rename(launched.unwrap().path(), projects.join("moved")).unwrap();
                }
                "unreadable" => {
                    std::fs::remove_dir_all(&projects).unwrap();
                    std::fs::write(&projects, "").unwrap();
                }
                "link loop" => {
                    std::fs::remove_dir_all(&old).unwrap();
                    std::os::unix::fs::symlink(&old, &old).unwrap();
                }
                _ => {}
            }
            let prepared = row
                .clone()
                .prepare_launch_command(row.conversation_state())
                .unwrap();
            let store = prepared.execution.unwrap().binding.stores.remove(0);
            seen.push((
                case,
                prepared.is_existing,
                store,
                row.routed_hook_root(claude),
            ));
            if case == "link loop" {
                std::fs::remove_file(&old).unwrap();
                std::fs::create_dir(&old).unwrap();
            }
            let store = if kept { &old } else { &new };
            expected.push((case, resumes, store.clone(), kept.then(|| old.clone())));
        }
        assert_eq!(seen, expected);
    }

    #[test]
    #[serial_test::serial]
    fn a_swapped_reserved_conversation_launches_on_the_new_account() {
        let other = Some("other-account");
        let away = Some("elsewhere");
        #[rustfmt::skip]
        let cases = [
            // recorded store, account dir, row state => moved, resumes, store
            (None, other, "written", Some(true), true, "other-account"),
            (away, other, "stale source", Some(true), true, "other-account"),
            (away, other, "required", Some(true), true, "other-account"),
            (away, other, "stale newer", Some(true), true, "other-account"),
            (away, other, "stale oversize", Some(true), false, "other-account"),
            (away, other, "stale required oversize", None, true, "elsewhere refused"),
            // One shared root, so the carry only exists for the reserved id.
            (away, None, "required oversize", None, true, "elsewhere refused"),
            (other, other, "stale newer", Some(false), true, "other-account"),
            (Some(".claude"), other, "required oversize", None, true, ".claude refused"),
            (away, None, "written", Some(true), true, ".claude"),
            (None, None, "written", Some(false), true, ".claude"),
            (None, None, "new profile", Some(true), true, "incoming-account"),
            (away, None, "new profile", Some(true), true, "incoming-account"),
            (None, other, "renamed", Some(true), true, "other-account"),
            (away, other, "unwritten", Some(false), false, "other-account"),
            (away, other, "unreadable", Some(true), false, "other-account"),
            // Copying nothing is a failed copy too.
            (away, other, "required unreadable", None, true, "elsewhere refused"),
            (away, other, "link loop", Some(false), false, "other-account"),
            (away, other, "capped", Some(true), true, "other-account"),
            (away, other, "capped required", None, true, "elsewhere refused"),
            (away, None, "late", Some(true), true, ".claude"),
            (away, None, "unwritten", Some(false), false, ".claude"),
            (away, None, "observed", Some(true), false, ".claude"),
            // Nothing is copied or repointed without an attested destination or a single source.
            (away, None, "unattested", Some(false), true, "elsewhere"),
            (away, None, "unattested required", None, true, "elsewhere refused"),
            (away, None, "two stores", Some(false), true, "binding"),
            // The planned root comes from the outgoing environment, which nothing attests.
            (Some("outgoing"), None, "new profile, outgoing dir", Some(true), true, "incoming-account"),
        ];
        let seen = cases
            .map(|(recorded, account, state, ..)| (state, swap_reserved(recorded, account, state)));
        let expected = cases.map(|(_, _, state, moved, resumes, store)| {
            (state, (moved, resumes, store.to_owned()))
        });
        assert_eq!(seen, expected);
    }

    /// Legacy OpenCode's `--fork` mints a child no capture path records, so the
    /// launch spends the fork in memory and on disk, and a restart does not
    /// fork the parent again.
    #[test]
    #[serial_test::serial]
    fn an_uncapturable_minting_fork_is_spent_on_launch() {
        use crate::session::instance::test_helpers::{seed_disk_for_sidecar_test, tool_instance};
        const PARENT: &str = "ses_1111111111111111111111111111aaaa";
        let directory = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(directory.path());
        crate::agents::forget_agent_help_for_test();
        let _path = crate::session::test_support::install_login_shell_path_command(
            directory.path(),
            "opencode",
            "#!/bin/sh\n[ \"$1\" = --version ] && echo 1.18.0 && exit 0\necho '  --fork  fork a session'\n",
        );
        let project = directory.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let profile = "uncapturable-fork";
        let config =
            crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let database = directory.path().join("opencode.db");
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TABLE session (id TEXT PRIMARY KEY, workspace_id TEXT, directory TEXT NOT NULL); \
                 INSERT INTO session VALUES ('{PARENT}', NULL, '{}')",
                project.display()
            ))
            .unwrap();
        std::fs::write(
            config,
            format!(
                "environment=[\"OPENCODE_DB={}\"]\n[session]\nopencode_preassign_session_id=false\n",
                database.display()
            ),
        )
        .unwrap();
        let mut inst = tool_instance("opencode", project.to_str().unwrap());
        inst.source_profile = profile.into();
        inst.resume_binding = Some(inst.asserted_resume_binding(PARENT, None).unwrap());
        inst.resume_intent = ResumeIntent::Fork {
            from: PARENT.into(),
        };
        seed_disk_for_sidecar_test(profile, &inst);

        let mut prepared = inst
            .prepare_launch_command(inst.conversation_state())
            .unwrap();
        let command = prepared.command.clone().unwrap();
        assert!(
            command.contains(&format!(r#""--session","{PARENT}","--fork""#)),
            "{command}"
        );
        assert!(prepared.fork_mints_child && !prepared.fork_child_capturable);
        inst.apply_prepared_launch_state(&mut prepared, None);
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        assert_eq!(
            inst.persist_session_id_with_storage(&storage, &prepared.expected_conversation),
            SidPersistOutcome::Published
        );

        let disk = storage.load().unwrap().remove(0);
        for state in [inst.conversation_state(), disk.conversation_state()] {
            assert_eq!(state.intent, ResumeIntent::Default);
            assert!(!state.awaits_fork_child());
            assert_eq!(state.session_id, None);
        }
        let restarted = disk
            .clone()
            .prepare_launch_command(disk.conversation_state())
            .unwrap();
        let command = restarted.command.unwrap();
        assert!(!command.contains(r#""--fork""#), "{command}");
        assert!(!command.contains(PARENT), "{command}");
    }
    #[cfg(unix)]
    use crate::session::instance::test_helpers::frozen_test_helper;

    #[test]
    #[serial_test::serial]
    fn direct_start_refusal_releases_only_its_launch_and_allows_immediate_retry() {
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, wait_for_pane_dead, TmuxTestSession,
        };
        crate::tmux::test_helpers::require_tmux!();
        for superseded in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let _home = crate::session::test_support::isolate_home(root.path());
            let _env = crate::session::test_support::EnvGuard::unset(&[
                "TMUX",
                "TMUX_PANE",
                "AOE_DAEMON_URL",
            ])
            .and_set("AOE_TMUX_SOCKET", root.path().join("tmux.sock"));
            crate::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true
            })
            .unwrap();
            crate::session::config::update_config(|config| {
                config.systemd.enabled = false;
                config.session.smart_rename = false;
                config.session.agent_hooks = false;
            })
            .unwrap();
            let mut instance =
                Instance::new("direct-shared-refusal", root.path().to_str().unwrap());
            instance.source_profile = "direct-shared-refusal".into();
            instance.tool = "bash".into();
            instance.command = "exec /bin/sleep 60".into();
            let storage = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let name = instance.tmux_session().unwrap().name().to_owned();
            let _pane = TmuxTestSession::from_name(&name);
            assert!(crate::tmux::tmux_command()
                .args([
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    &name,
                    "exec /bin/sleep 60"
                ])
                .output()
                .unwrap()
                .status
                .success());
            let corpse = only_pane_id(&name);
            assert!(crate::tmux::tmux_command()
                .args(["set-option", "-t", &name, "remain-on-exit", "on"])
                .output()
                .unwrap()
                .status
                .success());
            assert!(crate::tmux::tmux_command()
                .args(["respawn-pane", "-k", "-t", &corpse, "exit 17"])
                .output()
                .unwrap()
                .status
                .success());
            wait_for_pane_dead(&corpse);
            let split = crate::tmux::tmux_command()
                .args([
                    "split-window",
                    "-d",
                    "-P",
                    "-F",
                    "#{pane_id}",
                    "-t",
                    &corpse,
                    "exec /bin/sleep 60",
                ])
                .output()
                .unwrap();
            assert!(split.status.success());
            let peer = std::str::from_utf8(&split.stdout)
                .unwrap()
                .trim()
                .to_owned();
            crate::tmux::test_helpers::wait_for_pane_command(&peer, "sleep");
            let peer_pid = pane_field(&peer, "#{pane_pid}").parse().unwrap();
            let peer_birth = crate::process::process_birth_identity(peer_pid)
                .unwrap()
                .unwrap();
            let foreign = std::rc::Rc::new(std::cell::Cell::new(None));
            let captured_foreign = foreign.clone();
            let profile = instance.source_profile.clone();
            let _boundary = crate::tmux::utils::owned_probe_test_support::BeforeRemoval::install(
                move |expected| {
                    let raw_pid = pane_field(&expected.identity.pane_id, "#{pane_pid}");
                    let observed_pid = if raw_pid.is_empty() {
                        None
                    } else {
                        Some(raw_pid.parse::<u32>().unwrap())
                    };
                    assert_eq!(
                        expected.identity.pane_pid, observed_pid,
                        "corpse cleanup must preserve its real displayed PID without live handles",
                    );
                },
            );
            let _supersession =
                crate::tmux::utils::owned_probe_test_support::Observer::install(move |output| {
                    if !superseded || captured_foreign.get().is_some() {
                        return;
                    }
                    assert!(
                        output.status.success(),
                        "supersession follows a real owned-pane probe"
                    );
                    let storage = crate::session::Storage::new_unwatched(&profile).unwrap();
                    let generation = storage
                        .update(|rows, _| {
                            let row = &mut rows[0];
                            let generation = row.lifecycle_generation;
                            assert!(row.release_lifecycle_reservation_if_owned(
                                LifecycleOperation::Launch,
                                generation
                            ));
                            Ok(row.try_acquire_lifecycle_reservation(
                                LifecycleOperation::Launch,
                                Instance::LIFECYCLE_RESERVATION_TTL,
                                Timestamp::now(),
                            )?)
                        })
                        .unwrap();
                    captured_foreign.set(Some(generation));
                });
            let refusal = instance.start_with_size_opts(None, true).unwrap_err();
            assert!(refusal.is::<LaunchIndeterminateCause>(), "{refusal:#}");
            assert!(crate::process::process_birth_is_live(peer_pid, &peer_birth).unwrap());
            assert_eq!(pane_field(&corpse, "#{pane_dead}"), "1");
            if superseded {
                let generation = foreign
                    .get()
                    .expect("foreign launch must supersede this call");
                let row = storage.load().unwrap().remove(0);
                assert!(
                    row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                    "a refused old start must not release the foreign launch"
                );
                // The fixture owns this separate peer reservation and releases it before testing retry.
                storage
                    .update(|rows, _| {
                        assert!(rows[0].release_lifecycle_reservation_if_owned(
                            LifecycleOperation::Launch,
                            generation
                        ));
                        Ok(())
                    })
                    .unwrap();
            }
            assert!(crate::tmux::tmux_command()
                .args(["kill-pane", "-t", &peer])
                .output()
                .unwrap()
                .status
                .success());
            let retry = instance.start_with_size_opts(None, true);
            assert!(
                retry.is_ok(),
                "removing the split must permit immediate direct start: {retry:?}"
            );
            assert!(storage.load().unwrap()[0].lifecycle_reservation.is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn direct_start_requires_explicit_rebind_after_failed_resume() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        use crate::session::instance::test_helpers::{seed_claude_transcript, tool_instance};
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, tmux_available, TmuxTestSession,
        };
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(root.path());
        let _env = crate::session::test_support::EnvGuard::unset(&[
            "TMUX",
            "TMUX_PANE",
            "CLAUDE_CONFIG_DIR",
            "AOE_DAEMON_URL",
        ])
        .and_set("AOE_TMUX_SOCKET", root.path().join("tmux.sock"));
        let ready = root.path().join("direct-agent-ready");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in --help|--version) exit 1 ;; esac\nprintf '%s\\n' \"$$\" \"$*\" > {}\nexec /bin/sleep 60\n",
            crate::session::environment::shell_escape(ready.to_str().unwrap())
        );
        let _agent = crate::session::test_support::install_login_shell_path_command(
            root.path(),
            "claude",
            &script,
        );
        crate::session::config::update_config(|config| {
            config.systemd.enabled = false;
            config.session.smart_rename = false;
            config.session.auto_resume_on_restart = true;
        })
        .unwrap();
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        let project = root.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut instance = tool_instance("claude", project.to_str().unwrap());
        instance.source_profile = "direct-failed-resume".into();
        let sid = "11111111-2222-4333-8444-555555555555";
        seed_claude_transcript(&mut instance, sid);
        instance.resume_probe_failed_sid = Some(sid.into());
        instance.omp_capture_generation = Some("outgoing-generation".into());
        instance.extra_args = "--resume unexpected-conversation".into();
        assert!(instance.supports_native_resume());
        let before = instance.conversation_state();
        let generation = instance.lifecycle_generation;
        let store = crate::session::Storage::new_unwatched(&instance.source_profile).unwrap();
        store
            .update(|rows, _| {
                rows.push(instance.clone());
                Ok(())
            })
            .unwrap();
        let name = instance.tmux_session().unwrap().name().to_owned();
        let _pane = TmuxTestSession::from_name(&name);
        assert!(crate::tmux::tmux_command()
            .args([
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                &name,
                "exec /bin/sleep 60",
            ])
            .output()
            .unwrap()
            .status
            .success());
        let pane = only_pane_id(&name);
        assert!(crate::tmux::tmux_command()
            .args(["set-option", "-t", &name, "remain-on-exit", "on",])
            .output()
            .unwrap()
            .status
            .success());
        assert!(crate::tmux::tmux_command()
            .args(["respawn-pane", "-k", "-t", &pane, "exit 17",])
            .output()
            .unwrap()
            .status
            .success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while pane_field(&pane, "#{pane_dead}") != "1" {
            assert!(
                std::time::Instant::now() < deadline,
                "fixture pane did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let pid = pane_field(&pane, "#{pane_pid}");
        let _helper = frozen_test_helper(
            root.path(),
            concat!(
                module_path!(),
                "::direct_start_requires_explicit_rebind_after_failed_resume"
            ),
        );
        let error = instance
            .start_with_size_opts(None, true)
            .expect_err("a prior failed probe must refuse before replacing the dead pane");
        assert_eq!(
            error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
            ManagedResumeCause::PreviousProbeFailed,
            "{error:#}"
        );
        let public_error = error.to_string();
        assert!(!public_error.contains(sid), "{public_error}");
        assert_eq!(only_pane_id(&name), pane);
        assert_eq!(pane_field(&pane, "#{pane_pid}"), pid);
        assert_eq!(pane_field(&pane, "#{pane_dead}"), "1");
        assert!(!ready.exists(), "refusal must not launch the native agent");
        let stored = store.load().unwrap().remove(0);
        assert_eq!(stored.conversation_state(), before);
        assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(sid));
        assert_eq!(
            stored.omp_capture_generation.as_deref(),
            Some("outgoing-generation")
        );
        assert_eq!(stored.lifecycle_generation, generation);
        assert!(stored.lifecycle_reservation.is_none());

        store
            .update(|rows, _| {
                rows[0].extra_args.clear();
                Ok(())
            })
            .unwrap();
        let error = instance
            .start_with_size_opts(None, true)
            .expect_err("restoring configuration does not reassert failed history");
        assert_eq!(
            error.downcast_ref::<ManagedResumeRefused>().unwrap().0,
            ManagedResumeCause::PreviousProbeFailed
        );
        assert_eq!(only_pane_id(&name), pane);
        assert_eq!(pane_field(&pane, "#{pane_pid}"), pid);
        assert!(!ready.exists());
        let asserted = instance.asserted_resume_binding(sid, None).unwrap();
        store
            .update(|rows, _| {
                let row = &mut rows[0];
                row.resume_binding = Some(asserted);
                row.resume_intent = ResumeIntent::Use(sid.into());
                row.resume_probe_failed_sid = None;
                Ok(())
            })
            .unwrap();
        let outcome = instance.start_with_size_opts(None, true).unwrap();
        assert_eq!(outcome, LaunchSidOutcome::Existing { sid: sid.into() });
        let replacement = only_pane_id(&name);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let native_pid = loop {
            if let Ok(value) = std::fs::read_to_string(&ready) {
                let mut lines = value.lines();
                if let (Some(pid), Some(args)) = (lines.next(), lines.next()) {
                    assert!(args.contains(&format!("--resume {sid}")), "{args}");
                    break pid.parse::<u32>().unwrap();
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "direct retry did not start its native agent"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(crate::process::worker::is_pid_alive(native_pid));
        assert_ne!(pane_field(&replacement, "#{pane_pid}"), pid);
        assert_eq!(pane_field(&replacement, "#{pane_dead}"), "0");
        let stored = store.load().unwrap().remove(0);
        assert_eq!(stored.agent_session_id, before.session_id);
        assert_eq!(stored.agent_session_binding, before.binding);
        assert_eq!(stored.resume_intent, instance.resume_intent);
        assert_eq!(stored.resume_binding, instance.resume_binding);
        let active = stored.active_execution.as_ref().unwrap();
        assert!(!active.launch_id.is_empty());
        assert_eq!(active.binding.agent, "claude");
        assert_eq!(stored.active_execution, instance.active_execution);
        assert_eq!(stored.resume_probe_failed_sid, None);
        assert!(stored.lifecycle_reservation.is_none());
        instance.kill_clean_in(&store).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn store_fork_requires_durable_publication_and_preserves_recovery_and_peer_pins() {
        if std::env::var_os("AOE_FROZEN_NATIVE_TEST_CHILD").is_some() {
            crate::process::exec_frozen_environment().unwrap();
            return;
        }
        let Ok(python) = which::which("python3") else {
            crate::test_require::skip_or_fail("python3 not available");
            return;
        };
        if which::which("tmux").is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        use crate::session::instance::test_helpers::{seed_disk_for_sidecar_test, tool_instance};
        const PARENT: &str = "ses_parent00000000000000000000000";
        const CHILD: &str = "ses_child000000000000000000000000";
        const SEED: &str = "ses_seed0000000000000000000000000";
        for (fail_adoption, fail_final, peer_pin) in [
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, false, true),
        ] {
            let logs = crate::session::test_support::LogCapture::start();
            let directory = tempfile::tempdir().unwrap();
            let _home = crate::session::test_support::isolate_home(directory.path());
            let project = directory.path().join("project");
            std::fs::create_dir(&project).unwrap();
            let project = project.canonicalize().unwrap();
            let database = directory.path().join("opencode.db");
            let connection = rusqlite::Connection::open(&database).unwrap();
            connection.execute_batch("CREATE TABLE session_v2(id TEXT PRIMARY KEY, project_id TEXT NOT NULL, workspace_id TEXT, parent_id TEXT, fork_session_id TEXT, fork_boundary TEXT, slug TEXT NOT NULL, directory TEXT NOT NULL, path TEXT, title TEXT, version TEXT NOT NULL, share_url TEXT, metadata TEXT, cost REAL, agent TEXT, model TEXT, time_created INTEGER, time_updated INTEGER)").unwrap();
            connection.execute("INSERT INTO session_v2(id,project_id,directory,slug,version,time_created,time_updated) VALUES (?1,'project',?2,'parent','2.0.24',0,0)", rusqlite::params![PARENT, project.to_str().unwrap()]).unwrap();
            let record = directory.path().join("launch.json");
            let forks = directory.path().join("forks");
            let native = format!(
                r#"#!{}
import json, os, socket, sqlite3, sys
if sys.argv[1:] == ['--help']: print('--auto --session'); sys.exit(0)
if sys.argv[1:] == ['--version']: print('2.0.24+31bdd8e'); sys.exit(0)
if sys.argv[1] == 'serve':
    server = socket.socket()
    server.bind(('127.0.0.1', 0))
    server.listen()
    server.settimeout(15)
    print(f'server listening on http://127.0.0.1:{{server.getsockname()[1]}}', flush=True)
    while True:
        stream, _ = server.accept()
        with stream:
            stream.settimeout(2)
            request = b''
            while b'\r\n\r\n' not in request:
                part = stream.recv(8192)
                if not part: raise RuntimeError("incomplete request headers")
                request += part
            headers, payload = request.split(b'\r\n\r\n', 1)
            length = next((int(line.split(b':', 1)[1]) for line in headers.split(b'\r\n') if line.lower().startswith(b'content-length:')), 0)
            while len(payload) < length:
                part = stream.recv(length - len(payload))
                if not part: raise RuntimeError("incomplete request body")
                payload += part
            if request.startswith(b'POST '):
                with sqlite3.connect(os.environ['OPENCODE_DB']) as db:
                    db.execute("INSERT INTO session_v2(id,project_id,directory,slug,version,time_created,time_updated) SELECT 'ses_child000000000000000000000000',project_id,directory,'child',version,0,0 FROM session_v2 WHERE id='ses_parent00000000000000000000000'")
                with open(os.environ['FORK_COUNT'], 'a') as log: log.write('fork\n')
            body = b'{{"data":{{"id":"ses_child000000000000000000000000"}}}}'
            stream.sendall(b'HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: ' + str(len(body)).encode() + b'\r\n\r\n' + body)
else:
    with open(os.environ['FORK_RECORD'] + '.pid', 'w') as log: log.write(str(os.getpid()))
    with open(os.environ['FORK_RECORD'] + '.births', 'a') as log: log.write(json.dumps(dict(pid=os.getpid(), argv=sys.argv[1:])) + '\n')
    with open(os.environ['FORK_RECORD'] + '.tmp', 'w') as log: json.dump(sys.argv[1:], log)
    os.replace(os.environ['FORK_RECORD'] + '.tmp', os.environ['FORK_RECORD'])
    while True:
        payload = os.read(0, 4096)
        if not payload: break
        with open(os.environ['FORK_RECORD'] + '.input', 'ab') as log: log.write(payload)
"#,
                python.display()
            );
            let _path = crate::session::test_support::install_login_shell_path_command(
                directory.path(),
                "opencode",
                &native,
            );
            let profile = "fork-publication";
            let config =
                crate::session::config::profile_config::get_profile_config_path(profile).unwrap();
            std::fs::create_dir_all(config.parent().unwrap()).unwrap();
            let environment = vec![
                format!("OPENCODE_DB={}", database.display()),
                format!("FORK_RECORD={}", record.display()),
                format!("FORK_COUNT={}", forks.display()),
            ];
            std::fs::write(config, format!("environment={}\n[session]\nagent_hooks=false\nsmart_rename=false\nname_agent_session=false\nopencode_preassign_session_id=false\n", serde_json::to_string(&environment).unwrap())).unwrap();
            let mut instance = tool_instance("opencode", project.to_str().unwrap());
            instance.source_profile = profile.into();
            let parent = instance.asserted_resume_binding(PARENT, None).unwrap();
            instance.set_agent_conversation(Some(SEED.into()), None, None);
            instance.resume_intent = ResumeIntent::Fork {
                from: PARENT.into(),
            };
            instance.resume_binding = Some(parent.clone());
            let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(
                instance.tmux_session().unwrap().name(),
            );
            seed_disk_for_sidecar_test(profile, &instance);
            let _helper = frozen_test_helper(
                directory.path(),
                concat!(module_path!(), "::store_fork_requires_durable_publication_and_preserves_recovery_and_peer_pins"),
            );
            let reached = std::rc::Rc::new(std::cell::Cell::new(false));
            let observed = reached.clone();
            let launch_record = record.clone();
            let physical = std::rc::Rc::new(std::cell::RefCell::new(None));
            let captured = physical.clone();
            let expected_parent = parent.clone();
            let invocations = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let captured_invocations = invocations.clone();
            let observer = test_support::FinalizeObserver::install(
                instance.id.clone(),
                move |instance, phase| {
                    if !matches!(phase, test_support::FinalizePhase::Before) {
                        return;
                    }
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
                    let argv: Vec<String> = loop {
                        if let Ok(bytes) = std::fs::read(&launch_record) {
                            if let Ok(argv) = serde_json::from_slice(&bytes) {
                                break argv;
                            }
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "native child did not launch"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    };
                    assert!(argv.windows(2).any(|pair| pair == ["--session", CHILD]));
                    let (pane, state, _shell) = crate::tmux::utils::observe_pane(
                        instance.tmux_session().unwrap().name(),
                        &crate::tmux::TmuxCommandDeadline::new(),
                    )
                    .unwrap()
                    .expect("the invoked native agent owns a real pane");
                    let census = crate::tmux::tmux_command()
                        .args([
                            "list-panes", "-a", "-F",
                            "#{session_id}|#{session_name}|#{pane_id}|#{pane_pid}|#{pane_dead}|#{session_windows}|#{window_panes}|#{window_linked}|#{pid}",
                        ])
                        .output()
                        .unwrap();
                    assert!(census.status.success(), "{census:?}");
                    let first = captured_invocations.borrow().is_empty();
                    captured_invocations
                        .borrow_mut()
                        .push(String::from_utf8(census.stdout).unwrap());
                    let owned = crate::tmux::utils::probe_owned_pane(
                        instance.tmux_session().unwrap().name(),
                        &pane,
                        &crate::tmux::TmuxCommandDeadline::new(),
                    )
                    .unwrap()
                    .expect("the exact captured native birth must still be owned");
                    assert_eq!(state, crate::tmux::utils::PaneProbe::Alive);
                    assert_eq!(owned.state, crate::tmux::utils::PaneProbe::Alive);
                    assert!(
                        owned.exclusive,
                        "case ({fail_adoption}, {fail_final}, {peer_pin}); all callbacks/census: {:?}",
                        captured_invocations.borrow()
                    );
                    let native_pid =
                        std::fs::read_to_string(launch_record.with_extension("json.pid"))
                            .unwrap()
                            .parse::<u32>()
                            .unwrap();
                    let native_birth = crate::process::process_birth_identity(native_pid)
                        .unwrap()
                        .expect("the ready native child has a kernel birth");
                    if first {
                        *captured.borrow_mut() = Some((
                            pane,
                            native_pid,
                            native_birth,
                            instance.lifecycle_generation,
                        ));
                    }
                    if fail_adoption {
                        assert_eq!(instance.agent_session_id.as_deref(), Some(CHILD));
                        assert!(matches!(instance.resume_intent, ResumeIntent::Fork { .. }));
                        assert_eq!(
                            instance
                                .resume_binding
                                .as_ref()
                                .map(|binding| binding.session_id.as_str()),
                            Some(PARENT)
                        );
                    }
                    observed.set(true);
                    if peer_pin && first {
                        crate::session::storage::Storage::new_unwatched(profile)
                            .unwrap()
                            .update(|rows, _| {
                                let row =
                                    rows.iter_mut().find(|row| row.id == instance.id).unwrap();
                                row.set_agent_conversation(
                                    Some(PARENT.into()),
                                    Some(parent.clone()),
                                    None,
                                );
                                row.resume_intent = ResumeIntent::Use(PARENT.into());
                                row.resume_binding = Some(parent.clone());
                                Ok(())
                            })
                            .unwrap();
                    }
                },
            );
            let faults = super::super::sid_persist::test_support::WriteFailures::install(
                instance.id.clone(),
                fail_adoption,
                fail_final,
            );
            let result = if fail_adoption {
                instance.restart_with_size_opts(None, false).map(|_| ())
            } else {
                instance.start_with_size_opts(None, false).map(|_| ())
            };
            assert!(
                reached.get(),
                "case ({fail_adoption}, {fail_final}, {peer_pin}): {result:?}\n{}",
                logs.contents()
            );
            assert_eq!(result.is_ok(), !fail_final && !peer_pin, "{result:?}");
            let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
            let disk = storage.load().unwrap().remove(0);
            if fail_final || peer_pin {
                if peer_pin {
                    assert_eq!(invocations.borrow().len(), 1, "{:?}", invocations.borrow());
                    let (pane, native_pid, native_birth, generation) =
                        physical.borrow_mut().take().unwrap();
                    let observe = || {
                        crate::tmux::utils::observe_pane(
                            instance.tmux_session().unwrap().name(),
                            &crate::tmux::TmuxCommandDeadline::new(),
                        )
                        .unwrap()
                        .expect("peer pin must retain the original physical target")
                    };
                    let (retained, state, _shell) = observe();
                    assert_eq!(retained, pane);
                    assert_eq!(state, crate::tmux::utils::PaneProbe::Alive);
                    let owned = crate::tmux::utils::probe_owned_pane(
                        instance.tmux_session().unwrap().name(),
                        &pane,
                        &crate::tmux::TmuxCommandDeadline::new(),
                    )
                    .unwrap()
                    .expect("peer pin must retain the same owned native birth");
                    assert!(owned.exclusive);
                    assert!(
                        crate::process::process_birth_is_live(native_pid, &native_birth).unwrap()
                    );
                    assert_eq!(disk.lifecycle_generation, generation);
                    assert_eq!(disk.agent_session_binding.as_ref(), Some(&expected_parent));
                    assert_eq!(disk.resume_binding.as_ref(), Some(&expected_parent));
                    assert!(!record.with_extension("json.input").exists());
                    let births = || {
                        std::fs::read_to_string(record.with_extension("json.births"))
                            .unwrap()
                            .lines()
                            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                            .collect::<Vec<_>>()
                    };
                    let initial_births = births();
                    assert_eq!(initial_births.len(), 1, "{initial_births:?}");
                    assert_eq!(
                        initial_births[0]["pid"].as_u64(),
                        Some(u64::from(native_pid))
                    );
                    let retry = instance.start_with_size_opts(None, false).unwrap_err();
                    assert_eq!(
                        retry.downcast_ref::<LaunchIndeterminateCause>(),
                        Some(&LaunchIndeterminateCause::OwnershipUnproven),
                        "a refused publication must not authorize reuse or another launch"
                    );
                    let after = storage.load().unwrap().remove(0);
                    assert_eq!(after.lifecycle_generation, generation);
                    assert_eq!(after.conversation_state(), disk.conversation_state());
                    assert_eq!(
                        crate::tmux::utils::observe_pane(
                            instance.tmux_session().unwrap().name(),
                            &crate::tmux::TmuxCommandDeadline::new(),
                        )
                        .unwrap()
                        .unwrap()
                        .0,
                        pane
                    );
                    assert!(
                        crate::process::process_birth_is_live(native_pid, &native_birth).unwrap()
                    );
                    assert!(!record.with_extension("json.input").exists());
                    assert_eq!(
                        births(),
                        initial_births,
                        "retry must not invoke another native agent"
                    );
                } else {
                    assert!(
                        !instance.tmux_session().unwrap().exists(),
                        "failed IO publication must clean only its own physical birth: {result:?}"
                    );
                }
                assert_eq!(disk.status, Status::Error);
                if peer_pin {
                    assert_eq!(disk.agent_session_id.as_deref(), Some(PARENT));
                    assert_eq!(disk.resume_intent, ResumeIntent::Use(PARENT.into()));
                } else if fail_adoption {
                    assert_eq!(disk.agent_session_id.as_deref(), Some(SEED));
                    assert_eq!(
                        disk.resume_intent,
                        ResumeIntent::Fork {
                            from: PARENT.into()
                        }
                    );
                } else {
                    assert_eq!(disk.agent_session_id.as_deref(), Some(CHILD));
                    assert_eq!(disk.resume_intent, ResumeIntent::Default);
                    drop(faults);
                    drop(observer);
                    std::fs::remove_file(&record).unwrap();
                    let resumed = instance.start_with_size_opts(None, false).unwrap();
                    assert!(matches!(resumed, LaunchSidOutcome::Existing { sid } if sid == CHILD));
                    assert_eq!(
                        storage.load().unwrap()[0].agent_session_id.as_deref(),
                        Some(CHILD)
                    );
                }
            } else {
                assert_eq!(disk.agent_session_id.as_deref(), Some(CHILD));
                assert_eq!(disk.resume_intent, ResumeIntent::Default);
                assert_eq!(disk.active_execution, instance.active_execution);
            }
            assert_eq!(std::fs::read_to_string(forks).unwrap(), "fork\n");
        }
    }

    /// #4116: every launch funnel rereads the row and refuses an archived or
    /// trashed session, even when the caller holds a stale live copy.
    #[test]
    #[serial_test::serial]
    fn launch_funnels_refuse_archived_and_trashed_sessions() {
        type Launch = fn(&mut Instance) -> Option<StartBlocked>;
        let launches: &[(&str, Launch)] = &[
            ("start", |i| i.start().err()?.downcast_ref().copied()),
            ("restart", |i| {
                i.restart_with_resume_policy(None, false, ResumeAttemptPolicy::Allow)
                    .err()?
                    .downcast_ref()
                    .copied()
            }),
            ("ensure_pane_ready", |i| match i.ensure_pane_ready() {
                Err(EnsureReadyError::Blocked(blocked)) => Some(blocked),
                _ => None,
            }),
        ];
        let shelves: &[(fn(&mut Instance), StartBlocked, &str)] = &[
            (
                Instance::archive,
                StartBlocked::Archived,
                "session is archived; unarchive it first",
            ),
            (
                Instance::trash,
                StartBlocked::Trashed,
                "session is in trash; restore it first",
            ),
        ];
        for (shelve, want, message) in shelves {
            for (label, launch) in launches {
                let temp = tempfile::tempdir().unwrap();
                let _home = crate::session::test_support::isolate_home(temp.path());
                let profile = "start-blocked";
                let mut inst = Instance::new(label, "/tmp/x");
                inst.source_profile = profile.to_string();
                crate::session::instance::test_helpers::seed_disk_for_sidecar_test(profile, &inst);
                crate::session::storage::Storage::new_unwatched(profile)
                    .unwrap()
                    .update(|rows, _| {
                        shelve(&mut rows[0]);
                        Ok(())
                    })
                    .unwrap();

                assert_eq!(launch(&mut inst), Some(*want), "{label}");
                assert_eq!(want.to_string(), *message);
                assert!(!inst.tmux_session().unwrap().exists(), "{label}");
            }
        }
    }

    /// A profile cannot turn the requirement off, and a pane that already runs stays reachable.
    #[test]
    #[serial_test::serial]
    fn sandbox_required_refuses_a_host_launch_but_not_a_running_pane() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let profile = "sandbox-required";
        let mut inst = Instance::new("host", "/tmp");
        inst.source_profile = profile.to_string();
        crate::session::instance::test_helpers::seed_disk_for_sidecar_test(profile, &inst);
        crate::session::update_config(|config| config.sandbox.required = true).unwrap();
        std::fs::write(
            crate::session::get_profile_dir(profile)
                .unwrap()
                .join("config.toml"),
            "[sandbox]\nrequired = false\n",
        )
        .unwrap();
        let start = inst.start().unwrap_err();
        let restart = inst
            .restart_with_resume_policy(None, false, ResumeAttemptPolicy::Allow)
            .unwrap_err();
        for error in [start, restart] {
            let named = error.is::<crate::session::config::SandboxRequired>();
            assert!(named, "{error:#}");
        }
        let pane = inst.tmux_session().unwrap();
        assert!(!pane.exists());

        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(pane.name());
        let created = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", pane.name(), "sleep", "60"])
            .status();
        assert!(created.unwrap().success());
        crate::tmux::refresh_session_cache();
        inst.start().unwrap();
    }

    /// #4118: a row that a peer archived or trashed must not reach the
    /// pre-launch hooks, even when the caller still holds a live in-memory
    /// copy. The hooks start containers and can have side effects, so this
    /// watches the hook actually running rather than only the error code.
    #[test]
    #[serial_test::serial]
    fn start_refuses_a_stored_shelved_row_before_the_pre_launch_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        crate::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .expect("acknowledge the agent hook paths");
        let witness = temp.path().join("before-session-ran");
        crate::session::config::update_config(|global| {
            global.host_hooks.before_session = vec![format!(": > '{}'", witness.display())];
        })
        .expect("install before_session hook");

        let profile = "start-shelved-stored-row";
        let mut inst = Instance::new("start", "/tmp/x");
        inst.source_profile = profile.to_string();
        crate::session::instance::test_helpers::seed_disk_for_sidecar_test(profile, &inst);
        // Only the stored row is shelved: the instance keeps a live copy, which
        // is the state a daemon cache holds when a peer shelves behind it.
        crate::session::storage::Storage::new_unwatched(profile)
            .unwrap()
            .update(|rows, _| {
                crate::session::instance::Instance::archive(&mut rows[0]);
                Ok(())
            })
            .unwrap();

        let blocked = inst
            .start_with_size_opts(None, false)
            .err()
            .and_then(|error| error.downcast_ref::<StartBlocked>().copied());
        assert_eq!(blocked, Some(StartBlocked::Archived));
        assert!(
            !witness.exists(),
            "the pre-launch hook ran for a row already shelved in the store"
        );
    }

    fn instance_with_id(id: &str) -> Instance {
        let mut inst = Instance::new("tampered-id-test", "/tmp");
        inst.id = id.to_string();
        inst
    }

    #[test]
    fn start_with_size_opts_rejects_tampered_instance_id() {
        for poisoned in ["; rm -rf $HOME #", "../etc", ""] {
            let mut instance = instance_with_id(poisoned);
            let result = instance.start_with_size_opts(None, false);
            let err = match result {
                Ok(_) => panic!("must refuse tampered id at launch (id={poisoned:?})"),
                Err(e) => e,
            };
            assert!(
                err.to_string().contains("AOE_INSTANCE_ID"),
                "error must surface validator failure for id={poisoned:?}, got: {err}"
            );
            assert!(
                !instance.tmux_session().map(|s| s.exists()).unwrap_or(false),
                "no tmux session must exist after refusal for id={poisoned:?}"
            );
        }
    }
}
