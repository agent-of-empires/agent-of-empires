//! Reconciling one in-memory `Instance` against another: peer writes,
//! runtime reloads, TUI edits, and tool swaps.

use super::*;

impl Instance {
    pub fn inherit_runtime(&mut self, mut prior: Self, preserve_errors: bool) {
        if preserve_errors {
            self.last_error = prior.last_error.take();
            self.last_error_check = prior.last_error_check;
            self.last_error_evidence = prior.last_error_evidence.filter(|evidence| {
                evidence.generation
                    == Some(ErrorEvidenceGeneration::TerminalLifecycle(
                        self.lifecycle_generation,
                    ))
            });
        }
        self.live_status_baseline = prior.live_status_baseline;
        self.ever_confirmed_present = prior.ever_confirmed_present;
        self.unknown_since = prior.unknown_since;
        self.detection = prior.detection;
        self.settle_mode(prior.agent_mode.take(), ModeEvidence::Kept { pane: None });
        // The evidence describes the prior status; a skipped capture would keep this row's.
        if self.status != prior.status {
            self.detection.captured_at = None;
        }
        self.pane_dead_observed = prior.pane_dead_observed;
        self.agent_pane = std::mem::take(&mut prior.agent_pane);
        self.auxiliary = std::mem::take(&mut prior.auxiliary);
        self.capture_poller.adopt_reload(
            &prior.capture_poller,
            prior.held(),
            Held::new(&self.tool, self.active_execution.as_ref()),
            Unserved::Stop,
        );
        self.inherit_process_fields(prior);
    }

    /// A tmux status refresh is not a new launch: keep compatible repair pacing.
    pub fn inherit_process_runtime_from_reload(&mut self, prior: Self) {
        self.capture_poller.adopt_reload(
            &prior.capture_poller,
            prior.held(),
            Held::new(&self.tool, self.active_execution.as_ref()),
            Unserved::Stop,
        );
        self.inherit_process_fields(prior);
    }

    /// Keep launch-owned process state without replacing a fresh status observation.
    pub fn inherit_process_runtime(&mut self, prior: Self) {
        self.capture_poller.adopt_relaunch(
            &prior.capture_poller,
            prior.held(),
            prior.last_start_time != self.last_start_time,
            Held::new(&self.tool, self.active_execution.as_ref()),
        );
        self.inherit_process_fields(prior);
    }

    fn inherit_process_fields(&mut self, prior: Self) {
        // An error that could not be written to disk survives the reload that
        // re-reads the row without it, for the same turn of the same launch.
        if self.lifecycle_generation == prior.lifecycle_generation {
            if let (Some(fresh), Some(previous)) = (
                self.pending_initial_turn.as_mut(),
                prior.pending_initial_turn.as_ref(),
            ) {
                if fresh.error.is_none() && fresh.key() == previous.key() {
                    fresh.error = previous.error.clone();
                    fresh.error_code = previous.error_code.clone();
                }
            }
        }
        self.inherit_acp_load_capability(&prior);
        self.last_start_time = prior.last_start_time;
        self.retroactive_capture_excludes = prior.retroactive_capture_excludes;
        self.force_fresh_next_launch = prior.force_fresh_next_launch;
        // Launch-scoped: the launch sets these after its merge, and a launch that ran clears
        // them on the row it adopts, so only the launch that still owes a prompt carries them.
        self.extra_args_delivered_turns = prior.extra_args_delivered_turns;
        self.replaced_extra_args = prior.replaced_extra_args;
        self.command_delivered_turns = prior.command_delivered_turns;
        self.replaced_command = prior.replaced_command;
        self.launch_created_pane = prior.launch_created_pane;
        self.recovered_fork_child = prior.recovered_fork_child;
        self.pending_host_env = prior.pending_host_env;
        self.launch_admission = prior.launch_admission;
        self.before_start_minted_for_launch = prior.before_start_minted_for_launch;
        self.pi_extension_launched = prior.pi_extension_launched;
        self.identity_publisher_launched = prior.identity_publisher_launched;
        self.checked_hook_root = prior.checked_hook_root;
        self.file_watch = self.file_watch.take().or(prior.file_watch);
        if let (Some(fresh), Some(previous)) = (self.sandbox_info.as_mut(), prior.sandbox_info) {
            fresh.before_start_env = previous.before_start_env;
            // The live container's workdir outranks a stale persisted pin (#4806).
            if fresh.container_name == previous.container_name
                && (fresh.container_id.is_none() || fresh.container_id == previous.container_id)
                && previous.container_workdir.is_some()
            {
                fresh.container_workdir = previous.container_workdir;
            }
        }
    }

    fn inherit_acp_load_capability(&mut self, previous: &Self) {
        self.acp_load_session_capable = if self.is_structured() && previous.is_structured() {
            previous.acp_load_session_capable
        } else {
            None
        };
    }

    /// Mutates launch-owned state. A strictly newer lifecycle generation also
    /// imports its status timestamps, capture floor, and error snapshot as one unit.
    pub fn merge_post_start(&mut self, src: &Self) {
        if src.lifecycle_generation < self.lifecycle_generation {
            return;
        }
        if src.lifecycle_generation > self.lifecycle_generation {
            self.idle_entered_at = src.idle_entered_at;
            self.last_accessed_at = src.last_accessed_at;
            self.last_error = src.last_error.clone();
            self.last_idle_at = self.last_idle_at.max(src.last_idle_at);
            self.last_error_check = src.last_error_check;
            self.last_error_evidence = src.last_error_evidence;
        }
        self.lifecycle_generation = src.lifecycle_generation;
        self.status = src.status;
        // A launch decided before a peer archived the row reports a pane
        // the archive tore down.
        if self.is_archived() {
            self.settle_archived_status();
        }
        self.sandbox_info = src.sandbox_info.clone();
        self.capture_started_at = src.capture_started_at;
        self.launch_executable = src.launch_executable.clone();
        self.launched_startup_turns = src.launched_startup_turns.clone();
        self.launch_declaration = src.launch_declaration.clone();
        self.host_terminal_takeover_owner
            .clone_from(&src.host_terminal_takeover_owner);
        self.sandbox_launch.clone_from(&src.sandbox_launch);
    }

    /// Same fields as `merge_post_start`. Resume-probe failure markers are
    /// copied only when the sid still matches so peer poller writes that land
    /// between phase 2 and phase 3 of the restart remain authoritative.
    pub fn merge_post_restart(&mut self, src: &Self) {
        if src.lifecycle_generation < self.lifecycle_generation {
            return;
        }
        self.merge_post_start(src);
        if self.agent_session_id == src.agent_session_id {
            self.resume_probe_failed_sid = src.resume_probe_failed_sid.clone();
        }
    }

    pub fn merge_post_restart_with_baseline(&mut self, before: &Self, src: &Self) {
        if src.lifecycle_generation < self.lifecycle_generation {
            return;
        }
        // A relaunch snapshot describes the agent it launched. A swap moves neither the lifecycle
        // counter nor the capture generation, so nothing else would keep this stale snapshot's
        // execution, and the row's capture would then be resolved from the wrong agent.
        if src.tool != self.tool {
            return;
        }
        self.merge_post_start(src);
        let generation_can_merge = self.omp_capture_generation == before.omp_capture_generation
            || self.omp_capture_generation == src.omp_capture_generation;
        self.lifecycle_generation = src.lifecycle_generation;
        let conversation_unchanged = before.conversation_state().matches(self);
        let marker_unchanged = self.resume_probe_failed_sid == before.resume_probe_failed_sid;

        if generation_can_merge {
            self.omp_capture_generation = src.omp_capture_generation.clone();
            if conversation_unchanged {
                self.adopt_conversation_state(src.conversation_state());
            } else {
                // The pane is the relaunch's whatever became of the conversation.
                self.adopt_active_execution(src);
            }
        }
        self.capture_poller.adopt_relaunch(
            &src.capture_poller,
            src.held(),
            src.last_start_time != before.last_start_time,
            Held::new(&self.tool, self.active_execution.as_ref()),
        );
        if generation_can_merge && marker_unchanged && self.agent_session_id == src.agent_session_id
        {
            self.resume_probe_failed_sid = src.resume_probe_failed_sid.clone();
        }
    }

    /// Preserve runtime observations; newer lifecycle state owns status and pane liveness.
    /// A purge reservation retains its in-memory Deleting overlay.
    pub fn merge_runtime_from_reload(&mut self, previous: &Self) {
        self.agent_pane.clone_from(&previous.agent_pane);
        self.auxiliary.clone_from(&previous.auxiliary);
        let purge_in_flight = previous.status == Status::Deleting
            && self.lifecycle_reservation_is_owned(
                LifecycleOperation::Purge,
                self.lifecycle_generation,
            );
        if self.lifecycle_generation <= previous.lifecycle_generation || purge_in_flight {
            self.status = previous.status;
            self.idle_entered_at = previous.idle_entered_at;
            self.live_status_baseline = previous.live_status_baseline;
            self.pane_dead_observed = previous.pane_dead_observed;
        }
        // Storage does not contain detection proposals or runtime diagnostics.
        self.ever_confirmed_present = previous.ever_confirmed_present;
        self.unknown_since = previous.unknown_since;
        self.detection = previous.detection;
        self.settle_mode(
            previous.agent_mode.clone(),
            ModeEvidence::Kept { pane: None },
        );
        self.last_error = previous.last_error.clone();
        self.last_error_check = previous.last_error_check;
        self.last_error_evidence = previous.last_error_evidence.filter(|evidence| {
            evidence.generation
                == Some(ErrorEvidenceGeneration::TerminalLifecycle(
                    self.lifecycle_generation,
                ))
        });
        self.last_start_time = previous.last_start_time;
        self.plugin_revival_pending = previous.plugin_revival_pending;
        self.first_turn_handoff = previous.first_turn_handoff.clone();
        self.first_turn_handoff_baseline = None;
        self.capture_poller.adopt_reload(
            &previous.capture_poller,
            previous.held(),
            Held::new(&self.tool, self.active_execution.as_ref()),
            Unserved::Stop,
        );
        self.inherit_acp_load_capability(previous);
    }

