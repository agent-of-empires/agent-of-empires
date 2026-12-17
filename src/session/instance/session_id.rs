//! Acquiring the agent session id a launch resumes from.

use super::*;
use crate::agents::SessionCaptureBackend;

pub(super) fn read_session_settings(
    path: &Path,
) -> anyhow::Result<Option<serde_json::Map<String, serde_json::Value>>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("settings path has no parent"))?;
    let leaf = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("settings path has no file name"))?;
    let root = crate::session::AnchoredDir::open(parent)?;
    let Some(bytes) = root.read_regular(Path::new(leaf), 64 * 1024)? else {
        anyhow::bail!("settings are not a bounded regular file");
    };
    Ok(serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&bytes).ok())
}

impl Instance {
    /// Explicit intents win; default intent keeps a stored id unless its backend rotated.
    /// Returns the id, resume status and whether the native API created a fresh id.
    #[cfg(test)]
    fn acquire_session_id(
        &mut self,
        execution: Option<&super::execution::NativeExecution>,
        launch_context: &super::execution::AgentLaunchContext<'_>,
    ) -> (Option<String>, bool, bool) {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.acquire_session_id_in(
            CaptureStorage::Profiles(&file_watch),
            execution,
            launch_context,
        )
    }

    fn acquire_session_id_in(
        &mut self,
        stores: CaptureStorage<'_>,
        execution: Option<&super::execution::NativeExecution>,
        launch_context: &super::execution::AgentLaunchContext<'_>,
    ) -> (Option<String>, bool, bool) {
        let backend = execution.map_or_else(
            || self.default_selector_backend(),
            |execution| execution.agent.capture_backend(),
        );
        let preassign = backend == Some(crate::agents::SessionCaptureBackend::OpenCode)
            && execution.map_or_else(
                || self.opencode_preassign_enabled(),
                |execution| execution.opencode_preassign,
            );
        let pin_pi = execution.map_or_else(
            || self.pi_session_id_pinnable(),
            |execution| execution.pi_pinnable,
        );

        let native_created = std::cell::Cell::new(false);
        let result = self.acquire_session_id_with_in(stores, execution, &|path| {
            if pin_pi {
                return Some(crate::session::capture::generate_session_uuid());
            }
            if !preassign {
                return None;
            }
            let snapshot = launch_context.host_command?;
            let mut command = std::process::Command::new(snapshot.get_program());
            command.env_clear().envs(
                snapshot
                    .get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            );
            command.current_dir(snapshot.get_current_dir()?);
            let cwd = execution.map_or(Some(path), |execution| execution.inputs.cwd.to_str())?;
            let sid = crate::session::capture::preassign_opencode_session_id(
                cwd,
                command,
                launch_context.generation(),
            );
            native_created.set(sid.is_some());
            sid
        });
        if native_created.get() {
            if let (Some(execution), Some(sid)) = (execution, result.0.as_ref()) {
                self.set_agent_conversation(
                    Some(sid.clone()),
                    Some(ConversationBinding {
                        session_id: sid.clone(),
                        execution: Some(execution.binding.clone()),
                        provenance: ConversationProvenance::Observed,
                        transcript_path: None,
                    }),
                    None,
                );
            }
        }
        (result.0, result.1, native_created.get())
    }

    /// Session-id acquisition with the pre-mint step injected as a seam, so
    /// tests can drive the fresh-launch arms without a real opencode binary,
    /// network, or installed pi. Production wraps this with the live preassign
    /// helper and the Pi pin.
    #[cfg(test)]
    pub(super) fn acquire_session_id_with(
        &mut self,
        execution: Option<&super::execution::NativeExecution>,
        mint_fresh_id: &dyn Fn(&str) -> Option<String>,
    ) -> (Option<String>, bool) {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.acquire_session_id_with_in(
            CaptureStorage::Profiles(&file_watch),
            execution,
            mint_fresh_id,
        )
    }

    fn acquire_session_id_with_in(
        &mut self,
        stores: CaptureStorage<'_>,
        execution: Option<&super::execution::NativeExecution>,
        mint_fresh_id: &dyn Fn(&str) -> Option<String>,
    ) -> (Option<String>, bool) {
        let backend = execution.map_or_else(
            || self.default_selector_backend(),
            |execution| execution.agent.capture_backend(),
        );
        match self.resume_intent.clone() {
            ResumeIntent::Use(sid) => {
                let path = (self.agent_session_id.as_ref() == Some(&sid))
                    .then(|| self.pi_session_path.clone())
                    .flatten();
                self.set_agent_conversation(Some(sid.clone()), self.resume_binding.clone(), path);
                return (Some(sid), true);
            }
            ResumeIntent::Cleared => {
                self.set_agent_conversation(None, None, None);
                self.resume_probe_failed_sid = None;
                let session_id = self.fresh_launch_session_id(backend, execution, mint_fresh_id);
                self.set_agent_conversation(session_id.clone(), None, None);
                return (session_id, false);
            }
            ResumeIntent::Fork { .. } => {
                // The child id was pre-generated and stored in
                // agent_session_id at creation. acquire returns it as the
                // session this instance owns; the actual fork flags
                // (--resume <parent> --fork-session --session-id <child>) are
                // emitted by apply_session_flags, which reads the parent off
                // the Fork intent. Report `false` (not an in-place resume): a
                // fork starts a new session.
                return (self.agent_session_id.clone(), false);
            }
            ResumeIntent::Default => {}
        }

        match self.prime_root_publication(false) {
            Some(PrimeRootPublication::Ready(id))
                if !self.is_capture_excluded(
                    &id,
                    self.active_execution.as_ref().map(|active| &active.binding),
                ) =>
            {
                let binding = self
                    .prime_root_observation(id.clone())
                    .conversation_binding();
                self.set_agent_conversation(Some(id.clone()), binding, None);
                return (Some(id), true);
            }
            Some(PrimeRootPublication::Pending(id))
                if !self.is_capture_excluded(
                    &id,
                    self.active_execution.as_ref().map(|active| &active.binding),
                ) =>
            {
                self.set_agent_conversation(None, None, None);
                self.resume_probe_failed_sid = None;
                return (None, false);
            }
            _ => {}
        }

        if let Some(stored) = self.agent_session_id.clone() {
            let stored = match self.capture_freshest_conversation_in(stores) {
                Some(observation) => {
                    tracing::info!(target: "session.store", stale = %stored, fresh = %observation.sid, tool = %self.tool,
                        "Replacing stored conversation with fresher live observation");
                    self.apply_conversation_observation(&observation);
                    observation.sid
                }
                None => stored,
            };
            // An unwritten Claude pin can be created under the same ID. Uncertain reads preserve resume;
            // a container's store counts only when it is a host directory.
            let absent = backend == Some(crate::agents::SessionCaptureBackend::Claude)
                && execution.map_or_else(
                    || !self.is_sandboxed(),
                    |execution| {
                        execution.inputs.container.is_none()
                            || execution.binding.filesystem == "host"
                    },
                )
                && !self.agent_session_binding.as_ref().is_some_and(|binding| {
                    binding.session_id == stored
                        && binding.is_known()
                        && execution.is_some_and(|execution| {
                            binding.execution.as_ref().is_some_and(|bound| {
                                bound.agent == execution.binding.agent
                                    && !Self::execution_identity_matches(bound, &execution.binding)
                            })
                        })
                })
                && match execution {
                    Some(execution) => execution.binding.stores.first().is_some_and(|root| {
                        if execution.inputs.container.is_some() {
                            execution.inputs.cwd.to_str().is_some_and(|cwd| {
                                crate::session::capture::claude_transcript_confirmed_absent_in(
                                    root, cwd, &stored,
                                )
                            })
                        } else {
                            crate::session::capture::claude_host_transcript_confirmed_absent(
                                execution.inputs.cwd.to_str().unwrap_or(&self.project_path),
                                &stored,
                                &[],
                                Some(root),
                            )
                        }
                    }),
                    None => crate::session::capture::claude_host_transcript_confirmed_absent(
                        &self.project_path,
                        &stored,
                        &self.resolved_host_environment(),
                        self.declared_agent_config_dir_for(&self.tool).as_deref(),
                    ),
                };
            if absent {
                tracing::info!(
                    target: "session.store",
                    sid = %stored,
                    "stored Claude sid has no transcript on disk; launching fresh \
                     with --session-id instead of --resume to avoid a certain \
                     resume failure"
                );
                return (Some(stored), false);
            }
            return (Some(stored), true);
        }

        let tmux_exists = self.tmux_session().is_ok_and(|s| s.exists());
        if tmux_exists {
            if let Some(observation) = self.try_retroactive_capture_in(stores).ok().flatten() {
                tracing::info!(target: "session.store",
                    "Retroactive capture found session ID for {}: {}",
                    self.tool,
                    observation.sid
                );
                self.apply_conversation_observation(&observation);
                return (self.agent_session_id.clone(), true);
            }
        }

        let session_id = self.fresh_launch_session_id(backend, execution, mint_fresh_id);
        if let Some(ref id) = session_id {
            tracing::debug!(target: "session.store", "Session ID for {}: {}", self.tool, id);
            self.set_agent_conversation(session_id.clone(), None, None);
        }

        (session_id, false)
    }

    /// Preassign with known execution identity; otherwise capture the agent's publication.
    fn fresh_launch_session_id(
        &self,
        backend: Option<crate::agents::SessionCaptureBackend>,
        execution: Option<&super::execution::NativeExecution>,
        mint_fresh_id: &dyn Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let backend = backend?;
        if execution.is_none() && self.resolved_agent().is_none() {
            return None;
        }
        match backend {
            crate::agents::SessionCaptureBackend::Claude => Some(generate_session_uuid()),
            crate::agents::SessionCaptureBackend::OpenCode
            | crate::agents::SessionCaptureBackend::Pi => mint_fresh_id(&self.project_path),
            _ => None,
        }
    }

    /// Preassignment requires a directly mirrorable host OpenCode launch.
    fn opencode_preassign_enabled(&self) -> bool {
        if self.is_sandboxed()
            || !crate::session::config::profile_config::resolve_config_or_warn(
                &self.effective_profile(),
            )
            .session
            .opencode_preassign_session_id
        {
            return false;
        }
        self.opencode_launch_mirrorable_by_ambient_serve()
    }

    /// Whether the ephemeral `opencode serve` used for preassignment runs the
    /// same binary as the real launch. The caller passes the resolved launch
    /// environment to both processes so their data-store routing also matches.
    fn opencode_launch_mirrorable_by_ambient_serve(&self) -> bool {
        self.resolved_agent().is_some_and(|agent| {
            agent.name == "opencode" && self.launch_invokes_resolved_agent_directly(agent)
        })
    }

    /// Attest the store-minted child after the server is reaped, before adoption.
    pub(super) fn fork_session_in_store(
        &mut self,
        execution: Option<&super::execution::NativeExecution>,
        parent_id: &str,
        expected: &mut ConversationState,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.opencode_store_fork_available(execution),
            "a fork through the agent's store needs a host launch of opencode itself"
        );
        let execution =
            execution.context("OpenCode store fork requires a prepared native execution")?;
        anyhow::ensure!(
            execution.opencode_schema.is_some(),
            "OpenCode store fork requires a prepared active schema"
        );
        let command = execution.host_command();
        let cwd = execution
            .inputs
            .cwd
            .to_str()
            .context("fork working directory is not UTF-8")?;