    /// Carry live launch and polling state across a committed profile move.
    /// Keep reload and move merging aligned when adding runtime-only fields.
    pub fn merge_runtime_for_profile_move(&mut self, previous: &Self) {
        self.merge_runtime_from_reload(previous);
        self.live_status_baseline = previous.live_status_baseline;
        self.ever_confirmed_present = previous.ever_confirmed_present;
        self.unknown_since = previous.unknown_since;
        self.pane_dead_observed = previous.pane_dead_observed;
        self.force_fresh_next_launch = previous.force_fresh_next_launch;
        self.pending_host_env = previous.pending_host_env.clone();
        self.file_watch = previous.file_watch.clone();
        if let (Some(reloaded_sandbox), Some(runtime_sandbox)) =
            (self.sandbox_info.as_mut(), previous.sandbox_info.as_ref())
        {
            reloaded_sandbox.before_start_env = runtime_sandbox.before_start_env.clone();
        }
    }

    /// Splice TUI-mirrored, persisted fields from `src` onto `self`. Used by
    /// `HomeView::save` for fields the TUI is the canonical disk writer of
    /// (the daemon's `status_poll_loop` keeps these in memory only). The
    /// server's `send_message` respawn briefly writes `status` via
    /// `apply_post_restart_sync`; the resulting transient mis-paint
    /// converges on the next `status_poll` tick.
    /// User-action fields (archived/pinned/snoozed/title/group_path/...)
    /// are NOT here; they go through `apply_user_action` per-action so peer
    /// writers (CLI) cannot be clobbered by a stale TUI snapshot.
    pub fn merge_from_tui(&mut self, src: &Self) {
        if src.lifecycle_generation >= self.lifecycle_generation {
            self.lifecycle_generation = src.lifecycle_generation;
            self.status = src.status;
            self.last_accessed_at = self.last_accessed_at.max(src.last_accessed_at);
            self.idle_entered_at = src.idle_entered_at;
            self.last_idle_at = self.last_idle_at.max(src.last_idle_at);
            // A snapshot taken before a peer archived the row carries a
            // pre-archive observation of a pane that no longer exists.
            if self.is_archived() {
                self.settle_archived_status();
            }
        }
        // Apply changed launch configuration without overwriting concurrent runtime state.
        self.tool = src.tool.clone();
        self.command = src.command.clone();
        self.extra_args = src.extra_args.clone();
    }

    /// Run `new_tool` in terminal view with a fresh conversation after a
    /// structured view agent switch.
    pub(crate) fn rebind_terminal_tool_fresh(&mut self, new_tool: &str) {
        self.capture_poller.clear();
        self.adopt_tool(new_tool);
        self.command.clear();
        self.extra_args.clear();
        self.set_agent_conversation(None, None, None);
        self.resume_intent = ResumeIntent::Default;
        self.resume_binding = None;
        self.active_execution = None;
        self.sandbox_launch = None;
        self.terminal_rebind_pending = false;
    }

    /// Rebind a row with a pending agent switch to its destination Terminal tool and launch
    /// configuration, as retirement does.
    pub fn rebind_for_terminal_launch(&mut self) -> Result<(), LifecycleReservationError> {
        let tool = self
            .agent_name
            .as_deref()
            .and_then(crate::agents::terminal_tool_for_acp_agent)
            .ok_or(LifecycleReservationError::Superseded)?;
        self.rebind_terminal_tool_fresh(tool);
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &self.source_profile,
            self.repo_config_path(),
        );
        let yolo = self.yolo_mode;
        crate::session::builder::apply_agent_launch_config(
            self,
            &config.session,
            "",
            "",
            Some(yolo),
        );
        Ok(())
    }

    /// [`Self::swap_tool`] for a row whose `agent_name` may still launch another account
    /// (`launched`). Parking the row's own tool then files the conversation under the account
    /// that holds it, and drops that name.
    pub fn swap_tool_from(&mut self, new_tool: &str, launched: bool) {
        if launched && new_tool == self.tool {
            // Left in place, so the park below needs no config to see the account owns itself.
            if let Some(account) = self.agent_name.clone() {
                // The link belongs to the tool being renamed, so park it first.
                self.park_agent_switch_link();
                self.tool = account;
            }
        }
        self.swap_tool(new_tool);
    }

    /// Switch tools, parking completed conversations per tool.
    /// Pending forks retain their target for launch-time namespace validation.
    pub fn swap_tool(&mut self, new_tool: &str) {
        if self.tool != new_tool {
            // A poller belongs to the agent that produced it. The row is about to drop the
            // execution, and nothing the old poller watches is the new agent's, so an execution
            // comparison cannot decide this one.
            self.capture_poller.clear();
        }
        if new_tool == self.tool {
            return;
        }
        let (mut owner, mut rebind_pending) = (None, false);
        if !matches!(self.resume_intent, ResumeIntent::Fork { .. }) {
            // Before the outgoing park, so the row's own ids win over the link's.
            self.park_agent_switch_link();
            let agent_name = self.agent_name.take();
            let mut outgoing = PriorToolSession {
                agent_session_id: self.agent_session_id.take(),
                agent_session_binding: self.agent_session_binding.take(),
                pi_session_path: self.pi_session_path.take(),
                acp_session_id: self.acp_session_id.take(),
                ..Default::default()
            };
            if !outgoing.is_empty() {
                // Ids a Terminal row captured belong to its tool.
                if self.is_structured() {
                    let owner = self.spawned_acp_agent(&self.effective_profile(), agent_name);
                    // A rebind moves the row to another tool, and the Terminal handoff stays
                    // stuck on a flag that cannot.
                    outgoing.terminal_rebind_pending =
                        self.terminal_rebind_pending && owner != self.tool;
                    outgoing.agent_name =
                        Some(owner).filter(|owner| !tool_names_agent(&self.tool, owner));
                } else if outgoing.acp_session_id.is_some() {
                    // Came back with its owner, which the tool alone may not name.
                    outgoing.agent_name = agent_name.filter(|name| *name == self.tool);
                }
                if !self.is_structured() && outgoing.acp_session_id.is_none() {
                    if let Some(parked) = self
                        .prior_tool_session_ids
                        .get_mut(&self.tool)
                        .filter(|parked| parked.agent_name.is_some())
                    {
                        // A Terminal return consumed only the native lane.
                        outgoing.acp_session_id = parked.acp_session_id.take();
                        outgoing.agent_name = parked.agent_name.take();
                        outgoing.terminal_rebind_pending = parked.terminal_rebind_pending;
                    }
                }
                self.prior_tool_session_ids
                    .insert(self.tool.clone(), outgoing);
            }
            let owned = self
                .prior_tool_session_ids
                .get(new_tool)
                .is_some_and(|parked| {
                    parked
                        .agent_name
                        .as_deref()
                        .is_some_and(|name| name != new_tool)
                });
            let restored = if owned && !self.is_structured() {
                // The ACP owner says nothing about the native ids. They are the tool's own
                // unless their binding names another agent.
                let foreign = self.prior_tool_session_ids[new_tool]
                    .agent_session_binding
                    .as_ref()
                    .and_then(|binding| binding.execution.as_ref())
                    // A plugin-declared agent binds under its tool's name.
                    .filter(|execution| execution.agent != new_tool)
                    .is_some_and(|execution| {
                        let native = crate::agents::native_definition(new_tool).or_else(|| {
                            let config =
                                crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                                    &self.effective_profile(),
                                    self.repo_config_path(),
                                );
                            Self::execution_agent_for(
                                new_tool,
                                &config.session.resolve_tool_command(new_tool),
                                &config.session,
                            )
                            .ok()
                        });
                        native.is_none_or(|agent| agent.name != execution.agent)
                    });
                if foreign {
                    PriorToolSession::default()
                } else {
                    let parked = self.prior_tool_session_ids.get_mut(new_tool).unwrap();
                    PriorToolSession {
                        agent_session_id: parked.agent_session_id.take(),
                        agent_session_binding: parked.agent_session_binding.take(),
                        pi_session_path: parked.pi_session_path.take(),
                        ..Default::default()
                    }
                }
            } else {
                self.prior_tool_session_ids
                    .remove(new_tool)
                    .unwrap_or_default()
            };
            self.set_agent_conversation(
                restored.agent_session_id,
                restored.agent_session_binding,
                restored.pi_session_path,
            );
            self.acp_session_id = restored.acp_session_id;
            (owner, rebind_pending) = (restored.agent_name, restored.terminal_rebind_pending);
            self.resume_intent = ResumeIntent::Default;
            self.resume_binding = None;
        }
        self.adopt_tool(new_tool);

        self.acp_load_session_capable = None;
        self.resume_probe_failed_sid = None;
        self.active_execution = None;
        // Both name a launch of the outgoing tool, which says nothing about a restored conversation.
        self.unwritten_pin = None;
        self.launch_declaration = None;
        self.sandbox_launch = None;
        self.acp_effort = None;
        self.acp_model_config.clear();
        self.agent_model = None;
        self.agent_provider = None;
        self.import_pending = None;
        self.fork_pending = None;

        self.terminal_rebind_pending = rebind_pending;
        // An agent the row picks anyway must not become a fixed choice. A rebind needs the name.
        self.agent_name = owner.filter(|name| {
            if *name == self.tool {
                !tool_names_agent(&self.tool, name)
            } else {
                rebind_pending || *name != self.spawned_acp_agent(&self.effective_profile(), None)
            }
        });
    }

    /// The agent a structured spawn of this row picks under `profile`. An inherited or default
    /// pick is not in `agent_name`.
    pub fn spawned_acp_agent(&self, profile: &str, agent_name: Option<String>) -> String {
        if let Some(name) = agent_name.filter(|name| !name.is_empty()) {
            return name;
        }
        let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            profile,
            self.repo_config_path(),
        );
        crate::acp::pick_acp_agent_name(
            &crate::acp::AgentRegistry::with_defaults(),
            &config.session,
            &config.acp,
            &self.tool,
            None,
        )
    }

    /// Move this row to a different `tool` that runs the SAME agent on another
    /// account, keeping the conversation rather than parking it.
    ///
    /// Everything [`Self::swap_tool`] clears is cleared because it names
    /// something in the outgoing agent's namespace: a session id, a model, an
    /// effort vocabulary, a structured-view agent. None of that changes when
    /// only the account does, so all of it survives, except an `agent_name`
    /// naming the outgoing account, which would keep launching it. A swap to the tool the row
    /// already has repairs a row whose `agent_name` names another account. What the incoming account
    /// lacks is the transcript itself, which
    /// [`crate::session::conversation_carry`] copies into its config root.
    ///
    /// The entry parked under `new_tool` by an earlier swap is dropped: the
    /// row's live conversation for that tool is now the carried one, and
    /// leaving the old id behind would let a later swap back restore a
    /// conversation this session has moved on from.
    ///
    /// Persistence has the same contract as [`Self::swap_tool`]: the caller
    /// writes the result to disk, or `reconcile_from_disk` reverts it.
    pub(crate) fn swap_account(&mut self, new_tool: &str) {
        self.swap_account_from(new_tool, false);
    }

    /// `Self::swap_account` for a row whose `agent_name` may still launch another account of
    /// the agent (`launched`, as [`crate::session::conversation_carry::launched_account`]
    /// decides from the configuration). That name goes, unless it is the incoming tool itself.
    pub fn swap_account_from(&mut self, new_tool: &str, launched: bool) {
        if self.agent_name.as_deref() == Some(self.tool.as_str())
            || (launched && self.agent_name.as_deref() != Some(new_tool))
        {
            self.agent_name = None;
        }
        if new_tool == self.tool {
            if launched {
                self.resume_probe_failed_sid = None;
                self.acp_load_session_capable = None;
            }
            return;
        }
        self.adopt_tool(new_tool);
        self.prior_tool_session_ids.remove(new_tool);
        // A carried transcript permits a new probe under the selected account.
        self.resume_probe_failed_sid = None;
        self.acp_load_session_capable = None;
    }

    /// Drop the agent switch link, parking any ids it holds under the current tool: after an
    /// unfinished switch it is their only copy. They replace an older parked entry.
    pub fn park_agent_switch_link(&mut self) {
        let Some(link) = self.agent_switch_undo.take() else {
            return;
        };
        if link.acp_session_id.is_none()
            && link.agent_session_id.is_none()
            && link.agent_session_binding.is_none()
            && link.pi_session_path.is_none()
        {
            return;
        }
        // `agent` is resolved; `agent_name` is unset for an inherited or default pick.
        let terminal_rebind_pending =
            link.terminal_rebind_pending && !link.agent.is_empty() && link.agent != self.tool;
        let agent_name =
            Some(link.agent).filter(|name| !name.is_empty() && !tool_names_agent(&self.tool, name));
        let parked = PriorToolSession {
            agent_session_id: link.agent_session_id,
            agent_session_binding: link.agent_session_binding,
            pi_session_path: link.pi_session_path,
            acp_session_id: link.acp_session_id,
            terminal_rebind_pending,
            agent_name,
        };
        self.prior_tool_session_ids
            .insert(self.tool.clone(), parked);
    }

    /// Take on `new_tool`'s identity: the name plus the `agent_detect_as`
    /// alias resolved for it.
    ///
    /// The alias is resolved per-tool, so the outgoing tool's answer cannot
    /// survive: kept, it points `resolved_agent` at the wrong built-in
    /// outright (a `codex-personal` -> `claude-personal` swap would keep
    /// detecting as codex); cleared, the row lands in the same
    /// empty-`detect_as` state a session built before its tool joined
    /// `[session.agent_detect_as]` does. Re-resolve against the same
    /// process-global registry `effective_detect_as` reads, so this stays a
    /// lookup rather than a config load, and the row ends up exactly as if it
    /// had been built on the new tool.
    fn adopt_tool(&mut self, new_tool: &str) {
        self.park_agent_switch_link();
        self.tool = new_tool.to_string();
        self.detect_as =
            tmux::status_rules::effective_detect_as(&self.source_profile, new_tool, "")
                .into_owned();
    }

    /// Apply a passively-detected status transition to a disk row. Touches
    /// the same three fields as [`Self::merge_from_tui`] (`status`,
    /// `idle_entered_at`, `last_accessed_at`); the real distinction is the
    /// API shape (a minimal [`PassiveStatusPatch`] rather than a full
    /// `Self`) and the merge policy on `last_accessed_at`: `merge_from_tui`
    /// takes the monotone max, this drops the incoming `last_accessed_at`
    /// outright when disk already has a strictly newer one, so a
    /// poller-produced patch loses to a newer explicit user touch instead of
    /// racing it.
    ///
    /// `status`/`idle_entered_at` apply independently of timestamp only while
    /// the patch's lifecycle generation is current. This prevents an old pane
    /// poll from repainting a newer Stop/Restart/Archive commit.
    ///
    /// The `>=` guard on `last_accessed_at` compares `crate::time::Timestamp::now()`
    /// values, which delegate to `SystemTime::now()` (wall clock, not
    /// monotonic). Under an NTP rewind, a genuinely newer live observation
    /// stamped after the rewind can compare less than a value stamped
    /// before it and be silently dropped. Best-effort monotone, not a hard
    /// guarantee; the next poll tick converges regardless.
    ///
    /// A `last_accessed_at` older-or-equal to disk is silently dropped
    /// (the `>=` guard) with a `session.store` debug log at drop time,
    /// while `status` and `idle_entered_at` still apply unconditionally.
    /// Callers relying on the observable `last_accessed_at` change must
    /// re-read the field after `merge_passive_status_patch` returns.
    pub fn merge_passive_status_patch(&mut self, id: &str, patch: &PassiveStatusPatch) {
        if patch.lifecycle_generation < self.lifecycle_generation {
            tracing::debug!(
                target: "session.store",
                session_id = %id,
                patch_generation = patch.lifecycle_generation,
                disk_generation = self.lifecycle_generation,
                "dropped passive status patch from an older lifecycle generation"
            );
            return;
        }
        self.lifecycle_generation = patch.lifecycle_generation;
        self.status = patch.status;
        self.set_idle_entry(patch.idle_entered_at);
        // Ignore pane observations captured before a concurrent archive.
        if self.is_archived() {
            self.settle_archived_status();
        }
        let Some(incoming) = patch.last_accessed_at else {
            return;
        };
        if self.last_accessed_at.is_some_and(|disk| disk >= incoming) {
            tracing::debug!(
                target: "session.store",
                session_id = %id,
                disk_ts = ?self.last_accessed_at,
                patch_ts = %incoming,
                "dropped passive status patch's last_accessed_at as a no-op (disk value is at least as recent; status/idle_entered_at still applied)"
            );
            return;
        }
        self.last_accessed_at = Some(incoming);
    }

    /// Merge the complete user-requested delta for a cross-profile move while
    /// preserving unrelated fields refreshed by a peer after `pre` was read.
    /// A tool change is one atomic state transition: the tool name and every
    /// conversation field staged by `swap_tool` must travel together.
    /// `account_swap` says the tool change keeps the same agent and changes
    /// only which account it runs as, so the conversation travels with the row
    /// instead of being parked (#4030). The caller classifies it, rather than
    /// this deciding for itself, so the row that lands matches the swap the
    /// restart already planned its transcript copy for.
    pub(crate) fn merge_profile_move_diff(&mut self, pre: &Self, post: &Self, account_swap: bool) {
        self.merge_profile_move_user_action_diff(pre, post);
        if pre.tool != post.tool {
            // Apply the requested transition to the freshly locked disk row.
            // The TUI post snapshot can carry parked session ids captured
            // before a poller or peer refreshed the durable conversation state.
            if account_swap {
                self.swap_account(&post.tool);
            } else {
                self.swap_tool(&post.tool);
            }
        }
        splice(&mut self.command, &pre.command, &post.command);
        splice(&mut self.extra_args, &pre.extra_args, &post.extra_args);
    }

    /// Per-field-conditional splice: copy `post.X` onto `self.X` only when
    /// `pre.X != post.X`. Peer writes to fields the mutation did not touch
    /// survive even when the field is in the user-action set.
    /// `last_accessed_at` is monotone-max (no diff guard).
    /// `source_profile` is excluded from this splice. Same-profile actions call
    /// this directly; cross-profile moves use `merge_profile_move_user_action_diff`
    /// and assign `source_profile` separately in the storage transaction.
    /// Post-splice rules enforce the same cross-field invariants the
    /// per-mutation methods enforce (archive XOR pin, touch unarchives)
    /// so concurrent peer writes cannot violate them.
    pub fn merge_user_action_diff(&mut self, pre: &Self, post: &Self) {
        debug_assert_eq!(
            pre.source_profile, post.source_profile,
            "apply_user_action must not change source_profile; cross-profile moves go through mutate_instance"
        );
        self.merge_profile_move_user_action_diff(pre, post);
    }

    /// Merge the user-action delta for a locked profile-move candidate.
    /// Profile reassignment remains exclusively owned by the storage transaction.
    pub(crate) fn merge_profile_move_user_action_diff(&mut self, pre: &Self, post: &Self) {
        if pre.title != post.title {
            self.title = post.title.clone();
        }
        if pre.group_path != post.group_path {
            self.group_path = post.group_path.clone();
        }
        if pre.archived_at != post.archived_at {
            self.archived_at = post.archived_at;
        }
        if pre.ignored_at != post.ignored_at {
            self.ignored_at = post.ignored_at;
        }
        if pre.hidden_at != post.hidden_at {
            self.hidden_at = post.hidden_at;
        }
        if pre.snoozed_until != post.snoozed_until {
            self.snoozed_until = post.snoozed_until;
        }
        if pre.unused_reset_at != post.unused_reset_at {
            self.unused_reset_at = post.unused_reset_at;
        }
        if pre.pinned_at != post.pinned_at {
            self.pinned_at = post.pinned_at;
        }
        if pre.account_pinned != post.account_pinned {
            self.account_pinned = post.account_pinned;
        }
        if pre.trashed_at != post.trashed_at || pre.trash_lifecycle_id != post.trash_lifecycle_id {
            self.trashed_at = post.trashed_at;
            self.trash_lifecycle_id = post.trash_lifecycle_id.clone();
            self.failed_purge = None;
        }
        if pre.pre_trash_project_path != post.pre_trash_project_path {
            self.pre_trash_project_path = post.pre_trash_project_path.clone();
        }
        if pre.unread != post.unread {
            self.unread = post.unread;
        }
        // The override and its generation move together, from the same row.
        if pre.base_branch_override != post.base_branch_override
            || pre.diff_base_generation != post.diff_base_generation
        {
            self.base_branch_override = post.base_branch_override.clone();
            self.diff_base_generation = post.diff_base_generation;
        }
        // Worktree workdir edit (move dir / rename branch) mutates these two;
        // both the TUI and the CLI can write them, so they go through the
        // same conditional-diff path as the triage fields. See #1723.
        if pre.project_path != post.project_path {
            self.project_path = post.project_path.clone();
        }
        if pre.worktree_info != post.worktree_info {
            self.worktree_info = post.worktree_info.clone();
        }
        // `workspace_info` deliberately has NO arm. Attaching a project (#3103)
        // converts the session into a workspace, but it does that through
        // `Storage::update` (which takes both lock layers) rather than through a
        // user-action diff, so the value on disk is already authoritative here.
        // Assigning `post`'s copy would let a stale TUI snapshot clobber a
        // conversion a peer landed between the `pre` snapshot and this merge.
        // `status` deliberately has no arm. It is runtime state, not user
        // intent; copying it from a stale TUI snapshot could overwrite a
        // lifecycle transition loaded under the storage lock.
        // Lifecycle ownership is intentionally never spliced from a TUI
        // snapshot. Only transition code holding the per-instance flock may
        // mutate the durable reservation and generation.
        self.last_accessed_at = self.last_accessed_at.max(post.last_accessed_at);

        let archived_changed = pre.archived_at != post.archived_at;
        let ignored_changed = pre.ignored_at != post.ignored_at;
        let snoozed_changed = pre.snoozed_until != post.snoozed_until;
        let pinned_changed = pre.pinned_at != post.pinned_at;
        let hidden_changed = pre.hidden_at != post.hidden_at;
        // Touch is an event invariant: any advance of last_accessed_at
        // (TUI-side or peer-side) dethrones a concurrent archive.
        let touched = self.last_accessed_at > pre.last_accessed_at;

        // archive(): archived=Some => ignored=None, snoozed=None, pinned=None
        if archived_changed && post.archived_at.is_some() {
            self.ignored_at = None;
            self.snoozed_until = None;
            self.pinned_at = None;
        }
        // snooze(): snoozed=Some => ignored=None, pinned=None.
        if snoozed_changed && post.snoozed_until.is_some() {
            self.ignored_at = None;
            self.pinned_at = None;
        }
        // ignore(): ignored=Some => pinned=None.
        if ignored_changed && post.ignored_at.is_some() {
            self.pinned_at = None;
        }
        // hide(): hidden=Some => pinned=None.
        if hidden_changed && post.hidden_at.is_some() {
            self.pinned_at = None;
        }
        // pin(): pinned=Some => archived=None, ignored=None, snoozed=None, hidden=None.
        if pinned_changed && post.pinned_at.is_some() {
            self.archived_at = None;
            self.ignored_at = None;
            self.snoozed_until = None;
            self.hidden_at = None;
        }
        // Viewing clears sink states, not an explicit pin.
        if touched {
            self.archived_at = None;
            self.ignored_at = None;
            self.snoozed_until = None;
            self.idle_dormant_since = None;
        }
        // Archive takes precedence over snooze and ignore.
        if self.archived_at.is_some() {
            self.snoozed_until = None;
            self.ignored_at = None;
        }
        // Archived rows cannot retain live-interaction status.
        if self.is_archived() {
            self.settle_archived_status();
        }
    }
}