        let child = crate::session::capture::fork_opencode_session_id(cwd, command, parent_id)
            .context("could not fork the conversation in the OpenCode store")?;
        anyhow::ensure!(
            child != parent_id,
            "OpenCode fork returned its parent instead of a child"
        );
        execution
            .validate_opencode_session_target(&child)
            .context("the returned OpenCode fork child is not valid in the pinned store")?;
        self.set_agent_conversation(
            Some(child.clone()),
            Some(crate::session::ConversationBinding {
                session_id: child,
                execution: Some(execution.binding.clone()),
                provenance: crate::session::ConversationProvenance::Observed,
                transcript_path: None,
            }),
            None,
        );
        // Keep Fork as the in-memory validation target until launch finalization.
        if let SidPersistOutcome::Skip =
            self.persist_fork_adoption(&self.effective_profile(), expected)
        {
            tracing::warn!(target: "session.store", instance = %self.id,
                "the adopted fork child could not be written to the durable row; \
                 a retry before the launch publishes may fork the conversation again");
        }
        Ok(())
    }

    /// Only an observed child of a different pending Fork target can be reused.
    pub(super) fn stored_fork_child(&self) -> Option<&str> {
        let binding = self.agent_session_binding.as_ref()?;
        (binding.provenance == crate::session::ConversationProvenance::Observed
            && Some(binding.session_id.as_str()) == self.agent_session_id.as_deref()
            && matches!(&self.resume_intent, ResumeIntent::Fork { .. })
            && self
                .resume_binding
                .as_ref()
                .is_some_and(|parent| parent.session_id != binding.session_id))
        .then_some(binding.session_id.as_str())
    }
    /// A store fork runs `opencode serve` against the launch's own store, so it
    /// needs a host launch that invokes the resolved binary directly and shares
    /// no container store with it. "Directly" is the launch's own command
    /// against the resolved binary: a wrapper would have the fork spawn
    /// something other than the agent it forks. It is not a question about
    /// AoE's own `PATH`, which the server does not inherit.
    fn opencode_store_fork_available(
        &self,
        execution: Option<&super::execution::NativeExecution>,
    ) -> bool {
        match execution {
            Some(execution) => {
                execution.binding.agent == "opencode"
                    && execution.inputs.container.is_none()
                    && execution
                        .agent
                        .builtin()
                        .is_some_and(|agent| self.launch_invokes_resolved_agent_directly(agent))
            }
            None => false,
        }
    }

    /// Best-effort backfill of a missing `agent_session_id` during a read-only
    /// CLI command.
    ///
    /// Eligibility requires default intent, an active live pane, no competing
    /// id-less session for the same tool and cwd, and lifecycle ownership. The
    /// declared capture context remains authoritative: pane-scoped sources may
    /// publish their own id, while managed stores still require the in-memory
    /// launch floor and exclusive lease. A miss or CAS race is a silent no-op.
    fn needs_session_id_backfill(&self) -> bool {
        self.agent_session_id.is_none()
            && self.resume_intent.is_default()
            && !matches!(self.status, Status::Deleting | Status::Creating)
            && self.effective_bucket() == SessionBucket::Active
    }

    fn self_heal_row_is_eligible(&self, contended: &HashSet<(String, String)>) -> bool {
        self.needs_session_id_backfill() && !contended.contains(&self.contended_capture_key())
    }

    /// Best-effort backfill under a Capture lifecycle reservation.
    pub(crate) fn self_heal_session_id(
        &mut self,
        profile: &str,
        contended: &HashSet<(String, String)>,
    ) {
        if !self.self_heal_row_is_eligible(contended) {
            return;
        }
        if !self.tmux_alive_cached() {
            return;
        }
        let file_watch = self.resolve_file_watch();
        let ownership: Result<_> = (|| {
            let storage = crate::session::storage::Storage::new(profile, file_watch.clone())?;
            let lifecycle_lock = storage.acquire_instance_lifecycle_lock(&self.id)?;
            let generation = storage.update(|instances, _groups| {
                let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id)
                else {
                    anyhow::bail!("session disappeared before capture");
                };
                if stored.agent_session_id.is_some()
                    || !stored.resume_intent.is_default()
                    || matches!(stored.status, Status::Deleting | Status::Creating)
                    || stored.effective_bucket() != SessionBucket::Active
                {
                    anyhow::bail!("session is no longer eligible for capture");
                }
                stored
                    .try_acquire_lifecycle_reservation(
                        LifecycleOperation::Capture,
                        Self::LIFECYCLE_RESERVATION_TTL,
                        Timestamp::now(),
                    )
                    .map_err(|error| anyhow::anyhow!("capture blocked: {error}"))
            })?;
            Ok((storage, lifecycle_lock, generation))
        })();
        let Ok((storage, _lifecycle_lock, generation)) = ownership else {
            return;
        };
        let expected = self.conversation_state();
        let captured = self
            .try_retroactive_capture_in(CaptureStorage::Profiles(&file_watch))
            .ok()
            .flatten();
        let commit = captured.as_ref().and_then(|captured| {
            (self.resume_probe_failed_sid.as_deref() != Some(captured.sid.as_str())).then(|| {
                persist_session_to_storage(profile, &self.id, captured, &expected, &file_watch)
            })
        });
        let released = storage.update(|instances, _groups| {
            let Some(stored) = instances.iter_mut().find(|instance| instance.id == self.id) else {
                return Ok(None);
            };
            Ok(stored
                .release_lifecycle_reservation_if_owned(LifecycleOperation::Capture, generation)
                .then_some(stored.capture_span))
        });
        let Ok(Some(capture_span)) = released else {
            tracing::warn!(
                target: "session.sync",
                instance = %self.id,
                "self-heal capture lost its lifecycle reservation before release",
            );
            return;
        };
        self.lifecycle_generation = generation;
        self.capture_span = capture_span;
        self.lifecycle_reservation = None;
        if let Some(commit) = commit.filter(|commit| commit.outcome == SidWrite::Applied) {
            if let Some(observation) = captured {
                self.apply_conversation_observation(&observation);
            }
            self.resume_probe_failed_sid = commit.failed_sid;
            tracing::info!(
                target: "session.store",
                instance = %self.id,
                tool = %self.tool,
                "backfilled agent_session_id from a native publication",
            );
        }
    }

    pub(crate) fn finished_execution_identity_is_due(
        &self,
        live: &crate::tmux::LiveSessionSnapshot,
        now: std::time::Instant,
    ) -> bool {
        self.needs_session_id_backfill()
            && self.capture_poller.repair().due(now)
            && !self.has_live_agent_pane_in(live)
    }

    pub(crate) fn repair_finished_execution_identity(
        &mut self,
        live: &crate::tmux::LiveSessionSnapshot,
        contended: &HashSet<(String, String)>,
        now: std::time::Instant,
    ) -> bool {
        if !self.finished_execution_identity_is_due(live, now)
            || !self.self_heal_row_is_eligible(contended)
            || !self.tmux_alive_cached()
        {
            return false;
        }
        // A missing publication must not acquire and persist a Capture reservation.
        let file_watch = crate::file_watch::FileWatchService::noop();
        if self
            .try_retroactive_capture_in(CaptureStorage::Profiles(&file_watch))
            .ok()
            .flatten()
            .is_some_and(|observation| {
                observation.execution.as_ref() == self.active_execution.as_ref()
                    && self.resume_probe_failed_sid.as_deref() != Some(observation.sid.as_str())
            })
        {
            let profile = self.effective_profile();
            self.self_heal_session_id(&profile, contended);
        }
        // Only a released, applied CAS fills the previously missing id.
        if self.agent_session_id.is_some() {
            self.capture_poller.reset_repair();
            true
        } else {
            self.capture_poller.reprobe(std::time::Instant::now());
            false
        }
    }

    /// A newly observed native conversation attributed to this execution.
    #[cfg(test)]
    pub(crate) fn capture_freshest_conversation(
        &self,
    ) -> Option<crate::session::poller::SessionIdObservation> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.capture_freshest_conversation_in(CaptureStorage::Profiles(&file_watch))
    }

    pub(crate) fn capture_freshest_conversation_in(
        &self,
        stores: CaptureStorage<'_>,
    ) -> Option<crate::session::poller::SessionIdObservation> {
        if self.is_sandboxed()
            && !crate::migrations::v033_isolate_sandbox_content::instance_ready(self).ok()?
        {
            return None;
        }
        let observation = match self.source_capture_backend()? {
            _ if self.capture_reads_hook_sidecar() => super::execution::hook_session_observation(
                &self.id,
                self.active_execution.as_ref(),
                self.sandbox_launch.as_ref(),
                None,
            )?,
            SessionCaptureBackend::Pi => self.pi_published_conversation(false)?,
            SessionCaptureBackend::PrimeAgent => self.prime_published_conversation()?,
            // Claude and the sidecar backend read the sidecar in every context,
            // so the guarded arm above already answers for them.
            _ => self.try_retroactive_capture_in(stores).ok()??,
        };
        if self.is_capture_excluded(&observation.sid, observation.source()) {
            return None;
        }
        if self.agent_session_id.as_ref() == Some(&observation.sid)
            && self.agent_session_binding == observation.conversation_binding()
            && self.pi_session_path == observation.pi_session_path
        {
            return None;
        }
        Some(observation)
    }

    /// Whether to emit the `existing` arm of [`crate::agents::ResumeStrategy`].
    ///
    /// It tracks `is_existing` except for Pi on a pinnable binary, where the
    /// pinning arm serves both: pi writes its session file on the first
    /// message, so a pane pinned and never prompted holds an id `--session`
    /// exits 1 on, and `--session-id` recreates it.
    pub(super) fn resume_flag_arm_is_existing(
        &self,
        execution: Option<&super::execution::NativeExecution>,
        is_existing: bool,
        pi_pinnable: bool,
        session_id: Option<&str>,
        explicitly_pinned: bool,
    ) -> bool {
        let takes_pinning_arm = execution.map_or_else(
            || self.resolved_capture_backend() == Some(SessionCaptureBackend::Pi),
            |execution| execution.binding.agent == "pi",
        ) && pi_pinnable
            && !explicitly_pinned
            && session_id.is_some_and(|sid| uuid::Uuid::parse_str(sid).is_ok());
        is_existing && !takes_pinning_arm
    }

    /// Why this row can never resume, decided from the agent registry and the
    /// launch shape alone. Reports what `apply_session_flags` below actually
    /// refuses, so the availability the API and TUI render cannot drift from
    /// the launch line.
    fn terminal_resume_static_unavailable(&self) -> Option<ResumeStaticUnavailable> {
        let mut resolved = None;
        self.terminal_resume_static_unavailable_with(|| {
            resolved.insert(resume_profile_config(&self.source_profile))
        })
    }

    /// `profile_config` runs only past the declared-agent check, which needs no config.
    fn terminal_resume_static_unavailable_with<'a>(
        &self,
        profile_config: impl FnOnce() -> &'a ResumeProfileConfig,
    ) -> Option<ResumeStaticUnavailable> {
        if let Some(declared) = self.declared_agent() {
            return declared
                .with_definition(|agent| {
                    if agent.session_support.is_none() {
                        Some(ResumeStaticUnavailable::Agent)
                    } else if !self.launch_invokes_resolved_agent_directly(agent)
                        || self.managed_user_argv(agent).is_err()
                    {
                        Some(ResumeStaticUnavailable::Command)
                    } else {
                        None
                    }
                })
                .unwrap_or(Some(ResumeStaticUnavailable::Agent));
        }
        let resolved = profile_config();
        let config = &resolved.config.session;
        let native = resolved
            .resolved
            .then(|| Self::execution_agent_for(&self.tool, &self.get_tool_command(), config).ok())
            .flatten();
        let Some(agent) = native
            .or_else(|| self.legacy_default_selector_agent_in(config))
            .filter(|agent| agent.session_support.is_some())
        else {
            return Some(ResumeStaticUnavailable::Agent);
        };
        if !self.launch_carries_selector(native, agent)
            && !self.can_attempt_default_resume(agent)
            && self.legacy_default_selector_agent_in(config).is_none()
        {
            return Some(ResumeStaticUnavailable::Command);
        }
        // Copilot publishes no identity, so only an explicit pin names a sandbox conversation.
        if agent.name == "copilot"
            && self.is_sandboxed()
            && !matches!(self.resume_intent, ResumeIntent::Use(_))
        {
            return Some(ResumeStaticUnavailable::Sandbox);
        }
        None
    }

    fn terminal_resume_explicit_target_invalid(&self) -> bool {
        matches!(
            &self.resume_intent,
            ResumeIntent::Use(target) if !is_valid_session_id(target)
        )
    }

    #[cfg(test)]
    pub(crate) fn terminal_context_resume_cached(&self) -> TerminalContextResume {
        let mut resolved = None;
        self.terminal_context_resume_cached_with(|| {
            resolved.insert(resume_profile_config(&self.source_profile))
        })
    }

    /// The cached terminal resume answer, with the profile config resolved by the caller so a
    /// projection resolves once per profile.
    pub(crate) fn terminal_context_resume_cached_with<'a>(
        &self,
        profile_config: impl FnOnce() -> &'a ResumeProfileConfig,
    ) -> TerminalContextResume {
        self.terminal_context_resume_with_runtime_source(profile_config, || {
            self.tmux_session()
                .map(|session| crate::tmux::cached_session_existence(session.name()))
                .unwrap_or(crate::tmux::SessionExistence::Unknown)
        })
    }

    fn terminal_context_resume_with_runtime_source<'a>(
        &self,
        profile_config: impl FnOnce() -> &'a ResumeProfileConfig,
        runtime_source: impl FnOnce() -> crate::tmux::SessionExistence,
    ) -> TerminalContextResume {
        if let Some(unavailable) = self.terminal_resume_static_unavailable_with(profile_config) {
            return match unavailable {
                ResumeStaticUnavailable::Agent => TerminalContextResume::AgentUnsupported,
                ResumeStaticUnavailable::Sandbox => TerminalContextResume::SandboxUnsupported,
                ResumeStaticUnavailable::Command => TerminalContextResume::CommandUnsupported,
            };
        }
        match &self.resume_intent {
            ResumeIntent::Cleared => TerminalContextResume::ForcedFresh,
            ResumeIntent::Fork { .. } => TerminalContextResume::ForkPending,
            ResumeIntent::Use(_) => {
                if self.terminal_resume_explicit_target_invalid() {
                    TerminalContextResume::InvalidTarget
                } else {
                    TerminalContextResume::Available
                }
            }
            ResumeIntent::Default => {
                if self.agent_session_id.is_some()
                    && self.agent_session_id == self.resume_probe_failed_sid
                {
                    TerminalContextResume::PreviousFailure
                } else if self.agent_session_id.is_some()
                    || !matches!(runtime_source(), crate::tmux::SessionExistence::Absent)
                {
                    TerminalContextResume::RuntimeCheckRequired
                } else {
                    TerminalContextResume::NoTarget
                }
            }
        }
    }

    /// The native session selector in this row's own command or arguments. An unmanaged
    /// launch then runs it instead of injecting AoE's own (see `apply_session_flags_in`).
    /// A selector fails `validate_managed_arguments`, so such a launch is never managed.
    pub(crate) fn command_session_selector(&self) -> Option<String> {
        let mut words = parse_launch_command(&self.get_launch_command())?.words;
        words.extend(shell_words::split(&self.extra_args).ok()?);
        // The same agent an unmanaged launch checks (`build_launch_command_in`).
        match self.declared_agent() {
            Some(declared) => declared
                .with_definition(|agent| self.existing_session_selector(&words, Some(agent)))
                .flatten(),
            None => self.existing_session_selector(&words, self.default_selector_agent()),
        }
    }

    /// Whether every Terminal launch refuses this row (`apply_session_flags_in`): its command or
    /// arguments pick a conversation with the agent's own session flag while AoE holds one.
    pub(crate) fn command_selector_refuses_launch(&self) -> bool {
        self.conversation_state().resumes() && self.command_session_selector().is_some()
    }

    /// Why such a launch is refused and both ways out, for a Session named by `session_id`.
    pub(crate) fn command_selector_remedy(session_id: &str) -> String {
        format!(
            "its command picks a conversation with its own session flag, and AoE holds one for it too. Restart the Session with the session flag removed from its command or arguments, or run `aoe session set-session-id {session_id} \"\"` and restart it to run its command as written."
        )
    }

    fn existing_session_selector(
        &self,
        words: &[String],
        agent: Option<&crate::agents::AgentDef>,
    ) -> Option<String> {
        let agent = agent?;
        let strategy = agent.session_support.as_ref()?.resume;
        if words.first()
            != parse_launch_command(&self.get_tool_command())?
                .words
                .first()
        {
            return None;
        }
        let flag_present = |flag: &str| {
            words.iter().skip(1).any(|word| {
                word == flag
                    || word
                        .strip_prefix(flag)
                        .is_some_and(|rest| rest.starts_with('='))
            })
        };
        if agent.name == "claude" {
            if let Some(selector) = [
                "-c",
                "--continue",
                "-r",
                "--from-pr",
                "--teleport",
                "--cloud",
                "--remote",
                "--fork-session",
            ]
            .into_iter()
            .find(|selector| flag_present(selector))
            {
                return Some(selector.to_string());
            }
        }
        match strategy {
            crate::agents::ResumeStrategy::Flag(flag) => {
                flag_present(flag).then(|| flag.to_string())
            }
            crate::agents::ResumeStrategy::FlagPair {
                existing,
                new_session,
            } => [existing, new_session]
                .into_iter()
                .find(|flag| flag_present(flag))
                .map(str::to_string),
            crate::agents::ResumeStrategy::Subcommand(subcommand) => words
                .get(1)
                .is_some_and(|word| word == subcommand)
                .then(|| subcommand.to_string()),
        }
    }

    /// Splice resume or fork flags into `cmd`; returns whether this launch resumes.
    #[cfg(test)]
    pub(super) fn apply_session_flags(
        &mut self,
        cmd: &mut String,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        launch_context: &super::execution::AgentLaunchContext<'_>,
        expected: &mut ConversationState,
    ) -> Result<bool> {
        let file_watch = crate::file_watch::FileWatchService::noop();
        self.apply_session_flags_in(
            CaptureStorage::Profiles(&file_watch),
            cmd,
            agent,
            execution,
            launch_context,
            expected,
        )
    }

    pub(super) fn apply_session_flags_in(
        &mut self,
        stores: CaptureStorage<'_>,
        cmd: &mut String,
        agent: Option<&crate::agents::AgentDef>,
        execution: Option<&super::execution::NativeExecution>,
        launch_context: &super::execution::AgentLaunchContext<'_>,
        expected: &mut ConversationState,
    ) -> Result<bool> {
        let context = if self.is_sandboxed() {
            "sandboxed"
        } else if self.command.is_empty() {
            "host agent"
        } else {
            "host custom"
        };
        let agent = execution
            .and_then(|execution| execution.agent.builtin())
            .or(agent)
            .or_else(|| self.default_selector_agent());
        let Some(parsed_command) = parse_launch_command(cmd) else {
            return Ok(false);
        };
        if let Some(selector) = execution
            .is_none()
            .then(|| self.existing_session_selector(&parsed_command.words, agent))
            .flatten()
        {
            if self.conversation_state().resumes() {
                anyhow::bail!(
                    "{context} command already contains native session selector {selector}; remove it or clear the AoE-managed resume state before launching"
                );
            }
            // The early return skips acquisition, which applies a clear.
            if matches!(self.resume_intent, ResumeIntent::Cleared) {
                self.set_agent_conversation(None, None, None);
                self.resume_probe_failed_sid = None;
            }
            tracing::info!(target: "session.store", %context, %selector,
                "command supplies its own native session selector; skipping AoE session injection");
            return Ok(false);
        }
        if execution.is_none() && !self.supports_native_resume() {
            if matches!(self.resume_intent, ResumeIntent::Cleared) {
                self.set_agent_conversation(None, None, None);
                self.resume_probe_failed_sid = None;
            }
            anyhow::ensure!(
                !matches!(
                    self.resume_intent,
                    ResumeIntent::Use(_) | ResumeIntent::Fork { .. }
                ),
                "explicit conversation operation is unsupported by this launch"
            );
            return Ok(false);
        }
        if let Some(execution) = execution {
            if !execution.namespace_arguments.is_empty() {
                cmd.push(' ');
                cmd.push_str(&shell_words::join(&execution.namespace_arguments));
            }
        }
        if let ResumeIntent::Fork { from } = self.resume_intent.clone() {
            let agent = agent.context("fork execution adapter is unavailable")?;
            anyhow::ensure!(
                !(self.is_sandboxed() && agent.spans_agent_generations),
                "OpenCode forks require a host launch; sandbox forks are unsupported"
            );
            let generation = launch_context.generation();
            if generation == crate::agents::AgentGeneration::Unknown {
                anyhow::bail!(
                    "{} --help did not answer, so it is unknown whether this build forks \
                     through its store or its root flag; the fork was refused rather than \
                     started with a mechanism that may not exist",
                    agent.name
                );
            }
            let fork_strategy = agent
                .fork_strategy
                .resolve(generation)
                .expect("the unknown generation bailed above");
            anyhow::ensure!(
                !(self.is_sandboxed() && agent.fork_host_only),
                "{} forks only on the host, so a sandboxed session cannot fork it",
                agent.name
            );
            anyhow::ensure!(
                agent.can_fork_in(self.is_sandboxed()),
                "{} mints the forked conversation id, and AoE can capture that id only in a sandbox",
                agent.name
            );
            if matches!(fork_strategy, crate::agents::ForkStrategy::ServeFork) {
                if self.stored_fork_child().is_none() {
                    self.fork_session_in_store(execution, &from, expected)
                        .with_context(|| format!("{} could not fork this conversation, so the fork was refused rather than started as a fresh session", agent.name))?;
                }
                append_resume_flags(
                    Some(agent),
                    self.agent_session_id.as_deref(),
                    false,
                    cmd,
                    parsed_command.executable_end,
                    "host fork",
                );
                return Ok(false);
            }
            // Every minting strategy ignores `child_id` in `build_fork_flags`, so
            // the throwaway id never reaches the agent; it only satisfies the
            // builder for a pending fork with no seed.
            let placeholder;
            let child_id = match self.agent_session_id.as_deref() {
                Some(id) => id,
                None if fork_strategy.mints_child() => {
                    placeholder = crate::session::capture::generate_session_uuid();
                    &placeholder
                }
                None => anyhow::bail!("fork child seed is missing"),
            };
            let fork_part = build_fork_flags(agent.name, &from, child_id, generation);
            anyhow::ensure!(
                !fork_part.is_empty(),
                "native agent cannot execute this fork"
            );
            let fork_part = if matches!(agent.fork_strategy, crate::agents::ForkStrategy::PiFork) {
                anyhow::ensure!(
                    execution.is_some_and(|execution| execution.pi_pinnable)
                        && crate::agents::pi_supports_pinned_fork(),
                    "Pi fork needs a host pi on PATH that supports --fork and --session-id"
                );
                let parent_path = execution
                    .and_then(|execution| execution.pi_transcript_path.as_deref())
                    .context("Pi fork requires its exact parent transcript path")?;
                // Use the qualified transcript, not a partial-UUID search.
                format!(
                    "--fork {} --session-id {child_id}",
                    shell_escape(parent_path)
                )
            } else {
                fork_part
            };
            let is_subcommand = matches!(fork_strategy, crate::agents::ForkStrategy::CodexFork);
            splice_subcommand_or_append(
                cmd,
                &fork_part,
                is_subcommand.then_some(parsed_command.executable_end),
            );
            return Ok(false);
        }
        // Read before acquisition: a Use intent marks an id the user pinned
        // rather than one AoE minted or captured.
        let explicitly_pinned = matches!(self.resume_intent, ResumeIntent::Use(_));
        let (mut session_id, is_existing, native_created) =
            self.acquire_session_id_in(stores, execution, launch_context);

        if let Some(path) = execution.and_then(|execution| execution.pi_transcript_path.as_ref()) {
            self.set_agent_conversation(
                session_id.clone(),
                self.agent_session_binding.clone(),
                Some(path.clone()),
            );
            let flags = format!("--session {}", shell_escape(path));
            splice_subcommand_or_append(cmd, &flags, None);
            return Ok(true);
        }
        let flag_arm_is_existing = self.resume_flag_arm_is_existing(
            execution,
            is_existing,
            execution.map_or_else(
                || self.pi_session_id_pinnable(),
                |execution| execution.pi_pinnable,
            ),
            session_id.as_deref(),
            explicitly_pinned,
        );
        let static_unavailable = execution
            .is_none()
            .then(|| self.terminal_resume_static_unavailable())
            .flatten();
        if matches!(static_unavailable, Some(ResumeStaticUnavailable::Command)) {
            tracing::warn!(target: "session.store",
                tool = self.tool.as_str(),
                command = self.command.as_str(),
                "resume selectors need the agent's own argv and this command hides it behind a launcher; starting fresh"
            );
        }
        if matches!(
            static_unavailable,
            Some(ResumeStaticUnavailable::Sandbox | ResumeStaticUnavailable::Command)
        ) {
            session_id = None;
        }
        if execution.is_none() && is_existing && !explicitly_pinned && session_id.is_some() {
            if let Some(path) = self.pi_resumable_transcript() {
                let flags = format!("--session {}", shell_escape(&path));
                splice_subcommand_or_append(cmd, &flags, None);
                tracing::debug!(target: "session.store", "Added resume flags to {} command: {}", context, flags);
                return Ok(true);
            }
        }

        if flag_arm_is_existing
            && !explicitly_pinned
            && session_id.is_some()
            && execution.map_or_else(
                || {
                    self.resolved_capture_backend()
                        == Some(crate::agents::SessionCaptureBackend::Pi)
                        && self.pi_recorded_transcript_missing()
                },
                |execution| {
                    execution.binding.agent == "pi" && execution.pi_transcript_path.is_none()
                },
            )
        {
            tracing::info!(
                target: "session.store",
                instance = self.id.as_str(),
                sid = ?session_id,
                "the conversation this Pi session owns has no transcript; \
                 starting fresh rather than failing the launch on `--session`. \
                 The pane's next conversation replaces it",
            );
            session_id = None;
        }
        let emitted = append_resume_flags(
            agent,
            session_id.as_deref(),
            flag_arm_is_existing,
            cmd,
            parsed_command.executable_end,
            context,
        );
        if emitted
            && execution.is_none()
            && agent.is_some_and(|agent| {
                agent.name == "opencode" && self.managed_user_argv(agent).is_ok()
            })
            && (native_created || matches!(self.resume_intent, ResumeIntent::Default))
        {
            let generation = if native_created {
                crate::agents::AgentGeneration::Current
            } else {
                launch_context.generation()
            };
            match generation {
                crate::agents::AgentGeneration::Current => cmd.push_str(" --standalone"),
                crate::agents::AgentGeneration::Legacy => {},
                crate::agents::AgentGeneration::Unknown => anyhow::bail!(
                    "OpenCode --help did not establish a generation; the stored conversation cannot be safely resumed, so the launch was refused"
                ),
            }
        }
        anyhow::ensure!(
            !matches!(self.resume_intent, ResumeIntent::Use(_)) || emitted,
            "explicit resume did not produce a native resume selector"
        );
        Ok(is_existing && emitted)
    }

    /// Persist an ambiguous resume-probe failure without clearing the durable
    /// resume sid. The CAS guard keeps peer sid changes authoritative.
    pub(super) fn mark_resume_probe_failed(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        sid: &str,
        generation: u64,
        expected: &ConversationState,
    ) -> Result<()> {
        storage.update(|rows, _| {
            let row = rows
                .iter_mut()
                .find(|row| row.id == self.id)
                .ok_or(LifecycleReservationError::Superseded)?;
            anyhow::ensure!(
                row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, generation),
                LifecycleReservationError::Superseded
            );
            anyhow::ensure!(
                expected.matches_launch_observation(row),
                LifecycleReservationError::Superseded
            );
            if row.agent_session_id.as_deref() == Some(sid) {
                row.resume_probe_failed_sid = Some(sid.to_owned());
            }
            Ok(())
        })?;
        let disk = storage
            .load()?
            .into_iter()
            .find(|row| row.id == self.id)
            .ok_or(LifecycleReservationError::Superseded)?;
        self.agent_session_id = disk.agent_session_id;
        self.resume_intent = disk.resume_intent;
        self.resume_probe_failed_sid = disk.resume_probe_failed_sid;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::instance::launch_command::build_resume_flags;
    use crate::session::instance::test_helpers::*;
    use crate::session::test_support::EnvGuard;
    use serial_test::serial;
    use tempfile::tempdir;

    #[cfg(unix)]
    #[test]
    #[serial]
    fn default_opencode_resume_keeps_its_private_route_without_overriding_user_routes() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let agent = crate::agents::get_agent("opencode").unwrap();
        for (index, (help, args, private, refused)) in [
            ("--auto", "", true, false),
            ("--fork", "", false, false),
            ("", "", false, true),
            ("--auto", "--server http://127.0.0.1:1234", false, false),
            ("", "--server http://127.0.0.1:1234", false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let bin = root.path().join(format!("bin-{index}"));
            std::fs::create_dir(&bin).unwrap();
            let program = bin.join("opencode");
            std::fs::write(&program, format!("#!/bin/sh\nprintf '%s\n' '{help}'\n")).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let _path = EnvGuard::set(&[("PATH", bin.to_str().unwrap())]);
            let mut inst = tool_instance("opencode", root.path().to_str().unwrap());
            inst.extra_args = args.into();
            inst.agent_session_id = Some("ses_saved_default_conversation".into());
            let mut cmd = format!("opencode {args}");
            let result = inst.apply_session_flags(
                &mut cmd,
                Some(agent),
                None,
                &super::execution::AgentLaunchContext::host(
                    Some(agent),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref(),
                ),
                &mut inst.conversation_state(),
            );
            if refused {
                assert!(result.unwrap_err().to_string().contains("safely resumed"));
                assert!(!cmd.contains("--standalone"));
                continue;
            }
            result.unwrap();
            assert_eq!(
                cmd.contains("--standalone"),
                private,
                "help={help:?}, args={args:?}: {cmd}"
            );
            assert!(
                cmd.contains("--session ses_saved_default_conversation"),
                "{cmd}"
            );
            if !args.is_empty() {
                assert!(cmd.contains(args), "{cmd}");
            }
        }
    }

    #[test]
    fn acquire_reuses_stored_and_pinned_ids_unless_cleared() {
        // (tool, stored, intent, reused id, or whether a cleared launch mints a fresh one)
        for (tool, stored, intent, reused, mints) in [
            (
                "opencode",
                Some("oc-session-42"),
                ResumeIntent::Default,
                Some("oc-session-42"),
                false,
            ),
            (
                "codex",
                Some("sess-99"),
                ResumeIntent::Default,
                Some("sess-99"),
                false,
            ),
            (
                "claude",
                None,
                ResumeIntent::Use("user-pinned".into()),
                Some("user-pinned"),
                false,
            ),
            (
                "claude",
                Some("observed"),
                ResumeIntent::Use("user-pinned".into()),
                Some("user-pinned"),
                false,
            ),
            (
                "claude",
                Some("observed"),
                ResumeIntent::Cleared,
                None,
                true,
            ),
            (
                "opencode",
                Some("observed"),
                ResumeIntent::Cleared,
                None,
                false,
            ),
        ] {
            let mut inst = tool_instance(tool, "/tmp/x");
            inst.agent_session_id = stored.map(str::to_string);
            inst.resume_intent = intent;
            let (sid, existing, _) = inst.acquire_session_id(
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.default_selector_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref(),
                ),
            );
            match reused {
                Some(id) => assert_eq!((sid.as_deref(), existing), (Some(id), true), "{tool}"),
                None if mints => {
                    assert!(
                        sid.is_some() && sid.as_deref() != stored && !existing,
                        "{tool}"
                    )
                }
                None => assert_eq!((sid.as_deref(), existing), (None, false), "{tool}"),
            }
            assert_eq!(inst.agent_session_id, sid, "{tool}");
        }
    }

    #[test]
    fn fork_intent_emits_resume_fork_session_and_pins_child() {
        let parent = "parent-1111-2222-3333-444444444444";
        let child = "child-5555-6666-7777-888888888888";
        let mut inst = tool_instance("claude", "/tmp/x");
        inst.agent_session_id = Some(child.to_string());
        inst.resume_intent = ResumeIntent::Fork {
            from: parent.to_string(),
        };
        let mut cmd = "claude".to_string();
        assert!(!inst
            .apply_session_flags(
                &mut cmd,
                crate::agents::get_agent("claude"),
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.default_selector_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut inst.conversation_state()
            )
            .unwrap());
        assert_eq!(
            cmd,
            format!("claude --resume {parent} --fork-session --session-id {child}")
        );
        assert_eq!(inst.agent_session_id.as_deref(), Some(child));
    }

    #[test]
    fn pending_minting_fork_relaunches_from_the_parent_without_a_seed() {
        let parent = "parent-1111-2222-3333-444444444444";
        let mut inst = tool_instance("codex", "/tmp/x");
        inst.agent_session_id = None;
        inst.resume_intent = ResumeIntent::Fork {
            from: parent.to_string(),
        };
        let mut cmd = "codex".to_string();
        inst.apply_session_flags(
            &mut cmd,
            crate::agents::get_agent("codex"),
            None,
            &super::execution::AgentLaunchContext::host(
                inst.default_selector_agent(),
                inst.default_selector_agent()
                    .and_then(|agent| inst.host_agent_command(agent, None))
                    .as_ref(),
            ),
            &mut inst.conversation_state(),
        )
        .unwrap();
        assert_eq!(cmd, format!("codex fork {parent}"));
    }

    #[test]
    fn fresh_claude_launch_mints_a_stable_pinned_id() {
        let mut inst = tool_instance("claude", "/tmp/test");
        let (first, first_existing, _) = inst.acquire_session_id(
            None,
            &super::execution::AgentLaunchContext::host(
                inst.default_selector_agent(),
                inst.default_selector_agent()
                    .and_then(|agent| inst.host_agent_command(agent, None))
                    .as_ref(),
            ),
        );
        assert!(first.is_some() && !first_existing);
        assert_eq!(inst.agent_session_id, first);
        // With no transcript on disk the same id stays fresh-pinned.
        let (sid, existing, _) = inst.acquire_session_id(
            None,
            &super::execution::AgentLaunchContext::host(
                inst.default_selector_agent(),
                inst.default_selector_agent()
                    .and_then(|agent| inst.host_agent_command(agent, None))
                    .as_ref(),
            ),
        );
        assert_eq!((sid, existing), (first, false));

        let mut fresh = tool_instance("claude", "/tmp/test");
        let mut cmd = String::from("claude");
        assert!(!fresh
            .apply_session_flags(
                &mut cmd,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    fresh.default_selector_agent(),
                    fresh
                        .default_selector_agent()
                        .and_then(|agent| fresh.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut fresh.conversation_state()
            )
            .unwrap());
        fresh.resume_intent = ResumeIntent::Use("019342ab-1234-7def-8901-abcdef012345".into());
        let mut cmd = String::from("claude");
        assert!(fresh
            .apply_session_flags(
                &mut cmd,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    fresh.default_selector_agent(),
                    fresh
                        .default_selector_agent()
                        .and_then(|agent| fresh.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut fresh.conversation_state()
            )
            .unwrap());
    }

    #[test]
    #[serial]
    fn resume_availability_resolves_config_once_per_session() {
        const PROFILE: &str = "resume-resolve-once";
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&root.path().join("app"));
        let profile_path =
            crate::session::config::profile_config::get_profile_config_path(PROFILE).unwrap();
        std::fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        std::fs::write(
            profile_path,
            "[session.agent_detect_as]\nwork-claude = \"claude\"\n",
        )
        .unwrap();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        // Direct launch, bare wrapper, and a tool with no session support.
        for (tool, command) in [
            ("claude", "claude"),
            ("work-claude", "work-claude"),
            ("shell", ""),
        ] {
            let mut inst = tool_instance(tool, root.path().to_str().unwrap());
            inst.source_profile = PROFILE.into();
            inst.command = command.into();
            crate::session::config::profile_config::RESOLVES.with(|n| n.set(0));
            inst.terminal_context_resume_cached();
            let resolves = crate::session::config::profile_config::RESOLVES.with(|n| n.get());
            assert_eq!(resolves, 1, "{tool} resolved config {resolves} times");
        }
    }

    #[test]
    #[serial(hook_base)]
    fn default_detect_as_wrappers_capture_published_conversations() {
        const PROFILE: &str = "default-wrapper-capture";
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        let root = tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(&root.path().join("app"));
        let profile_path =
            crate::session::config::profile_config::get_profile_config_path(PROFILE).unwrap();
        std::fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        std::fs::write(
            profile_path,
            r#"[session.agent_detect_as]
work-claude = "claude"
work-cursor = "cursor"
work-pi = "pi"
work-opencode = "opencode"
"#,
        )
        .unwrap();
        let _registry = crate::tmux::status_rules::ProfileRegistryGuard::take(PROFILE);
        let _home = EnvGuard::set(&[
            ("HOME", root.path().to_path_buf()),
            ("CLAUDE_CONFIG_DIR", root.path().join(".claude")),
        ]);
        let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        let project = std::fs::canonicalize(root.path()).unwrap();
        let claude_project = root.path().join(".claude/projects").join(
            crate::session::capture::encode_claude_project_path(&project.to_string_lossy()),
        );
        std::fs::create_dir_all(&claude_project).unwrap();
        std::fs::write(claude_project.join(format!("{SID}.jsonl")), "{}\n").unwrap();
        let pi_path = root
            .path()
            .join("pi")
            .join(format!("2026-01-01T00-00-00-000Z_{SID}.jsonl"));
        std::fs::create_dir_all(pi_path.parent().unwrap()).unwrap();

        for tool in ["work-claude", "work-cursor", "work-pi"] {
            let mut inst = tool_instance(tool, root.path().to_str().unwrap());
            inst.source_profile = PROFILE.into();
            inst.command = tool.into();
            inst.agent_session_id = Some("aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa".into());
            assert!(inst.execution_agent().is_err(), "{tool}");
            let sidecar = write_sidecar(&inst.id, SID);
            if tool == "work-pi" {
                std::fs::write(sidecar.join("session_path"), pi_path.to_str().unwrap()).unwrap();
            }
            assert!(inst.supports_session_poller(), "{tool} lost its publisher");
            let (sid, existing, _) = inst.acquire_session_id(
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.default_selector_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref(),
                ),
            );
            assert_eq!((sid, existing), (Some(SID.into()), true), "{tool}");
            assert_eq!(inst.agent_session_id.as_deref(), Some(SID), "{tool}");
            if tool == "work-claude" {
                let before = inst.conversation_state();
                assert!(inst.prepare_launch_command(before.clone()).is_err());
                assert_eq!(inst.conversation_state(), before);
            }
            if tool == "work-pi" {
                let mut fresh = tool_instance(tool, root.path().to_str().unwrap());
                fresh.source_profile = PROFILE.into();
                fresh.command = tool.into();
                let mut command = tool.to_string();
                assert!(!fresh
                    .apply_session_flags(
                        &mut command,
                        None,
                        None,
                        &super::execution::AgentLaunchContext::host(
                            fresh.default_selector_agent(),
                            fresh
                                .default_selector_agent()
                                .and_then(|agent| fresh.host_agent_command(agent, None))
                                .as_ref()
                        ),
                        &mut fresh.conversation_state()
                    )
                    .unwrap());
                assert_eq!(command, tool);
                assert!(fresh.agent_session_id.is_none());
            }
        }

        let mut explicit = tool_instance("work-claude", root.path().to_str().unwrap());
        explicit.source_profile = PROFILE.into();
        explicit.command = "work-claude".into();
        for intent in [
            ResumeIntent::Use(SID.into()),
            ResumeIntent::Fork { from: SID.into() },
        ] {
            explicit.resume_intent = intent;
            assert!(
                !explicit.supports_session_poller(),
                "Use/Fork cannot trust a status alias"
            );
        }
        explicit.resume_intent = ResumeIntent::Default;
        explicit.extra_args = "--setting-sources project".into();
        assert!(!explicit.hook_session_publisher_allowed_by_argv());

        let mut shared = tool_instance("work-opencode", root.path().to_str().unwrap());
        shared.source_profile = PROFILE.into();
        shared.command = "work-opencode".into();
        assert!(shared.execution_agent().is_err());
        assert!(
            shared.resolved_session_support().is_none(),
            "an unscoped store cannot be claimed through detect_as"
        );
    }

    #[test]
    fn fresh_launch_mint_seam_is_used_only_by_opencode_and_pi() {
        for (tool, intent, minted, expected) in [
            (
                "opencode",
                ResumeIntent::Default,
                Some("ses_preassigned"),
                Some("ses_preassigned"),
            ),
            ("opencode", ResumeIntent::Default, None, None),
            (
                "opencode",
                ResumeIntent::Cleared,
                Some("ses_cleared"),
                Some("ses_cleared"),
            ),
        ] {
            let mut inst = tool_instance(tool, "/tmp/test");
            inst.resume_intent = intent;
            let result = inst.acquire_session_id_with(None, &|_| minted.map(str::to_string));
            assert_eq!(result, (expected.map(str::to_string), false));
            assert_eq!(inst.agent_session_id.as_deref(), expected);
        }
        let mut claude = tool_instance("claude", "/tmp/test");
        let (claude_sid, _) =
            claude.acquire_session_id_with(None, &|_| panic!("seam ran for claude"));
        assert!(claude_sid.is_some());
        let mut codex = tool_instance("codex", "/tmp/test");
        assert_eq!(
            codex.acquire_session_id_with(None, &|_| panic!("seam ran for codex")),
            (None, false)
        );
    }

    #[test]
    fn opencode_preassign_requires_a_mirrorable_launch() {
        let mut inst = tool_instance("opencode", "/tmp/test");
        assert!(inst.opencode_launch_mirrorable_by_ambient_serve());
        inst.command = "opencode-wrapper".to_string();
        assert!(!inst.opencode_launch_mirrorable_by_ambient_serve());
    }

    /// Reuse observed children only while the fork still targets their parent.
    #[test]
    fn a_store_fork_reuses_the_child_it_already_adopted() {
        let seed = "ses_child000000000000000000000000";
        let child = "ses_ef71c5686ffedIqGGjtFGLwW1r";
        let parent = "ses_parent00000000000000000000000";
        let adopt = |inst: &mut Instance, id: &str, provenance| {
            inst.agent_session_id = Some(id.to_string());
            inst.agent_session_binding = Some(crate::session::ConversationBinding {
                session_id: id.to_string(),
                execution: None,
                provenance,
                transcript_path: None,
            });
        };
        let fork_intent = |inst: &mut Instance| {
            inst.resume_intent = ResumeIntent::Fork {
                from: parent.to_string(),
            };
        };

        let mut inst = tool_instance("opencode", "/tmp/test");
        fork_intent(&mut inst);
        adopt(
            &mut inst,
            seed,
            crate::session::ConversationProvenance::Preallocated,
        );
        assert_eq!(inst.stored_fork_child(), None, "the seed is not a child");

        // The fork arm adopts what the store minted, branching from the parent.
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: parent.to_string(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        adopt(
            &mut inst,
            child,
            crate::session::ConversationProvenance::Observed,
        );
        assert_eq!(
            inst.stored_fork_child(),
            Some(child),
            "a second pass must open the adopted child, not mint another"
        );

        // Forking the adopted child again must mint a new child.
        inst.resume_intent = ResumeIntent::Fork {
            from: child.to_string(),
        };
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: child.to_string(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        assert_eq!(
            inst.stored_fork_child(),
            None,
            "a second fork of that child must ask the store again"
        );

        // Outside a fork nothing is reused either.
        inst.resume_intent = ResumeIntent::Default;
        assert_eq!(inst.stored_fork_child(), None);
    }

    /// A sandbox fork is refused independently of either installed generation.
    #[test]
    #[serial_test::serial]
    fn sandboxed_opencode_fork_refuses_with_a_legacy_host() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let agent = crate::agents::get_agent("opencode").expect("opencode is a builtin agent");

        // Establish a legacy host so choosing its fork arm would succeed.
        crate::agents::forget_agent_help_for_test();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("opencode");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '%s\\n' '  --fork  fork a session'\nexit 0\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", bin.as_os_str())]);

        let host = tool_instance("opencode", project.to_str().unwrap());
        assert_eq!(
            super::execution::AgentLaunchContext::host(
                Some(agent),
                host.host_agent_command(agent, None).as_ref()
            )
            .generation(),
            crate::agents::AgentGeneration::Legacy,
            "the host launch reads the stub's own answer"
        );

        let mut sandboxed = tool_instance("opencode", project.to_str().unwrap());
        sandboxed.sandbox_info = Some(super::super::test_helpers::test_sandbox(
            "sandbox-generation",
            None,
        ));
        sandboxed.resume_intent = ResumeIntent::Fork {
            from: "ses_1111111111111111111111111111aaaa".to_string(),
        };
        sandboxed.agent_session_id = Some("ses_2222222222222222222222222222bbbb".to_string());
        let initial = sandboxed.conversation_state();
        let mut command = "opencode".to_string();
        for generation in [
            crate::agents::AgentGeneration::Legacy,
            crate::agents::AgentGeneration::Current,
            crate::agents::AgentGeneration::Unknown,
        ] {
            let result = sandboxed.apply_session_flags(
                &mut command,
                Some(agent),
                None,
                &super::execution::AgentLaunchContext::resolved(generation),
                &mut sandboxed.conversation_state(),
            );
            assert!(result.is_err());
            assert!(initial.matches(&sandboxed));
            assert_eq!(command, "opencode", "a refused fork must not alter argv");
        }
    }

    /// Prime mints the child id, so the fork carries only the parent, and only a
    /// sandbox can capture what it mints.
    #[test]
    #[serial_test::serial]
    fn prime_fork_launches_with_the_parent_only_and_only_in_a_sandbox() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let agent = crate::agents::get_agent("prime-agent").expect("prime is a builtin agent");
        let generation = crate::agents::AgentGeneration::Current;

        let fork = |sandboxed: bool| {
            let mut inst = tool_instance("prime-agent", project.to_str().unwrap());
            if sandboxed {
                inst.sandbox_info =
                    Some(super::super::test_helpers::test_sandbox("prime-fork", None));
            }
            inst.resume_intent = ResumeIntent::Fork {
                from: "parent-1111".to_string(),
            };
            inst.agent_session_id = Some("child-2222".to_string());
            let mut command = "prime-agent".to_string();
            let result = inst.apply_session_flags(
                &mut command,
                Some(agent),
                None,
                &super::execution::AgentLaunchContext::resolved(generation),
                &mut inst.conversation_state(),
            );
            (result, command)
        };

        let (result, command) = fork(false);
        assert!(result.is_err());
        assert_eq!(command, "prime-agent", "a refused fork must not alter argv");
        let (result, command) = fork(true);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(command, "prime-agent --fork parent-1111");
    }

    /// An attested host launch forks whatever binary it resolved, even when the
    /// profile points `PATH` somewhere else, because the server is spawned from
    /// that resolved path with the launch's own environment.
    #[test]
    #[serial_test::serial]
    fn an_attested_host_launch_may_fork_through_a_profile_path() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let project = home.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let inst = tool_instance("opencode", project.to_str().unwrap());
        // A profile `PATH` that does not name the resolved program.
        let profile_bin = home.path().join("elsewhere");
        std::fs::create_dir_all(&profile_bin).unwrap();
        let agent = crate::session::instance::execution::NativeLaunchInputs {
            raw_environment: Vec::new(),
            launch_id: "test".to_string(),
            environment: [(
                "PATH".to_string(),
                profile_bin.to_string_lossy().into_owned(),
            )]
            .into_iter()
            .collect(),
            cwd: project.clone(),
            profile: "default".to_string(),
            container: None,
            docker_env: None,
            pane_env: Vec::new(),
            identity_extension: None,
        };
        let execution = super::execution::NativeExecution {
            agent: super::execution::NativeAgent::Builtin(
                crate::agents::get_agent("opencode").unwrap(),
            ),
            binding: crate::session::ExecutionBinding {
                agent: "opencode".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                exported_default_store: None,
                cwd: project,
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            },
            routing: Vec::new(),
            case_insensitive_routing: &[],
            namespace_arguments: Vec::new(),
            omp: None,
            inputs: agent,
            program: profile_bin.join("opencode"),
            capture: None,
            pi_transcript_path: None,
            pi_pinnable: false,
            target_session_id: None,
            resolved_target_session_id: None,
            opencode_preassign: false,
            opencode_schema: None,
            store_override: None,
        };
        assert!(
            inst.opencode_store_fork_available(Some(&execution)),
            "the resolved program is spawned directly, so a profile PATH does not bar it"
        );
    }

    #[test]
    fn self_heal_eligibility_rejects_owned_and_inactive_rows() {
        let base = Instance::new("self-heal", "/tmp/self-heal");
        let empty = HashSet::new();
        assert!(base.self_heal_row_is_eligible(&empty));

        let mut with_id = base.clone();
        with_id.agent_session_id = Some("native-id".to_string());
        let mut cleared = base.clone();
        cleared.resume_intent = ResumeIntent::Cleared;
        let mut deleting = base.clone();
        deleting.status = Status::Deleting;
        let mut creating = base.clone();
        creating.status = Status::Creating;
        let mut archived = base.clone();
        archived.archived_at = Some(Timestamp::now());

        for (reason, instance) in [
            ("stored identity", with_id),
            ("cleared intent", cleared),
            ("deleting", deleting),
            ("creating", creating),
            ("archived", archived),
        ] {
            assert!(
                !instance.self_heal_row_is_eligible(&empty),
                "self-heal accepted {reason}"
            );
        }

        let contended = HashSet::from([base.contended_capture_key()]);
        assert!(!base.self_heal_row_is_eligible(&contended));
    }

    #[test]
    #[serial]
    #[serial(hook_base)]
    fn daemon_backfills_legacy_capture_and_scoped_publications_without_writes_on_misses() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        const PROFILE: &str = "daemon-finished-capture";
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        let root = tempdir().unwrap();
        let _env = crate::server::test_support::RuntimeEnvGuard::set(root.path());
        let (_hooks, hook_base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .on_thread_start(move || {
                crate::hooks::test_support::BaseGuard::set_thread_base(hook_base.clone());
            })
            .build()
            .unwrap();
        runtime.block_on(async {
            for (scoped, published, rejected) in [
                (true, false, false),
                (true, true, true),
                (true, true, false),
                (false, false, false),
                (false, true, true),
                (false, true, false),
            ] {
                let mut inst = tool_instance("claude", root.path().to_str().unwrap());
                inst.source_profile = PROFILE.into();
                inst.status = Status::Stopped;
                inst.resume_probe_failed_sid = rejected.then(|| SID.to_owned());
                let directory = write_sidecar(&inst.id, SID);
                if scoped {
                    let launch_id = uuid::Uuid::new_v4().to_string();
                    let leaf = crate::hooks::session_id_leaf(Some(&launch_id)).unwrap();
                    let sidecar = directory.join(leaf.as_ref());
                    if published {
                        std::fs::write(&sidecar, SID).unwrap();
                    }
                    inst.active_execution = Some(ActiveExecution {
                        launch_id,
                        binding: ExecutionBinding {
                            agent: "claude".into(),
                            stores: vec![root.path().join("claude")],
                            configuration: Vec::new(),
                            cwd: root.path().into(),
                            cwd_filesystem: "host".into(),
                            filesystem: "host".into(),
                            exported_default_store: None,
                        },
                        capture: Some(CaptureContext::Hooks(sidecar)),
                        container: None,
                        container_cwd: None,
                    });
                } else if !published {
                    std::fs::remove_file(directory.join("session_id")).unwrap();
                }
                let session = inst.tmux_session().unwrap();
                let owned = crate::tmux::test_helpers::TmuxTestSession::from_name(session.name());
                crate::tmux::test_helpers::settle_server();
                for args in [
                    vec!["new-session", "-d", "-s", owned.name(), "sleep 60"],
                    vec![
                        "set-option",
                        "-w",
                        "-t",
                        owned.name(),
                        "remain-on-exit",
                        "on",
                    ],
                    vec!["respawn-pane", "-k", "-t", owned.name(), "true"],
                ] {
                    let result = crate::tmux::tmux_command().args(args).output().unwrap();
                    assert!(
                        result.status.success(),
                        "{}",
                        String::from_utf8_lossy(&result.stderr)
                    );
                }
                let pane = crate::tmux::test_helpers::only_pane_id(owned.name());
                crate::tmux::test_helpers::wait_for_pane_dead(&pane);
                crate::tmux::refresh_session_cache();
                let live = crate::tmux::LiveSessionSnapshot::new();
                assert!(!inst.has_live_agent_pane_in(&live));
                assert!(inst.tmux_alive_cached());
                assert_eq!(
                    inst.try_retroactive_capture().map(|value| value.sid),
                    published.then(|| SID.to_owned())
                );
                seed_disk_for_sidecar_test(PROFILE, &inst);
                let storage = crate::session::Storage::open_unwatched(PROFILE).unwrap();
                let registry = crate::session::get_app_dir()
                    .unwrap()
                    .join("profiles")
                    .join(PROFILE)
                    .join("sessions.json");
                let before = std::fs::read(&registry).unwrap();
                let state = crate::server::test_support::build_test_app_state(
                    storage.load_with_groups().unwrap().0,
                );
                let repair_started = std::time::Instant::now();
                crate::server::test_support::drain_session_id_updates_for_test(&state).await;
                let rows = state.instances.read().await;
                let persisted = storage.load_with_groups().unwrap().0;
                assert_eq!(
                    rows[0].agent_session_id.as_deref(),
                    (published && !rejected).then_some(SID)
                );
                assert_eq!(
                    persisted[0].agent_session_id.as_deref(),
                    (published && !rejected).then_some(SID)
                );
                assert!(rows[0].capture_poller.handle().is_none());
                assert!(persisted[0].lifecycle_reservation.is_none());
                if !published || rejected {
                    assert_eq!(std::fs::read(&registry).unwrap(), before);
                    assert!(!rows[0].finished_execution_identity_is_due(&live, repair_started));
                }
                state.shutdown.cancel();
            }
        });
    }

    #[test]
    #[serial_test::serial]
    fn persisted_native_id_roundtrip_resumes_the_same_conversation() {
        let temp = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(temp.path());
        let claude_home = temp.path().join(".claude");
        let _claude = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            claude_home.clone(),
        )]);
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let project = std::fs::canonicalize(project).unwrap();
        let native_id = "11111111-2222-4333-8444-555555555555";
        let transcript = claude_home
            .join("projects")
            .join(crate::session::capture::encode_claude_project_path(
                &project.to_string_lossy(),
            ))
            .join(format!("{native_id}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(transcript, "conversation").unwrap();

        let mut inst = tool_instance("claude", &project.to_string_lossy());
        inst.agent_session_id = Some(native_id.to_string());
        let json = serde_json::to_string(&inst).unwrap();
        let mut reloaded: Instance = serde_json::from_str(&json).unwrap();

        let (session_id, is_existing, _) = reloaded.acquire_session_id(
            None,
            &super::execution::AgentLaunchContext::host(
                reloaded.default_selector_agent(),
                reloaded
                    .default_selector_agent()
                    .and_then(|agent| reloaded.host_agent_command(agent, None))
                    .as_ref(),
            ),
        );
        assert_eq!(session_id.as_deref(), Some(native_id));
        assert!(is_existing);
        assert_eq!(
            crate::session::instance::launch_command::build_resume_flags(
                crate::agents::get_agent("claude"),
                session_id.as_deref().unwrap(),
                is_existing,
            ),
            format!("--resume {native_id}")
        );
    }

    #[test]
    fn sandbox_resume_flags_follow_capture_context_support() {
        let sid = "11111111-2222-3333-4444-555555555555";
        for (tool, expected, resumed) in [
            ("copilot", format!("copilot --session-id {sid}"), true),
            ("kimi", format!("kimi --session {sid}"), true),
            ("prime-agent", format!("prime-agent --resume {sid}"), true),
        ] {
            let mut inst = Instance::new("test", "/tmp/test");
            inst.tool = tool.to_string();
            inst.agent_session_id = Some(sid.to_string());
            inst.resume_intent = ResumeIntent::Use(sid.to_string());
            inst.sandbox_info = Some(test_sandbox("test", None));
            let mut cmd = tool.to_string();
            assert_eq!(
                inst.apply_session_flags(
                    &mut cmd,
                    crate::agents::get_agent(tool),
                    None,
                    &super::execution::AgentLaunchContext::host(
                        inst.default_selector_agent(),
                        inst.default_selector_agent()
                            .and_then(|agent| inst.host_agent_command(agent, None))
                            .as_ref()
                    ),
                    &mut inst.conversation_state()
                )
                .unwrap(),
                resumed,
                "{tool}"
            );
            assert_eq!(cmd, expected, "{tool}");
            assert_eq!(inst.agent_session_id.as_deref(), Some(sid));
        }

        let mut automatic_copilot = tool_instance("copilot", "/tmp/test");
        automatic_copilot.agent_session_id = Some(sid.to_string());
        automatic_copilot.sandbox_info = Some(test_sandbox("test", None));
        let mut automatic_cmd = "copilot".to_string();
        assert!(!automatic_copilot
            .apply_session_flags(
                &mut automatic_cmd,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    automatic_copilot.default_selector_agent(),
                    automatic_copilot
                        .default_selector_agent()
                        .and_then(|agent| automatic_copilot.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut automatic_copilot.conversation_state()
            )
            .unwrap());
        assert_eq!(automatic_cmd, "copilot");

        let mut host_prime = tool_instance("prime-agent", "/tmp/test");
        host_prime.agent_session_id = Some(sid.to_string());
        host_prime.resume_intent = ResumeIntent::Use(sid.to_string());
        let mut cmd = "prime-agent".to_string();
        assert!(host_prime
            .apply_session_flags(
                &mut cmd,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    host_prime.default_selector_agent(),
                    host_prime
                        .default_selector_agent()
                        .and_then(|agent| host_prime.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut host_prime.conversation_state()
            )
            .unwrap());
        assert_eq!(cmd, format!("prime-agent --resume {sid}"));
    }

    #[test]
    #[serial]
    fn opencode_preassign_requires_profile_opt_in() {
        let temp = tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(temp.path());
        let cases = [
            ("opencode-preassign-off", false),
            ("opencode-preassign-on", true),
        ];

        for (profile, enabled) in cases {
            let config_path = crate::session::get_profile_dir_path(profile)
                .unwrap()
                .join("config.toml");
            std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
            std::fs::write(
                config_path,
                format!(
                    "environment = [\"OPENCODE_CONFIG_DIR=/tmp/opencode-test\"]\n[session]\nopencode_preassign_session_id = {enabled}\n"
                ),
            )
            .unwrap();

            let mut inst = Instance::new("Test", "/tmp/test");
            inst.source_profile = profile.to_string();
            inst.tool = "opencode".to_string();
            assert_eq!(inst.opencode_preassign_enabled(), enabled);
        }
    }

    /// A resume subcommand must land right after the program the pane runs; a launcher or a
    /// path-qualified script hides it, while a bare renamed wrapper is that program (#3638).
    #[test]
    fn codex_wrapper_command_never_takes_a_spliced_subcommand() {
        let home = tempfile::tempdir().unwrap();
        let _isolation = crate::session::test_support::isolate_app_dir_at(home.path());
        const PROFILE: &str = "codex-wrapper-splice-test";
        let _registry = install_aliases(PROFILE, &[("codex-remote", "codex")]);
        crate::session::instance::test_helpers::declare_execution_aliases(
            PROFILE,
            &[("codex-remote", "codex")],
            home.path(),
        );
        let sid = "11111111-2222-3333-4444-555555555555";

        // The documented custom-agent shape: a multi-token launcher.
        let mut wrapped = Instance::new("wrapper", "/tmp/codex-splice");
        wrapped.source_profile = PROFILE.to_string();
        wrapped.tool = "codex-remote".to_string();
        wrapped.command = "ssh -t lenovo codex".to_string();
        wrapped.agent_session_id = Some(sid.to_string());
        wrapped.resume_intent = ResumeIntent::Use(sid.to_string());
        assert_eq!(
            wrapped.terminal_context_resume_cached(),
            TerminalContextResume::CommandUnsupported
        );
        let mut cmd = wrapped.command.clone();
        assert!(wrapped
            .apply_session_flags(
                &mut cmd,
                wrapped.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    wrapped.default_selector_agent(),
                    wrapped
                        .default_selector_agent()
                        .and_then(|agent| wrapped.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut wrapped.conversation_state()
            )
            .is_err());
        assert_eq!(
            cmd, "ssh -t lenovo codex",
            "the resume token must not be spliced onto the launcher"
        );

        // An override that does open with the binary keeps its resume.
        let mut direct = Instance::new("direct", "/tmp/codex-splice");
        direct.source_profile = PROFILE.to_string();
        direct.tool = "codex-remote".to_string();
        direct.command = "codex --model o3".to_string();
        direct.agent_session_id = Some(sid.to_string());
        direct.resume_intent = ResumeIntent::Use(sid.to_string());
        assert_eq!(
            direct.terminal_context_resume_cached(),
            TerminalContextResume::Available
        );
        let mut direct_cmd = direct.command.clone();
        assert!(direct
            .apply_session_flags(
                &mut direct_cmd,
                direct.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    direct.default_selector_agent(),
                    direct
                        .default_selector_agent()
                        .and_then(|agent| direct.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut direct.conversation_state()
            )
            .unwrap());
        assert_eq!(direct_cmd, format!("codex resume {sid} --model o3"));

        let mut qualified = Instance::new("qualified", "/tmp/codex-splice");
        qualified.source_profile = "codex-wrapper-unproven".into();
        qualified.tool = "codex-remote".to_string();
        qualified.command = "/opt/bin/mycodex".to_string();
        qualified.agent_session_id = Some(sid.to_string());
        qualified.resume_intent = ResumeIntent::Use(sid.to_string());
        assert_eq!(
            qualified.terminal_context_resume_cached(),
            TerminalContextResume::AgentUnsupported
        );
        let mut qualified_cmd = qualified.command.clone();
        assert!(qualified
            .apply_session_flags(
                &mut qualified_cmd,
                qualified.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    qualified.default_selector_agent(),
                    qualified
                        .default_selector_agent()
                        .and_then(|agent| qualified.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut qualified.conversation_state()
            )
            .is_err());
        assert_eq!(qualified_cmd, "/opt/bin/mycodex");

        for command in ["mycodex", "codex-personal"] {
            let mut bare = Instance::new("bare", "/tmp/codex-splice");
            bare.source_profile = PROFILE.to_string();
            bare.tool = "codex-remote".to_string();
            bare.command = command.to_string();
            bare.agent_session_id = Some(sid.to_string());
            bare.resume_intent = ResumeIntent::Use(sid.to_string());
            assert_eq!(
                bare.terminal_context_resume_cached(),
                TerminalContextResume::Available,
                "{command}"
            );
            let mut bare_cmd = bare.command.clone();
            assert!(
                bare.apply_session_flags(
                    &mut bare_cmd,
                    bare.resolved_agent(),
                    None,
                    &super::execution::AgentLaunchContext::host(
                        bare.default_selector_agent(),
                        bare.default_selector_agent()
                            .and_then(|agent| bare.host_agent_command(agent, None))
                            .as_ref()
                    ),
                    &mut bare.conversation_state()
                )
                .unwrap(),
                "{command}"
            );
            assert_eq!(bare_cmd, format!("{command} resume {sid}"));
        }
    }

    #[test]
    fn unsupported_context_without_identity_neither_resumes_nor_polls() {
        let mut inst = tool_instance("gemini", "/tmp/test");
        assert_eq!(inst.acquire_session_id_with(None, &|_| None), (None, false));
        assert_eq!(inst.agent_session_id, None);
        let mut cmd = String::from("gemini");
        assert!(!inst
            .apply_session_flags(
                &mut cmd,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.default_selector_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut inst.conversation_state()
            )
            .unwrap());
        assert_eq!(cmd, "gemini");
        inst.capture_started_at = Some(std::time::SystemTime::now());
        inst.maybe_start_poller_since();
        assert!(inst.capture_poller.handle().is_none());
    }

    /// A command's own session selector skips AoE injection, and conflicts with AoE state.
    #[test]
    fn external_session_selectors_skip_injection_or_conflict_with_managed_state() {
        let sid = "11111111-2222-3333-4444-555555555555";
        for command in [
            "claude --resume external",
            "claude --resume=external",
            "claude --session-id=external",
            "claude -c",
            "claude --continue",
            "claude -r external",
            "claude --from-pr=3678",
            "claude --from-pr 3678",
            "claude --teleport external",
            "claude --cloud external",
            "claude --remote external",
            "claude --fork-session",
        ] {
            let mut inst = tool_instance("claude", "/tmp/x");
            let mut actual = command.to_string();
            assert!(!inst
                .apply_session_flags(
                    &mut actual,
                    None,
                    None,
                    &super::execution::AgentLaunchContext::host(
                        inst.default_selector_agent(),
                        inst.default_selector_agent()
                            .and_then(|agent| inst.host_agent_command(agent, None))
                            .as_ref()
                    ),
                    &mut inst.conversation_state()
                )
                .unwrap());
            assert_eq!(actual, command);
            assert!(inst.agent_session_id.is_none());
            for (stored, intent) in [
                (Some(sid.to_string()), ResumeIntent::Default),
                (None, ResumeIntent::Use(sid.to_string())),
                (
                    Some("child-session".to_string()),
                    ResumeIntent::Fork {
                        from: sid.to_string(),
                    },
                ),
            ] {
                let mut managed = tool_instance("claude", "/tmp/x");
                managed.agent_session_id = stored;
                managed.resume_intent = intent;
                let error = managed
                    .apply_session_flags(
                        &mut command.to_string(),
                        None,
                        None,
                        &super::execution::AgentLaunchContext::host(
                            None,
                            managed
                                .default_selector_agent()
                                .and_then(|agent| managed.host_agent_command(agent, None))
                                .as_ref(),
                        ),
                        &mut managed.conversation_state(),
                    )
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("already contains native session selector"),
                    "{command}: {error}"
                );
                assert!(error.contains("clear the AoE-managed resume state"));
            }
            // A cleared id isn't AoE's conversation: the command runs as written and the clear
            // still applies, since the selector skips acquisition.
            let mut cleared = tool_instance("claude", "/tmp/x");
            cleared.agent_session_id = Some(sid.to_string());
            cleared.resume_intent = ResumeIntent::Cleared;
            let mut actual = command.to_string();
            assert!(!cleared
                .apply_session_flags(
                    &mut actual,
                    None,
                    None,
                    &super::execution::AgentLaunchContext::host(
                        cleared.default_selector_agent(),
                        cleared
                            .default_selector_agent()
                            .and_then(|agent| cleared.host_agent_command(agent, None))
                            .as_ref()
                    ),
                    &mut cleared.conversation_state()
                )
                .unwrap());
            assert_eq!(actual, command);
            assert!(cleared.agent_session_id.is_none(), "{command}");
        }
    }

    #[test]
    fn codex_selector_requires_subcommand_position_and_resolves_alias() {
        let mut external = tool_instance("codex", "/tmp/x");
        let mut command = "codex resume external".to_string();
        assert!(!external
            .apply_session_flags(
                &mut command,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    external.default_selector_agent(),
                    external
                        .default_selector_agent()
                        .and_then(|agent| external.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut external.conversation_state()
            )
            .unwrap());
        assert_eq!(command, "codex resume external");

        let sid = "11111111-2222-3333-4444-555555555555";
        let mut value_token = tool_instance("codex", "/tmp/x");
        value_token.resume_intent = ResumeIntent::Use(sid.to_string());
        let mut command = "codex --model resume".to_string();
        assert!(value_token
            .apply_session_flags(
                &mut command,
                value_token.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    value_token.default_selector_agent(),
                    value_token
                        .default_selector_agent()
                        .and_then(|agent| value_token.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut value_token.conversation_state()
            )
            .unwrap());
        assert_eq!(command, format!("codex resume {sid} --model resume"));

        const PROFILE: &str = "selector-detect-as-alias";
        let _registry = install_aliases(PROFILE, &[("work-claude", "claude")]);
        let mut alias = Instance::new("alias", "/tmp/x");
        alias.source_profile = PROFILE.to_string();
        alias.tool = "work-claude".to_string();
        alias.command = "claude --resume external".to_string();
        let mut command = alias.command.clone();
        assert!(!alias
            .apply_session_flags(
                &mut command,
                alias.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    alias.default_selector_agent(),
                    alias
                        .default_selector_agent()
                        .and_then(|agent| alias.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut alias.conversation_state()
            )
            .unwrap());
        assert!(alias.agent_session_id.is_none());
    }

    #[test]
    fn terminal_context_resume_matches_emission_constraints() {
        let sid = "44444444-4444-4444-8444-444444444444".to_string();
        let mut inst = tool_instance("claude", "/tmp/context");
        let config = resume_profile_config(&inst.source_profile);
        assert_eq!(
            inst.terminal_context_resume_with_runtime_source(
                || &config,
                || { crate::tmux::SessionExistence::Absent }
            ),
            TerminalContextResume::NoTarget
        );
        assert_eq!(
            inst.terminal_context_resume_with_runtime_source(
                || &config,
                || { crate::tmux::SessionExistence::Present }
            ),
            TerminalContextResume::RuntimeCheckRequired
        );
        assert_eq!(
            inst.terminal_context_resume_with_runtime_source(
                || &config,
                || { crate::tmux::SessionExistence::Unknown }
            ),
            TerminalContextResume::RuntimeCheckRequired
        );
        inst.agent_session_id = Some(sid.clone());
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::RuntimeCheckRequired
        );
        inst.resume_intent = ResumeIntent::Use(sid.clone());
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::Available
        );
        inst.resume_probe_failed_sid = Some(sid.clone());
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::Available
        );
        inst.resume_intent = ResumeIntent::Default;
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::PreviousFailure
        );
        inst.resume_intent = ResumeIntent::Use("bad target".to_string());
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::InvalidTarget
        );
        let mut command = "claude".to_string();
        assert!(inst
            .apply_session_flags(
                &mut command,
                inst.resolved_agent(),
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.default_selector_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut inst.conversation_state()
            )
            .is_err());
        assert_eq!(command, "claude");
        inst.resume_intent = ResumeIntent::Cleared;
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::ForcedFresh
        );
        inst.resume_intent = ResumeIntent::Fork { from: sid.clone() };
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::ForkPending
        );

        inst.tool = "droid".to_string();
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::AgentUnsupported
        );

        let sandbox = Some(test_sandbox("test", None));

        inst.tool = "copilot".to_string();
        inst.sandbox_info = sandbox.clone();
        inst.resume_intent = ResumeIntent::Default;
        for target in [None, Some(sid.clone())] {
            inst.agent_session_id = target;
            assert_eq!(
                inst.terminal_context_resume_cached(),
                TerminalContextResume::SandboxUnsupported,
                "an automatic copilot id must start fresh in a sandbox"
            );
        }
        inst.resume_intent = ResumeIntent::Use(sid.clone());
        assert_eq!(
            inst.terminal_context_resume_cached(),
            TerminalContextResume::Available,
            "a pinned copilot conversation must still be attempted"
        );
        let mut pinned = "copilot".to_string();
        assert!(inst
            .apply_session_flags(
                &mut pinned,
                None,
                None,
                &super::execution::AgentLaunchContext::host(
                    inst.default_selector_agent(),
                    inst.default_selector_agent()
                        .and_then(|agent| inst.host_agent_command(agent, None))
                        .as_ref()
                ),
                &mut inst.conversation_state()
            )
            .unwrap());
        assert_eq!(pinned, format!("copilot --session-id {sid}"));

        for tool in ["kimi", "prime-agent"] {
            inst.tool = tool.to_string();
            inst.sandbox_info = sandbox.clone();
            inst.resume_intent = ResumeIntent::Use(sid.clone());
            inst.agent_session_id = Some(sid.clone());
            assert_eq!(
                inst.terminal_context_resume_cached(),
                TerminalContextResume::Available,
                "{tool} has a private sandbox store to resume from"
            );
        }
    }

    mod verify_on_resume {
        use super::*;
        use crate::session::capture::encode_claude_project_path;
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::time::{Duration, SystemTime};
        use tempfile::{tempdir, TempDir};

        fn claude_home_guard(temp: &TempDir) -> EnvGuard {
            let mut pairs: Vec<(&'static str, PathBuf)> = vec![("HOME", temp.path().to_path_buf())];
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            pairs.push(("XDG_CONFIG_HOME", temp.path().join(".config")));
            pairs.push(("CLAUDE_CONFIG_DIR", temp.path().join(".claude")));
            EnvGuard::set(&pairs)
        }

        /// The transcript probe resolves the existing prefix of the project
        /// path, so a literal `/tmp/...` fixture would be looked up under
        /// `/private/tmp/...` on macOS. Create the directory and hand back its
        /// canonical spelling so the fixture and the probe agree.
        fn canonical_project(temp: &TempDir, name: &str) -> String {
            let dir = temp.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::canonicalize(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        }

        fn write_transcript(claude_home: &Path, project_path: &str, sid: &str, age_secs: u64) {
            let dir = claude_home
                .join("projects")
                .join(encode_claude_project_path(project_path));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("{sid}.jsonl"));
            fs::write(&path, "").unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(
                    fs::FileTimes::new()
                        .set_modified(SystemTime::now() - Duration::from_secs(age_secs)),
                )
                .unwrap();
        }

        /// Default intent: the pane's sidecar outranks the stored id and peer transcripts, and a
        /// host Claude id with no transcript relaunches pinned instead of a doomed `--resume`.
        #[test]
        #[serial]
        fn acquire_reconciles_stored_id_with_sidecar_and_transcript() {
            const A: &str = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
            const B: &str = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";
            const C: &str = "cccccccc-3333-4333-8333-cccccccccccc";
            type Case<'a> = (
                &'a str,
                &'a str,
                bool,
                &'a [(&'a str, u64)],
                Option<&'a str>,
                &'a str,
                &'a str,
                bool,
            );
            let cases: [Case; 7] = [
                (
                    "sidecar rotation supersedes stored",
                    "claude",
                    false,
                    &[(B, 0)],
                    Some(B),
                    A,
                    B,
                    true,
                ),
                (
                    "observed sid without transcript",
                    "claude",
                    false,
                    &[(A, 120)],
                    Some(B),
                    A,
                    B,
                    false,
                ),
                (
                    "stored sid without transcript",
                    "claude",
                    false,
                    &[],
                    None,
                    C,
                    C,
                    false,
                ),
                (
                    "idle transcript still resumes",
                    "claude",
                    false,
                    &[(C, 3600)],
                    None,
                    C,
                    C,
                    true,
                ),
                (
                    "unsupported tool keeps stored id",
                    "cursor",
                    false,
                    &[],
                    None,
                    "stored-cursor-sid",
                    "stored-cursor-sid",
                    true,
                ),
                (
                    "sidecar wins over fresher peer",
                    "claude",
                    false,
                    &[(A, 120), (B, 5)],
                    Some(A),
                    C,
                    A,
                    true,
                ),
                (
                    "sandboxed claude ignores unproven host sidecar",
                    "claude",
                    true,
                    &[(A, 120), (B, 5)],
                    Some(A),
                    C,
                    C,
                    true,
                ),
            ];
            for (label, tool, sandboxed, transcripts, sidecar, stored, want_sid, want_existing) in
                cases
            {
                let temp = tempdir().unwrap();
                let _home = claude_home_guard(&temp);
                let (_hooks, _base, _hook_temp) = crate::hooks::test_support::BaseGuard::ready();
                let project_path = canonical_project(&temp, "aoe-test-verify-on-resume");
                for (sid, age) in transcripts {
                    write_transcript(&temp.path().join(".claude"), &project_path, sid, *age);
                }
                let mut inst = tool_instance(tool, &project_path);
                inst.agent_session_id = Some(stored.to_string());
                if sandboxed {
                    inst.sandbox_info = Some(test_sandbox("verify-sandbox", None));
                }
                let dir = sidecar.map(|sid| write_sidecar(&inst.id, sid));
                let acquired = inst.acquire_session_id(
                    None,
                    &super::execution::AgentLaunchContext::host(
                        inst.default_selector_agent(),
                        inst.default_selector_agent()
                            .and_then(|agent| inst.host_agent_command(agent, None))
                            .as_ref(),
                    ),
                );
                if let Some(dir) = dir {
                    fs::remove_dir_all(dir).ok();
                }
                assert_eq!(
                    (acquired.0, acquired.1),
                    (Some(want_sid.to_string()), want_existing),
                    "{label}"
                );
                assert_eq!(inst.agent_session_id.as_deref(), Some(want_sid), "{label}");
            }
        }

        #[test]
        #[serial]
        fn idle_sidecar_still_overrides_stored_identity() {
            let temp = tempdir().unwrap();
            let _guard = claude_home_guard(&temp);
            let mut inst = Instance::new("idle-sidecar", "/tmp/idle-sidecar");
            inst.tool = "claude".to_string();
            inst.agent_session_id = Some("stored-old".to_string());
            inst.resume_intent = ResumeIntent::Default;

            let dir = super::write_sidecar(&inst.id, "published-new");
            let stale = SystemTime::now() - Duration::from_secs(10 * 60);
            std::fs::File::options()
                .write(true)
                .open(dir.join("session_id"))
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(stale))
                .unwrap();

            assert_eq!(
                inst.capture_freshest_conversation()
                    .map(|observation| observation.sid)
                    .as_deref(),
                Some("published-new")
            );
            std::fs::remove_dir_all(dir).ok();
        }

        /// Same-cwd sessions in profiles with different `CLAUDE_CONFIG_DIR`s each resume their
        /// own conversation, and a `before_session`-minted value wins over the profile's (#3399).
        #[test]
        #[serial]
        fn same_cwd_sessions_resume_their_own_profile_scoped_conversation() {
            let temp = tempdir().unwrap();
            let _guard = claude_home_guard(&temp);
            let project_path = canonical_project(&temp, "aoe-test-3399-shared-cwd");
            let cases = [
                ("aoe-3399-personal", "11111111-1111-4111-8111-111111111111"),
                ("aoe-3399-work", "22222222-2222-4222-8222-222222222222"),
            ];
            let home_for = |profile: &str| temp.path().join(format!(".claude-{profile}"));
            for (profile, sid) in cases {
                write_transcript(&home_for(profile), &project_path, sid, 3600);
                let config_path = crate::session::get_profile_dir_path(profile)
                    .unwrap()
                    .join("config.toml");
                fs::create_dir_all(config_path.parent().unwrap()).unwrap();
                let config = format!(
                    "environment = [\"CLAUDE_CONFIG_DIR={}\"]\n",
                    home_for(profile).display()
                );
                fs::write(&config_path, config).unwrap();
            }
            let acquire = |profile: &str, sid: &str, minted: Option<&str>| {
                let mut inst = tool_instance("claude", &project_path);
                inst.source_profile = profile.to_string();
                inst.agent_session_id = Some(sid.to_string());
                inst.pending_host_env = minted
                    .map(|p| {
                        vec![(
                            "CLAUDE_CONFIG_DIR".to_string(),
                            home_for(p).to_string_lossy().into_owned(),
                        )]
                    })
                    .unwrap_or_default();
                let (sid, existing, _) = inst.acquire_session_id(
                    None,
                    &super::execution::AgentLaunchContext::host(
                        inst.default_selector_agent(),
                        inst.default_selector_agent()
                            .and_then(|agent| inst.host_agent_command(agent, None))
                            .as_ref(),
                    ),
                );
                (sid, existing)
            };
            for (profile, sid) in cases {
                assert_eq!(
                    acquire(profile, sid, None),
                    (Some(sid.to_string()), true),
                    "{profile}"
                );
            }
            let (shadowed, (minted, other_sid)) = (cases[0].0, cases[1]);
            assert_eq!(
                acquire(shadowed, other_sid, Some(minted)),
                (Some(other_sid.to_string()), true)
            );
        }

        #[test]
        fn pi_fresh_launch_pins_the_minted_id() {
            let pinned = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
            let mut inst = tool_instance("pi", "/tmp/pi-fresh");
            let acquired = inst.acquire_session_id_with(None, &|_| Some(pinned.to_string()));
            assert_eq!(acquired, (Some(pinned.to_string()), false));
            assert_eq!(inst.agent_session_id.as_deref(), Some(pinned));
            assert_eq!(
                build_resume_flags(crate::agents::get_agent("pi"), pinned, false),
                format!("--session-id {pinned}")
            );

            let mut unpinnable = tool_instance("pi", "/tmp/pi-fresh");
            assert_eq!(
                unpinnable.acquire_session_id_with(None, &|_| None),
                (None, false)
            );
            assert_eq!(unpinnable.agent_session_id, None);
        }
    }
}