fn splice<T: PartialEq + Clone>(dst: &mut T, pre: &T, post: &T) {
    if pre != post {
        dst.clone_from(post);
    }
}

/// Whether `tool` alone names `agent` whatever the configuration says later, which only a
/// built-in row guarantees.
pub fn tool_names_agent(tool: &str, agent: &str) -> bool {
    tool == agent
        && crate::acp::AgentRegistry::with_defaults()
            .builtin_row(tool)
            .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::instance::test_helpers::*;

    fn inst() -> Instance {
        Instance::new("s", "/tmp/x")
    }

    /// A relaunch's sandbox launch record lands with the launch it describes, an older launch's doesn't,
    /// and switching agents drops it with the execution.
    #[test]
    fn the_sandbox_launch_record_follows_its_launch() {
        let dir = tempfile::tempdir().unwrap();
        let record = |launch_id: &str| SandboxLaunch {
            launch_id: launch_id.into(),
            container: crate::containers::launch_stop::fake_container(dir.path(), "docker", ""),
        };
        let mut live = inst();
        live.tool = "claude".into();
        live.lifecycle_generation = 2;
        live.sandbox_launch = Some(record("launch-1"));
        for (generation, want) in [(1, "launch-1"), (2, "launch-2"), (3, "launch-2")] {
            let mut relaunched = live.clone();
            relaunched.lifecycle_generation = generation;
            relaunched.sandbox_launch = Some(record("launch-2"));
            let mut merged = live.clone();
            merged.merge_post_start(&relaunched);
            assert_eq!(merged.sandbox_launch, Some(record(want)), "{generation}");
        }
        live.swap_tool("codex");
        assert_eq!(live.sandbox_launch, None);
    }

    fn patch(
        status: Status,
        idle_entered_at: Option<Timestamp>,
        last_accessed_at: Option<Timestamp>,
    ) -> PassiveStatusPatch {
        PassiveStatusPatch {
            lifecycle_generation: 0,
            status,
            idle_entered_at,
            last_accessed_at,
        }
    }

    #[test]
    fn user_action_diff_propagates_set_and_clear() {
        type Action = fn(&mut Instance);
        type Check = fn(&Instance) -> bool;
        let cases: &[(&str, Action, Action, Check)] = &[
            (
                "unread",
                |i| i.unread = true,
                |i| i.unread = false,
                |i| i.unread,
            ),
            ("trash", |i| i.trash(), |i| i.untrash(), |i| i.is_trashed()),
        ];
        for (label, set, clear, is_set) in cases {
            let pre = inst();
            let mut post = pre.clone();
            set(&mut post);
            let mut disk = pre.clone();
            disk.merge_user_action_diff(&pre, &post);
            assert!(is_set(&disk), "{label} set");

            let pre = post.clone();
            let mut post = pre.clone();
            clear(&mut post);
            let mut disk = pre.clone();
            disk.merge_user_action_diff(&pre, &post);
            assert!(!is_set(&disk), "{label} cleared");
        }
    }

    #[test]
    fn same_timestamp_retrash_splices_identity_and_invalidates_failed_purge() {
        for profile_move in [false, true] {
            let mut pre = inst();
            pre.trash();
            pre.record_failed_purge(true);
            let mut post = pre.clone();
            post.untrash();
            post.trash();
            post.trashed_at = pre.trashed_at;
            let mut disk = pre.clone();
            if profile_move {
                disk.merge_profile_move_user_action_diff(&pre, &post);
            } else {
                disk.merge_user_action_diff(&pre, &post);
            }
            assert!(disk.same_trash_lifecycle(&post));
            assert!(!disk.same_trash_lifecycle(&pre));
            assert!(disk.failed_purge.is_none());

            // An unrelated action must retain a peer's newer lifecycle and failure.
            disk.record_failed_purge(false);
            let mut renamed = pre.clone();
            renamed.title = "renamed".into();
            disk.merge_user_action_diff(&pre, &renamed);
            assert!(disk.same_trash_lifecycle(&post));
            assert_eq!(disk.failed_purge_forced(), Some(false));
        }
    }

    #[test]
    fn merge_post_start_is_generation_ordered_and_keeps_peer_fields() {
        let floor = |secs| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        let mut live = inst();
        live.lifecycle_generation = 7;
        live.status = Status::Starting;
        live.idle_entered_at = Some(Timestamp::now() - crate::time::Duration::minutes(5));
        live.last_error.set("stale pane observation".to_string());
        live.capture_started_at = floor(1_000_000);
        let mut disk = live.clone();
        disk.lifecycle_generation = 8;
        disk.status = Status::Stopped;
        disk.idle_entered_at = None;
        disk.last_error.clear();
        disk.capture_started_at = floor(2_000_000);
        disk.launch_declaration = Some(LaunchDeclaration {
            plugin: "agent-of-empires.claude".into(),
            command: "claude".into(),
        });
        live.merge_post_start(&disk);
        assert_eq!(live.lifecycle_generation, 8);
        assert_eq!(live.status, Status::Stopped);
        assert_eq!(
            (live.idle_entered_at, live.last_error.as_deref()),
            (None, None)
        );
        assert_eq!(live.capture_started_at, floor(2_000_000));
        assert_eq!(live.launch_declaration, disk.launch_declaration);

        let mut stored = inst();
        stored.archive();
        stored.agent_session_id = Some("daemon-sid".to_string());
        let mut working = inst();
        working.id = stored.id.clone();
        working.status = Status::Starting;
        stored.merge_post_start(&working);
        assert_eq!(stored.status, Status::Idle);
        assert!(stored.is_archived());
        assert_eq!(stored.agent_session_id.as_deref(), Some("daemon-sid"));
        working.status = Status::Waiting;
        stored.merge_post_restart(&working);
        assert_eq!(stored.status, Status::Idle);

        // A stale async or TUI result must not overwrite a newer lifecycle commit.
        stored.lifecycle_generation = 2;
        stored.status = Status::Stopped;
        stored.capture_started_at = floor(2_000_000);
        working.lifecycle_generation = 1;
        working.status = Status::Starting;
        working.capture_started_at = floor(1_000_000);
        stored.merge_post_start(&working);
        assert_eq!(stored.status, Status::Stopped);
        assert_eq!(stored.capture_started_at, floor(2_000_000));
        stored.merge_from_tui(&working);
        assert_eq!(stored.status, Status::Stopped);
    }

    #[test]
    fn runtime_reload_keeps_newer_disk_lifecycle_and_runtime_only_state() {
        let floor = |secs| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        let mut previous = inst();
        previous.view = View::Structured;
        previous.lifecycle_generation = 3;
        previous.status = Status::Error;
        previous.idle_entered_at = Some(Timestamp::now());
        previous
            .last_error
            .latch_tmux(TmuxAbsence::Gone, TMUX_SESSION_GONE_ERROR);
        previous.capture_started_at = floor(1_000_000);
        previous.acp_load_session_capable = Some(true);
        previous.ever_confirmed_present = true;
        let unknown_since = std::time::Instant::now() - std::time::Duration::from_secs(2);
        previous.unknown_since = Some(unknown_since);
        previous.detection = DetectionState {
            pending: Some(Status::Idle),
            ..Default::default()
        };

        let mut reloaded = inst();
        reloaded.view = View::Structured;
        reloaded.id = previous.id.clone();
        reloaded.lifecycle_generation = 4;
        reloaded.status = Status::Stopped;
        reloaded.capture_started_at = floor(2_000_000);
        reloaded.merge_runtime_from_reload(&previous);
        assert_eq!(reloaded.lifecycle_generation, 4);
        assert_eq!(
            (reloaded.status, reloaded.idle_entered_at),
            (Status::Stopped, None)
        );
        assert_eq!(
            (
                reloaded.last_error.as_deref(),
                reloaded.last_error.absence()
            ),
            (Some(TMUX_SESSION_GONE_ERROR), Some(TmuxAbsence::Gone))
        );
        assert_eq!(reloaded.capture_started_at, floor(2_000_000));
        assert_eq!(reloaded.acp_load_session_capable, Some(true));
        assert!(reloaded.ever_confirmed_present);
        assert_eq!(reloaded.unknown_since, Some(unknown_since));
        // A reload between two polls must not drop a proposal awaiting confirmation (#3642).
        assert_eq!(reloaded.detection.pending, Some(Status::Idle));

        let mut same_generation = previous.clone();
        same_generation.capture_started_at = floor(2_000_000);
        same_generation.merge_runtime_from_reload(&previous);
        assert_eq!(same_generation.capture_started_at, floor(2_000_000));

        // Only a Purge reservation preserves the Deleting overlay.
        let mut deleting = inst();
        deleting.lifecycle_generation = 3;
        deleting.status = Status::Deleting;
        for (op, expected) in [
            (LifecycleOperation::Purge, Status::Deleting),
            (LifecycleOperation::Launch, Status::Stopped),
        ] {
            let mut reserved = deleting.clone();
            reserved.lifecycle_generation = 4;
            reserved.status = Status::Stopped;
            reserved.lifecycle_reservation = Some(LifecycleReservation {
                op,
                generation: 4,
                at: Timestamp::now(),
                owner: None,
            });
            reserved.merge_runtime_from_reload(&deleting);
            assert_eq!(reserved.lifecycle_generation, 4);
            assert_eq!(reserved.status, expected, "{op:?}");
        }
    }

    #[test]
    fn merge_post_restart_keeps_peer_sid_and_matching_marker() {
        let mut stored = inst();
        stored.agent_session_id = Some("peer-fresh-sid".to_string());
        stored.resume_probe_failed_sid = Some("peer-fresh-sid".to_string());
        stored.snooze(15);
        let mut working = inst();
        working.id = stored.id.clone();
        working.status = Status::Starting;
        working.agent_session_id = Some("phase1-stale-sid".to_string());
        working.resume_probe_failed_sid = Some("phase1-stale-sid".to_string());
        stored.merge_post_restart(&working);
        assert_eq!(stored.status, Status::Starting);
        assert_eq!(stored.agent_session_id.as_deref(), Some("peer-fresh-sid"));
        assert_eq!(
            stored.resume_probe_failed_sid.as_deref(),
            Some("peer-fresh-sid")
        );
        assert!(stored.is_snoozed());

        let mut stored = inst();
        stored.agent_session_id = Some("failed-sid".to_string());
        let mut working = stored.clone();
        working.status = Status::Error;
        working.resume_probe_failed_sid = Some("failed-sid".to_string());
        stored.merge_post_restart(&working);
        assert_eq!(stored.status, Status::Error);
        assert_eq!(
            stored.resume_probe_failed_sid.as_deref(),
            Some("failed-sid")
        );
    }

    #[test]
    fn user_action_diff_applies_triage_invariants_over_peer_writes() {
        type Action = fn(&mut Instance);
        type Check = fn(&Instance) -> bool;
        let archived: Check = |i| i.archived_at.is_some();
        let ignored: Check = |i| i.ignored_at.is_some();
        let pinned: Check = |i| i.pinned_at.is_some();
        let snoozed: Check = |i| i.snoozed_until.is_some();
        // (label, pre setup, tui action, peer action, [(check, expected)])
        let cases: &[(&str, Action, Action, Action, &[(Check, bool)])] = &[
            (
                "tui touch beats peer archive",
                |_| {},
                |i| i.touch_last_accessed(),
                |i| i.archive(),
                &[(archived, false)],
            ),
            (
                "peer touch beats tui archive",
                |i| {
                    i.last_accessed_at = Some(Timestamp::now() - crate::time::Duration::seconds(60))
                },
                |i| i.archive(),
                |i| i.touch_last_accessed(),
                &[(archived, false)],
            ),
            (
                "peer archive clears tui snooze",
                |_| {},
                |i| i.snooze(15),
                |i| i.archive(),
                &[(archived, true), (snoozed, false)],
            ),
            (
                "tui unpin keeps peer archive",
                |i| i.pin(),
                |i| i.unpin(),
                |i| i.archive(),
                &[(pinned, false), (archived, true)],
            ),
            (
                "tui pin beats peer archive",
                |_| {},
                |i| i.pin(),
                |i| i.archive(),
                &[(pinned, true), (archived, false)],
            ),
            (
                "tui archive beats peer pin",
                |_| {},
                |i| i.archive(),
                |i| i.pin(),
                &[(archived, true), (pinned, false)],
            ),
            (
                "tui snooze beats peer pin",
                |_| {},
                |i| i.snooze(30),
                |i| i.pin(),
                &[(snoozed, true), (pinned, false)],
            ),
            (
                "peer touch keeps tui pin",
                |i| {
                    i.last_accessed_at = Some(Timestamp::now() - crate::time::Duration::seconds(60))
                },
                |i| i.pin(),
                |i| i.touch_last_accessed(),
                &[(pinned, true)],
            ),
            (
                "tui ignore reaches disk",
                |_| {},
                |i| i.ignore(),
                |_| {},
                &[(ignored, true)],
            ),
            (
                "tui ignore clears peer pin",
                |_| {},
                |i| i.ignore(),
                |i| i.pin(),
                &[(ignored, true), (pinned, false)],
            ),
            (
                "tui pin beats peer ignore",
                |_| {},
                |i| i.pin(),
                |i| i.ignore(),
                &[(pinned, true), (ignored, false)],
            ),
            (
                "peer archive beats tui ignore",
                |_| {},
                |i| i.ignore(),
                |i| i.archive(),
                &[(archived, true), (ignored, false)],
            ),
            (
                "tui touch beats peer ignore",
                |_| {},
                |i| i.touch_last_accessed(),
                |i| i.ignore(),
                &[(ignored, false)],
            ),
        ];
        for (label, setup, tui, peer, checks) in cases {
            let mut pre = inst();
            setup(&mut pre);
            let mut post = pre.clone();
            tui(&mut post);
            let mut disk = pre.clone();
            peer(&mut disk);
            disk.merge_user_action_diff(&pre, &post);
            for (check, expected) in checks.iter() {
                assert_eq!(check(&disk), *expected, "{label}");
            }
        }
    }

    /// A passive transition must not read as a user touch and wipe a concurrent sink state (#3465).
    #[test]
    #[serial_test::serial]
    fn passive_transition_does_not_wipe_concurrent_sink_state() {
        type Action = fn(&mut Instance);
        type Check = fn(&Instance) -> bool;
        let cases: &[(&str, Action, Check)] = &[
            ("archived_at", |i| i.archive(), |i| i.archived_at.is_some()),
            (
                "snoozed_until",
                |i| i.snooze(15),
                |i| i.snoozed_until.is_some(),
            ),
            (
                "idle_dormant_since",
                |i| i.pin(),
                |i| i.idle_dormant_since.is_some(),
            ),
        ];
        for (field, user_action, sink_present) in cases {
            let mut pre = inst();
            pre.live_status_baseline = Some(Status::Idle);
            pre.status = Status::Idle;
            pre.last_accessed_at = Some(Timestamp::now() - crate::time::Duration::seconds(60));
            pre.idle_dormant_since = Some(Timestamp::now() - crate::time::Duration::hours(5));
            let mut disk = pre.clone();
            let _cache = force_session_absent();
            disk.update_status_with_metadata(None, None);
            assert_eq!(disk.status, Status::Error);
            let mut post = pre.clone();
            user_action(&mut post);
            disk.merge_user_action_diff(&pre, &post);
            assert!(sink_present(&disk), "{field}");
        }
    }

    #[test]
    fn passive_status_patch_is_a_narrow_generation_guarded_splice() {
        let mut disk = inst();
        disk.status = Status::Running;
        disk.last_accessed_at = Some(Timestamp::now() - crate::time::Duration::hours(1));
        disk.title = "peer-title".to_string();
        disk.group_path = "peer/group".to_string();
        disk.unread = true;
        disk.pinned_at = Some(Timestamp::now());
        let before = disk.clone();
        let now = Timestamp::now();
        let fresh = patch(Status::Idle, Some(now), Some(now));
        disk.merge_passive_status_patch(&disk.id.clone(), &fresh);
        assert_eq!(
            (disk.status, disk.idle_entered_at, disk.last_accessed_at),
            (Status::Idle, Some(now), Some(now))
        );
        assert_eq!(
            (&disk.title, &disk.group_path, disk.unread, disk.pinned_at),
            (
                &before.title,
                &before.group_path,
                before.unread,
                before.pinned_at
            )
        );
        // Idempotent when replayed.
        disk.merge_passive_status_patch(&disk.id.clone(), &fresh);
        assert_eq!(
            (disk.status, disk.last_accessed_at),
            (Status::Idle, Some(now))
        );

        disk.lifecycle_generation = 2;
        disk.status = Status::Stopped;
        let mut stale = patch(Status::Running, None, None);
        stale.lifecycle_generation = 1;
        disk.merge_passive_status_patch(&disk.id.clone(), &stale);
        assert_eq!(disk.status, Status::Stopped);
    }

    #[test]
    fn merge_from_tui_copies_status_and_launch_config_only() {
        let earlier = Timestamp::now() - crate::time::Duration::minutes(5);
        let later = Timestamp::now();
        let mut stored = inst();
        let (id, path, created) = (
            stored.id.clone(),
            stored.project_path.clone(),
            stored.created_at,
        );
        stored.last_accessed_at = Some(later);
        stored.archived_at = Some(later);
        stored.title = "peer-renamed".to_string();
        stored.agent_session_id = Some("daemon-sid".to_string());
        stored.notify_on_waiting = Some(true);
        stored.base_branch_override = Some("upstream/main".to_string());
        stored.diff_base_generation = 3;
        stored.tool = "claude".to_string();

        let mut src = Instance::new("tui-stale", "/tmp/different");
        src.id = "different-id".to_string();
        src.status = Status::Error;
        src.idle_entered_at = Some(later);
        src.last_accessed_at = Some(earlier);
        src.agent_session_id = Some("tui-stale-sid".to_string());
        src.notify_on_waiting = Some(false);
        src.tool = "codex".to_string();
        src.command = "codex-wrapper".to_string();
        src.extra_args = "--foo".to_string();
        stored.merge_from_tui(&src);

        assert_eq!(
            (stored.status, stored.idle_entered_at),
            (Status::Error, Some(later))
        );
        assert_eq!(stored.last_accessed_at, Some(later));
        assert_eq!(
            (
                stored.tool.as_str(),
                stored.command.as_str(),
                stored.extra_args.as_str()
            ),
            ("codex", "codex-wrapper", "--foo")
        );
        assert_eq!(
            (stored.id, stored.project_path, stored.created_at),
            (id, path, created)
        );
        assert_eq!(stored.archived_at, Some(later));
        assert_eq!(stored.title, "peer-renamed");
        assert_eq!(stored.agent_session_id.as_deref(), Some("daemon-sid"));
        assert_eq!(stored.notify_on_waiting, Some(true));
        assert_eq!(
            stored.base_branch_override.as_deref(),
            Some("upstream/main")
        );
        assert_eq!(stored.diff_base_generation, 3);

        let mut stale = inst();
        stale.last_accessed_at = Some(earlier);
        let mut src = stale.clone();
        src.last_accessed_at = Some(later);
        stale.merge_from_tui(&src);
        assert_eq!(stale.last_accessed_at, Some(later));
    }

    #[test]
    fn rebind_terminal_tool_fresh_drops_the_old_tools_launch_and_conversation() {
        for new_tool in ["codex", "claude"] {
            let mut inst = tool_instance("claude", "/home/user/project");
            inst.command = "claude --custom".to_string();
            inst.extra_args = "--model old".to_string();
            inst.agent_session_id = Some("claude-session-123".to_string());
            inst.resume_intent = ResumeIntent::Use("claude-session-123".to_string());
            inst.terminal_rebind_pending = true;

            inst.rebind_terminal_tool_fresh(new_tool);

            assert_eq!(inst.tool, new_tool);
            assert!(inst.command.is_empty() && inst.extra_args.is_empty());
            assert_eq!(inst.agent_session_id, None);
            assert_eq!(inst.resume_intent, ResumeIntent::Default);
            assert!(!inst.terminal_rebind_pending);
        }
    }

    /// claude -> pi -> claude resumes the parked Claude conversation, not a third one.
    #[test]
    fn swap_tool_parks_and_restores_per_tool_session_ids() {
        let mut inst = tool_instance("claude", "/home/user/project");
        inst.agent_session_id = Some("claude-session-123".to_string());
        inst.acp_session_id = Some("acp-claude-1".to_string());
        inst.acp_load_session_capable = Some(true);
        inst.resume_probe_failed_sid = Some("claude-session-123".to_string());
        inst.acp_effort = Some("high".to_string());
        inst.agent_model = Some("claude-opus-4-7".to_string());
        inst.agent_name = Some("claude-code".to_string());
        inst.acp_mode_id = Some("plan".to_string());
        inst.agent_switch_undo = Some(Default::default());
        inst.unwritten_pin = Some(super::UnwrittenPin {
            session_id: "claude-session-123".into(),
            launch_id: "launch-1".into(),
        });
        inst.launch_declaration = Some(LaunchDeclaration {
            plugin: "aoe.capture".into(),
            command: "claude".into(),
        });

        inst.swap_tool("pi");
        assert_eq!(inst.tool, "pi");
        assert!(inst.agent_switch_undo.is_none());
        assert!(inst.unwritten_pin.is_none());
        assert!(inst.launch_declaration.is_none());
        assert_eq!(
            (inst.agent_session_id.clone(), inst.acp_session_id.clone()),
            (None, None)
        );
        assert_eq!(inst.acp_load_session_capable, None);
        assert_eq!(
            (
                inst.acp_effort.clone(),
                inst.agent_model.clone(),
                inst.agent_name.clone()
            ),
            (None, None, None)
        );
        assert_eq!(inst.resume_probe_failed_sid, None);
        assert_eq!(inst.acp_mode_id.as_deref(), Some("plan"));

        inst.agent_session_id = Some("pi-session-9".to_string());
        inst.acp_load_session_capable = Some(false);
        inst.swap_tool("claude");
        assert_eq!(inst.agent_session_id.as_deref(), Some("claude-session-123"));
        assert_eq!(inst.acp_session_id.as_deref(), Some("acp-claude-1"));
        assert_eq!(inst.acp_load_session_capable, None);
        assert_eq!(
            inst.prior_tool_session_ids["pi"]
                .agent_session_id
                .as_deref(),
            Some("pi-session-9")
        );
        assert!(!inst.prior_tool_session_ids.contains_key("claude"));

        // Same-tool swap is a no-op, so disk and memory rows can both apply it.
        inst.swap_tool("claude");
        assert_eq!(inst.agent_session_id.as_deref(), Some("claude-session-123"));
        assert!(!inst.prior_tool_session_ids.contains_key("claude"));
    }

    /// Parked ids keep their agent and rebind flag, on both park paths, over a stale entry.
    #[test]
    fn swap_tool_restores_the_agent_that_owns_the_parked_ids() {
        for (switch_link, owner, pending) in [
            (false, "codex", true),
            (true, "codex", true),
            (false, "claude-code", false),
        ] {
            let case = format!("switch_link={switch_link} owner={owner}");
            let mut inst = tool_instance("claude", "/home/user/project");
            inst.view = View::Structured;
            let stale = PriorToolSession {
                acp_session_id: Some("stale".into()),
                ..Default::default()
            };
            inst.prior_tool_session_ids.insert("claude".into(), stale);
            if switch_link {
                inst.agent_switch_undo =
                    Some(Box::new(crate::session::instance::AgentSwitchUndo {
                        agent: owner.into(),
                        acp_session_id: Some("owned".into()),
                        terminal_rebind_pending: pending,
                        ..Default::default()
                    }));
            } else {
                inst.agent_name = Some(owner.into());
                inst.acp_session_id = Some("owned".into());
                inst.terminal_rebind_pending = pending;
            }

            inst.swap_tool("pi");
            assert_eq!(inst.agent_name, None, "{case}");
            assert!(!inst.terminal_rebind_pending, "{case}");
            inst.swap_tool("claude");

            assert_eq!(
                (inst.agent_name.as_deref(), inst.acp_session_id.as_deref()),
                (Some(owner), Some("owned")),
                "{case}"
            );
            assert_eq!(inst.terminal_rebind_pending, pending, "{case}");

            inst.swap_tool("pi");
            inst.view = View::Terminal;
            inst.swap_tool("claude");
            assert_eq!(
                (&inst.agent_name, &inst.acp_session_id),
                (&None, &None),
                "{case}"
            );
            assert!(inst.prior_tool_session_ids.contains_key("claude"), "{case}");
        }
    }

    /// Native and ACP conversations can share a tool slot without sharing an owner: a Terminal
    /// return takes the native ids, unless bound to another agent, and never the ACP one.
    #[test]
    #[serial_test::serial]
    fn terminal_swap_restores_native_ids_unless_bound_to_another_agent() {
        use ConversationProvenance::{Observed, Preallocated};
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let sid = "11111111-2222-4333-8444-555555555555";
        let path = root.path().join("pi.jsonl").to_str().unwrap().to_string();
        for (tool, bound) in [
            ("pi", Some(("pi", Observed))),
            ("pi", Some(("pi", Preallocated))),
            ("pi", Some(("codex", Observed))),
            ("pi", None),
            ("example-helper", Some(("example-helper", Observed))),
        ] {
            let restores = bound.as_ref().is_none_or(|(agent, _)| *agent == tool);
            let mut binding = ConversationBinding::unknown(sid);
            if let Some((agent, provenance)) = &bound {
                binding.provenance = provenance.clone();
                binding.execution = Some(ExecutionBinding {
                    agent: (*agent).into(),
                    stores: vec![root.path().join("store")],
                    configuration: Vec::new(),
                    cwd: root.path().into(),
                    cwd_filesystem: "host".into(),
                    filesystem: "host".into(),
                    exported_default_store: None,
                });
            }
            let acp = PriorToolSession {
                acp_session_id: Some("acp-codex".into()),
                agent_name: Some("codex".into()),
                terminal_rebind_pending: true,
                ..Default::default()
            };
            let both = PriorToolSession {
                agent_session_id: Some(sid.into()),
                agent_session_binding: Some(binding.clone()),
                pi_session_path: Some(path.clone()),
                ..acp.clone()
            };
            for switch_link in [false, true] {
                let case = format!("tool={tool} bound={bound:?} switch_link={switch_link}");
                let mut inst = tool_instance(tool, root.path().to_str().unwrap());
                inst.view = View::Structured;
                if switch_link {
                    inst.agent_switch_undo = Some(Box::new(AgentSwitchUndo {
                        agent: "codex".into(),
                        acp_session_id: both.acp_session_id.clone(),
                        agent_session_id: both.agent_session_id.clone(),
                        agent_session_binding: both.agent_session_binding.clone(),
                        pi_session_path: both.pi_session_path.clone(),
                        terminal_rebind_pending: true,
                        ..Default::default()
                    }));
                } else {
                    inst.agent_name = both.agent_name.clone();
                    inst.acp_session_id = both.acp_session_id.clone();
                    inst.set_agent_conversation(
                        both.agent_session_id.clone(),
                        both.agent_session_binding.clone(),
                        both.pi_session_path.clone(),
                    );
                    inst.terminal_rebind_pending = true;
                }
                let live = |inst: &Instance| PriorToolSession {
                    agent_session_id: inst.agent_session_id.clone(),
                    agent_session_binding: inst.agent_session_binding.clone(),
                    pi_session_path: inst.pi_session_path.clone(),
                    acp_session_id: inst.acp_session_id.clone(),
                    agent_name: inst.agent_name.clone(),
                    terminal_rebind_pending: inst.terminal_rebind_pending,
                };

                inst.swap_tool("claude");
                inst.view = View::Terminal;
                inst.swap_tool(tool);
                let native = PriorToolSession {
                    agent_session_id: both.agent_session_id.clone(),
                    agent_session_binding: both.agent_session_binding.clone(),
                    pi_session_path: both.pi_session_path.clone(),
                    ..Default::default()
                };
                let (restored, parked) = if restores {
                    (native, &acp)
                } else {
                    (PriorToolSession::default(), &both)
                };
                assert_eq!(live(&inst), restored, "{case}");
                assert_eq!(&inst.prior_tool_session_ids[tool], parked, "{case}");
                if restores && tool == "pi" {
                    // The launch picks the restored id instead of minting one.
                    let selected = inst
                        .clone()
                        .acquire_session_id_with(None, &|_| panic!("{case}: minted a new id"));
                    assert_eq!((selected.0.as_deref(), selected.1), (Some(sid), true));
                }

                // A second round trip gets the same native ids back.
                inst.swap_tool("claude");
                inst.swap_tool(tool);
                assert_eq!(live(&inst), restored, "{case}");

                // Reparking from Terminal keeps the ACP conversation for Structured view.
                inst.swap_tool("claude");
                inst.view = View::Structured;
                inst.swap_tool(tool);
                assert_eq!(live(&inst), both, "{case}");
            }
        }
    }

    /// An inherited or default ACP pick leaves `agent_name` unset. Parking still names the
    /// agent, so a changed config or a Terminal row can't take its conversation.
    #[test]
    #[serial_test::serial]
    fn swap_tool_parks_an_implicit_agent_as_the_owner() {
        let _app = crate::session::test_support::isolate_app_dir();
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        let inherit = |base: &str| {
            let toml = format!("[session.agent_detect_as]\nmy-codex = \"{base}\"\n");
            std::fs::write(&config, toml).unwrap();
        };
        for (tool, owner, switch_link) in [
            ("my-codex", "codex", false),
            ("my-codex", "codex", true),
            ("plain-tool", "claude-code", false),
        ] {
            let case = format!("tool={tool} switch_link={switch_link}");
            inherit("codex");
            let mut inst = tool_instance(tool, "/tmp/x");
            inst.view = View::Structured;
            if switch_link {
                inst.agent_name = Some("claude".into());
                inst.agent_switch_undo = Some(Box::new(crate::session::AgentSwitchUndo {
                    agent: owner.into(),
                    acp_session_id: Some("owned".into()),
                    ..Default::default()
                }));
            } else {
                inst.acp_session_id = Some("owned".into());
            }

            inst.swap_tool("pi");
            inst.view = View::Terminal;
            inst.swap_tool(tool);
            assert_eq!(inst.acp_session_id, None, "{case}");

            inst.swap_tool("pi");
            inst.view = View::Structured;
            inst.swap_tool(tool);
            assert_eq!(
                (&inst.agent_name, inst.acp_session_id.as_deref()),
                (&None, Some("owned")),
                "{case}"
            );

            inst.swap_tool("pi");
            inherit("claude");
            inst.swap_tool(tool);
            let kept = (tool == "my-codex").then_some(owner);
            assert_eq!(inst.agent_name.as_deref(), kept, "{case}");
        }
    }

    /// A custom ACP tool runs as an agent of its own name, which only its override keeps true.
    #[test]
    #[serial_test::serial]
    fn a_parked_owner_named_like_its_tool_survives_the_override_removal() {
        let _app = crate::session::test_support::isolate_app_dir();
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        for (switch_link, terminal_return) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let case = format!("switch_link={switch_link} terminal_return={terminal_return}");
            std::fs::write(
                &config,
                "[session.agent_acp_cmd]\nhelper = \"helper-acp\"\n",
            )
            .unwrap();
            let mut inst = tool_instance("helper", "/tmp/x");
            inst.view = View::Structured;
            if switch_link {
                inst.agent_name = Some("codex".into());
                inst.agent_switch_undo = Some(Box::new(crate::session::AgentSwitchUndo {
                    agent: "helper".into(),
                    acp_session_id: Some("owned".into()),
                    ..Default::default()
                }));
            } else {
                inst.acp_session_id = Some("owned".into());
            }

            inst.swap_tool("pi");
            if terminal_return {
                inst.view = View::Terminal;
                inst.swap_tool("helper");
            }
            std::fs::write(&config, "").unwrap();
            if terminal_return {
                inst.swap_tool("pi");
                inst.view = View::Structured;
            }
            inst.swap_tool("helper");

            assert_eq!(
                (inst.agent_name.as_deref(), inst.acp_session_id.as_deref()),
                (Some("helper"), Some("owned")),
                "{case}"
            );
        }
    }

    /// The cross-profile move re-applies the swap to the freshly locked disk
    /// row, so it has to be told which swap the restart classified. Left to
    /// park, an account swap lands the moved row with no session id and the
    /// transcript the carry copied is orphaned (#4030).
    #[test]
    fn merge_profile_move_diff_carries_the_conversation_on_an_account_swap() {
        const PROFILE: &str = "profile-move-account-swap-test";
        let _registry = install_aliases(PROFILE, &[("claude-1", "claude"), ("claude-2", "claude")]);

        // (account swap, sid on the moved row, sid parked under the old tool)
        let cases = [
            (true, Some("durable-sid"), None),
            (false, None, Some("durable-sid")),
        ];
        for (account_swap, expected_live, expected_parked) in cases {
            let mut locked = Instance::new("t", "/tmp/x");
            locked.source_profile = PROFILE.to_string();
            locked.tool = "claude-1".to_string();
            locked.detect_as = "claude".to_string();
            locked.agent_session_id = Some("durable-sid".to_string());

            let mut pre = locked.clone();
            pre.agent_session_id = Some("stale-snapshot-sid".to_string());
            let mut post = pre.clone();
            post.tool = "claude-2".to_string();

            locked.merge_profile_move_diff(&pre, &post, account_swap);

            assert_eq!(locked.tool, "claude-2", "account_swap={account_swap}");
            assert_eq!(
                locked.agent_session_id.as_deref(),
                expected_live,
                "account_swap={account_swap}: the locked row's own id is the durable one"
            );
            assert_eq!(
                locked
                    .prior_tool_session_ids
                    .get("claude-1")
                    .and_then(|parked| parked.agent_session_id.as_deref()),
                expected_parked,
                "account_swap={account_swap}"
            );
        }
    }

    #[test]
    fn swap_account_keeps_the_conversation_and_drops_the_parked_one() {
        const PROFILE: &str = "account-swap-test";
        let _registry = install_aliases(PROFILE, &[("claude-1", "claude"), ("claude-2", "claude")]);

        let mut inst = Instance::new("Test", "/home/user/project");
        inst.source_profile = PROFILE.to_string();
        inst.tool = "claude-1".to_string();
        inst.detect_as = "claude".to_string();
        inst.agent_session_id = Some("claude-session-123".to_string());
        inst.acp_session_id = Some("acp-claude-1".to_string());
        inst.resume_intent = ResumeIntent::Use("claude-session-123".to_string());
        inst.resume_probe_failed_sid = Some("claude-session-123".to_string());
        inst.agent_model = Some("claude-opus-4-7".to_string());
        inst.acp_effort = Some("high".to_string());
        inst.agent_name = Some("claude-code".to_string());
        inst.prior_tool_session_ids.insert(
            "claude-2".to_string(),
            PriorToolSession {
                agent_session_id: Some("stale-on-the-other-account".to_string()),
                acp_session_id: None,
                agent_session_binding: None,
                pi_session_path: None,
                agent_name: None,
                terminal_rebind_pending: false,
            },
        );

        inst.swap_account("claude-2");

        assert_eq!(inst.tool, "claude-2");
        assert_eq!(inst.detect_as, "claude");
        assert_eq!(inst.agent_session_id.as_deref(), Some("claude-session-123"));
        assert_eq!(inst.acp_session_id.as_deref(), Some("acp-claude-1"));
        assert_eq!(
            inst.resume_intent,
            ResumeIntent::Use("claude-session-123".to_string()),
            "the pinned id names the same agent's namespace, so it survives"
        );
        assert_eq!(inst.agent_model.as_deref(), Some("claude-opus-4-7"));
        assert_eq!(inst.acp_effort.as_deref(), Some("high"));
        assert_eq!(inst.agent_name.as_deref(), Some("claude-code"));
        assert_eq!(
            inst.resume_probe_failed_sid, None,
            "the carried transcript is what the failed probe was missing"
        );
        assert!(
            !inst.prior_tool_session_ids.contains_key("claude-2"),
            "the carried conversation is this tool's live one now"
        );
        assert!(
            !inst.prior_tool_session_ids.contains_key("claude-1"),
            "nothing is parked: the conversation moved rather than stayed behind"
        );

        // Same-tool call is a no-op: the caller applies the swap to the disk
        // row and the in-memory row independently.
        inst.prior_tool_session_ids.insert(
            "claude-2".to_string(),
            PriorToolSession {
                agent_session_id: Some("keep-me".to_string()),
                acp_session_id: None,
                agent_session_binding: None,
                pi_session_path: None,
                agent_name: None,
                terminal_rebind_pending: false,
            },
        );
        inst.swap_account("claude-2");
        assert!(inst.prior_tool_session_ids.contains_key("claude-2"));
    }

    #[test]
    fn swap_account_drops_only_an_agent_name_bound_to_the_outgoing_account() {
        for (agent_name, expected) in [("claude-1", None), ("claude-code", Some("claude-code"))] {
            let mut inst = tool_instance("claude-1", "/tmp/x");
            inst.agent_name = Some(agent_name.to_string());
            inst.swap_account("claude");
            assert_eq!(inst.agent_name.as_deref(), expected, "{agent_name}");
        }
    }

    /// An unfinished switch leaves the row blank and the old ids only in the link.
    #[test]
    fn swap_tool_parks_the_ids_only_the_switch_link_holds() {
        let mut inst = tool_instance("claude", "/home/user/project");
        inst.agent_switch_undo = Some(Box::new(crate::session::AgentSwitchUndo {
            acp_session_id: Some("acp-old".to_string()),
            ..Default::default()
        }));

        inst.swap_tool("pi");
        assert!(inst.agent_switch_undo.is_none());
        inst.swap_tool("claude");

        assert_eq!(inst.acp_session_id.as_deref(), Some("acp-old"));
    }

    /// A tool swap gives the row no execution, so the poller it may still hold watches files the
    /// row no longer owns. Left running, it would be reported as this row's own start forever.
    #[test]
    fn swap_tool_stops_the_poller_of_the_execution_it_drops() {
        let mut inst = tool_instance("claude", "/home/user/project");
        let execution = ActiveExecution {
            capture_plugin: None,
            launch_id: "launch-1".into(),
            binding: crate::session::instance::ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: PathBuf::from("/home/user/project"),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            },
            capture: None,
            container: None,
            container_cwd: None,
        };
        let mut poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            "claude".to_string(),
            Some(execution.clone()),
        );
        assert_eq!(
            poller.start(inst.id.clone(), Box::new(|| None), Box::new(|_| {}), None,),
            crate::session::poller::PollerSpawn::Spawned
        );
        inst.active_execution = Some(execution);
        inst.capture_poller
            .set_handle(Some(std::sync::Arc::new(std::sync::Mutex::new(poller))));
        assert!(inst.capture_poller.is_running());

        inst.swap_tool("codex");

        assert!(
            inst.active_execution.is_none(),
            "fixture: the swap dropped it"
        );
        assert!(
            !inst.capture_poller.is_running(),
            "and the poller that watched it went with the execution"
        );
        assert!(inst.capture_poller.handle().is_none());
    }

    /// A tool swap moves neither the lifecycle counter nor the capture generation, so a relaunch
    /// snapshot for the previous agent still looks mergeable. Applying it would leave the row
    /// holding that agent's execution, and its capture would be resolved from it.
    #[test]
    fn a_relaunch_snapshot_for_another_agent_is_refused() {
        let execution = ActiveExecution {
            capture_plugin: None,
            launch_id: "launch-1".into(),
            binding: crate::session::instance::ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: PathBuf::from("/tmp/swapped-tool"),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            },
            capture: None,
            container: None,
            container_cwd: None,
        };
        let mut before = Instance::new("swapped-tool", "/tmp/swapped-tool");
        before.tool = "claude".to_string();
        before.agent_session_id = Some("old-sid".to_string());
        before.omp_capture_generation = Some("generation-a".to_string());
        let mut relaunched = before.clone();
        relaunched.agent_session_id = Some("launch-sid".to_string());
        relaunched.omp_capture_generation = Some("generation-b".to_string());
        relaunched.active_execution = Some(execution);
        relaunched.last_start_time = Some(std::time::Instant::now());

        // The row swapped agent while the launch was in flight, which cleared its conversation.
        let mut live = before.clone();
        live.swap_tool("codex");
        assert_eq!(live.tool, "codex");
        assert!(
            live.active_execution.is_none(),
            "fixture: the swap dropped the execution"
        );

        live.merge_post_restart_with_baseline(&before, &relaunched);

        assert_eq!(live.tool, "codex");
        assert!(
            live.active_execution.is_none(),
            "the previous agent's execution is not installed on a row that no longer runs it"
        );
        assert!(
            !live.runs(&relaunched.tool, relaunched.active_execution.as_ref()),
            "and the row does not end up on the runtime the relaunch described"
        );
    }
}
