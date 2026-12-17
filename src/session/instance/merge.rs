//! Reconciling one in-memory `Instance` against another: peer writes,
//! runtime reloads, TUI edits, and tool swaps.

use super::*;

impl Instance {
    pub(crate) fn inherit_runtime(&mut self, mut prior: Self, preserve_errors: bool) {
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
    pub(crate) fn inherit_process_runtime_from_reload(&mut self, prior: Self) {
        self.capture_poller.adopt_reload(
            &prior.capture_poller,
            prior.held(),
            Held::new(&self.tool, self.active_execution.as_ref()),
            Unserved::Stop,
        );
        self.inherit_process_fields(prior);
    }

    /// Keep launch-owned process state without replacing a fresh status observation.
    pub(crate) fn inherit_process_runtime(&mut self, prior: Self) {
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
        self.capture_span = src.capture_span;
        self.status = src.status;
        // A launch decided before a peer archived the row reports a pane
        // the archive tore down.
        if self.is_archived() {
            self.settle_archived_status();
        }
        self.sandbox_info = src.sandbox_info.clone();
        self.capture_started_at = src.capture_started_at;
        self.launch_executable = src.launch_executable.clone();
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
    pub(crate) fn merge_runtime_from_reload(&mut self, previous: &Self) {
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
    pub(crate) fn merge_runtime_for_profile_move(&mut self, previous: &Self) {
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
    pub(crate) fn rebind_for_terminal_launch(&mut self) -> Result<(), LifecycleReservationError> {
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

    /// Switch tools, parking completed conversations per tool.
    /// Pending forks retain their target for launch-time namespace validation.
    pub(crate) fn swap_tool(&mut self, new_tool: &str) {
        if self.tool != new_tool {
            // A poller belongs to the agent that produced it. The row is about to drop the
            // execution, and nothing the old poller watches is the new agent's, so an execution
            // comparison cannot decide this one.
            self.capture_poller.clear();
        }
        if new_tool == self.tool {
            return;
        }
        if !matches!(self.resume_intent, ResumeIntent::Fork { .. }) {
            let outgoing = PriorToolSession {
                agent_session_id: self.agent_session_id.take(),
                agent_session_binding: self.agent_session_binding.take(),
                pi_session_path: self.pi_session_path.take(),
                acp_session_id: self.acp_session_id.take(),
            };
            if !outgoing.is_empty() {
                self.prior_tool_session_ids
                    .insert(self.tool.clone(), outgoing);
            }
            let restored = self
                .prior_tool_session_ids
                .remove(new_tool)
                .unwrap_or_default();
            self.set_agent_conversation(
                restored.agent_session_id,
                restored.agent_session_binding,
                restored.pi_session_path,
            );
            self.acp_session_id = restored.acp_session_id;
            self.resume_intent = ResumeIntent::Default;
            self.resume_binding = None;
        }
        self.adopt_tool(new_tool);

        self.acp_load_session_capable = None;
        self.resume_probe_failed_sid = None;
        self.active_execution = None;
        self.sandbox_launch = None;
        self.acp_effort = None;
        self.acp_model_config.clear();
        self.agent_model = None;
        self.agent_provider = None;
        self.import_pending = None;
        self.fork_pending = None;

        self.agent_name = None;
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

    /// [`Self::swap_account`] for a row whose `agent_name` may still launch another account of
    /// the agent (`launched`, as [`crate::session::conversation_carry::launched_account`]
    /// decides from the configuration). That name goes, unless it is the incoming tool itself.
    pub(crate) fn swap_account_from(&mut self, new_tool: &str, launched: bool) {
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
    pub(crate) fn merge_passive_status_patch(&mut self, id: &str, patch: &PassiveStatusPatch) {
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
        if pre.snoozed_until != post.snoozed_until {
            self.snoozed_until = post.snoozed_until;
        }
        if pre.pinned_at != post.pinned_at {
            self.pinned_at = post.pinned_at;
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
        // pin(): pinned=Some => archived=None, ignored=None, snoozed=None.
        if pinned_changed && post.pinned_at.is_some() {
            self.archived_at = None;
            self.ignored_at = None;
            self.snoozed_until = None;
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

    /// A reload or a committed profile move keeps the first-turn handoff claim.
    #[test]
    fn reload_and_profile_move_preserve_first_turn_handoff() {
        let mut previous = inst();
        previous.arm_first_turn_handoff("turn");
        previous.mark_first_turn_delivered();
        let handoff = previous.first_turn_handoff.clone();

        let mut reloaded = inst();
        reloaded.merge_runtime_from_reload(&previous);
        assert_eq!(reloaded.first_turn_handoff, handoff);

        let mut moved = inst();
        moved.merge_runtime_for_profile_move(&previous);
        assert_eq!(moved.first_turn_handoff, handoff);
    }

    /// An error that never reached disk survives a reload of the same turn of
    /// the same launch, legacy turns included, and marks no other turn.
    #[test]
    fn unpersisted_turn_error_survives_reload_of_the_same_turn_only() {
        let turn = |id: &str, text: &str, error: Option<&str>| PendingInitialTurn {
            text: text.into(),
            attachments: Vec::new(),
            synthesized: false,
            error: error.map(str::to_string),
            error_code: error.map(|_| "code".to_string()),
            id: id.into(),
            origin: crate::daemon::PromptOrigin::Unknown,
            origin_session: None,
        };
        for (prior_id, fresh_id, fresh_text, generation, kept) in [
            ("a", "a", "same", 0, true),
            ("a", "b", "same", 0, false),
            ("", "", "same", 0, true),
            ("", "", "other", 0, false),
            ("a", "a", "same", 1, false),
            ("", "", "same", 1, false),
        ] {
            let mut prior = inst();
            prior.pending_initial_turn = Some(turn(prior_id, "same", Some("not typed")));
            let mut fresh = inst();
            fresh.lifecycle_generation = generation;
            fresh.pending_initial_turn = Some(turn(fresh_id, fresh_text, None));
            fresh.inherit_process_runtime(prior);
            let got = fresh.pending_initial_turn.unwrap();
            let case = (prior_id, fresh_id, fresh_text, generation);
            assert_eq!(got.error.is_some(), kept, "{case:?}");
            assert_eq!(got.error_code.is_some(), kept, "{case:?}");
        }
    }

    #[test]
    fn acp_load_capability_belongs_to_structured_runtime_on_reload() {
        for (previous_view, fresh_view, capability, expected) in [
            (View::Structured, View::Structured, true, Some(true)),
            (View::Structured, View::Structured, false, Some(false)),
            (View::Structured, View::Terminal, true, None),
            (View::Structured, View::Terminal, false, None),
            (View::Terminal, View::Structured, true, None),
            (View::Terminal, View::Structured, false, None),
        ] {
            let mut previous = inst();
            previous.view = previous_view;
            previous.acp_load_session_capable = Some(capability);
            let mut fresh = inst();
            fresh.id = previous.id.clone();
            fresh.view = fresh_view;
            let mut native = fresh.clone();
            native.inherit_process_runtime(previous.clone());
            assert_eq!(
                native.acp_load_session_capable, expected,
                "native merge {previous_view:?} -> {fresh_view:?}, capability={capability}"
            );
            fresh.merge_runtime_from_reload(&previous);
            assert_eq!(
                fresh.acp_load_session_capable, expected,
                "TUI reload {previous_view:?} -> {fresh_view:?}, capability={capability}"
            );
        }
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

    fn running_poller(
        id: &str,
        tool: &str,
        execution: Option<ActiveExecution>,
    ) -> Arc<Mutex<SessionPoller>> {
        let mut poller =
            SessionPoller::new("omp-restarted".to_string(), tool.to_string(), execution);
        assert_eq!(
            poller.start(id.to_string(), Box::new(|| None), Box::new(|_| {}), None),
            crate::session::poller::PollerSpawn::Spawned
        );
        Arc::new(Mutex::new(poller))
    }

    fn stop(poller: &Arc<Mutex<SessionPoller>>) {
        poller
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .stop();
    }

    #[test]
    #[serial_test::serial]
    fn empty_launch_adoption_preserves_canonical_poller_and_next_observation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let mut canonical = Instance::new("canonical-poller", "/tmp/test");
        canonical.tool = "claude".into();
        canonical.source_profile = "compatible-canonical-poller".into();
        let storage = crate::session::Storage::new_unwatched(&canonical.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(canonical.clone());
                Ok(())
            })
            .unwrap();
        let launched = canonical.clone();
        let poller = running_poller(
            &canonical.id,
            &canonical.tool,
            canonical.active_execution.clone(),
        );
        canonical.capture_poller.set_handle(Some(poller.clone()));
        canonical.inherit_process_runtime(launched);
        assert!(
            canonical
                .capture_poller
                .handle()
                .is_some_and(|held| Arc::ptr_eq(held, &poller)),
            "an empty launch slot must not discard a compatible canonical watcher"
        );
        let sid = "11111111-2222-4333-8444-555555555555";
        poller
            .lock()
            .unwrap()
            .inject_test_update(&canonical.id, sid);
        let observed = canonical
            .capture_poller
            .handle()
            .unwrap()
            .lock()
            .unwrap()
            .latest_observation()
            .unwrap();
        assert_eq!(observed.1.sid, sid);
        crate::session::sync::capture_launched_session_id_blocking(
            &mut canonical,
            &crate::file_watch::FileWatchService::noop(),
            std::time::Duration::ZERO,
            false,
        );
        assert_eq!(canonical.agent_session_id.as_deref(), Some(sid));
        assert_eq!(
            storage.load().unwrap()[0].agent_session_id.as_deref(),
            Some(sid),
            "the retained canonical watcher must persist its next observation",
        );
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
    fn archive_through_every_merge_settles_live_status() {
        for status in [Status::Running, Status::Waiting, Status::Starting] {
            // User-action splice has no `status` arm, so archive() must settle it on disk.
            let mut pre = inst();
            pre.status = status;
            let mut post = pre.clone();
            post.archive();
            let mut disk = pre.clone();
            disk.status = Status::Waiting;
            disk.merge_user_action_diff(&pre, &post);
            assert!(disk.archived_at.is_some());
            assert_eq!(disk.status, Status::Idle, "diff {status:?}");

            // A stale poll or TUI snapshot must not land a live status on an archived row.
            let mut disk = inst();
            disk.archived_at = Some(Timestamp::now());
            disk.merge_passive_status_patch(&disk.id.clone(), &patch(status, None, None));
            assert_eq!(disk.status, Status::Idle, "patch {status:?}");

            let mut stored = inst();
            stored.archived_at = Some(Timestamp::now());
            let mut src = stored.clone();
            src.status = status;
            stored.merge_from_tui(&src);
            assert_eq!(stored.status, Status::Idle, "tui {status:?}");
        }
        // A resting status survives archive; an unarchived row keeps its live status.
        let mut pre = inst();
        pre.status = Status::Error;
        let mut post = pre.clone();
        post.archive();
        let mut disk = pre.clone();
        disk.merge_user_action_diff(&pre, &post);
        assert_eq!(disk.status, Status::Error);

        let mut pre = inst();
        pre.status = Status::Waiting;
        let mut post = pre.clone();
        post.title = "renamed".to_string();
        let mut disk = pre.clone();
        disk.merge_user_action_diff(&pre, &post);
        assert_eq!(disk.status, Status::Waiting);

        let mut disk = inst();
        disk.merge_passive_status_patch(&disk.id.clone(), &patch(Status::Waiting, None, None));
        assert_eq!(disk.status, Status::Waiting);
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
        live.merge_post_start(&disk);
        assert_eq!(live.lifecycle_generation, 8);
        assert_eq!(live.status, Status::Stopped);
        assert_eq!(
            (live.idle_entered_at, live.last_error.as_deref()),
            (None, None)
        );
        assert_eq!(live.capture_started_at, floor(2_000_000));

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
    #[serial_test::serial]
    fn merge_post_restart_with_baseline_follows_omp_generation_and_poller() {
        let mut before = Instance::new("omp-session", "/tmp/test");
        before.agent_session_id = Some("old-sid".to_string());
        before.omp_capture_generation = Some("generation-a".to_string());
        before.last_start_time =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
        let now = std::time::Instant::now();
        before.capture_poller.repair_mut().defer(now);
        before.capture_poller.repair_mut().defer(now);
        assert_eq!(before.capture_poller.repair().deferrals(), 2);
        let mut restarted = before.clone();
        restarted.omp_capture_generation = Some("generation-b".to_string());
        // A relaunch stamps its start time next to the schedule it clears (start.rs).
        restarted.last_start_time = Some(std::time::Instant::now());
        restarted.capture_poller.repair_mut().reset();
        let restarted_poller = running_poller(&before.id, "claude", None);
        restarted
            .capture_poller
            .set_handle(Some(restarted_poller.clone()));

        let mut live = before.clone();
        live.merge_post_restart_with_baseline(&before, &restarted);
        assert_eq!(live.omp_capture_generation.as_deref(), Some("generation-b"));
        assert!(live.capture_poller.handle().is_some());
        assert_eq!(live.capture_poller.repair().deferrals(), 0);

        // A relaunch that died before it reached its own poller step never installed one, so the
        // merge is handed the row's own handle on both sides. Nothing was adopted, yet the handle
        // is the row's: stopping it here would take the row's only watcher away, and no later walk
        // can install one for a pane the row never stopped watching.
        let mut dying_relaunch = before.clone();
        dying_relaunch.omp_capture_generation = Some("generation-b".to_string());
        dying_relaunch
            .capture_poller
            .set_handle(live.capture_poller.handle().cloned());
        let mut carried = before.clone();
        carried
            .capture_poller
            .set_handle(live.capture_poller.handle().cloned());
        carried.merge_post_restart_with_baseline(&before, &dying_relaunch);
        assert!(
            carried.capture_poller.is_running(),
            "a poller the relaunch merely carried over is the row's own and stays running"
        );

        let mut converged = before.clone();
        converged.agent_session_id = Some("peer-sid".to_string());
        converged.omp_capture_generation = Some("generation-b".to_string());
        converged.merge_post_restart_with_baseline(&before, &restarted);
        assert_eq!(converged.agent_session_id.as_deref(), Some("peer-sid"));
        assert!(converged.capture_poller.handle().is_some());

        // A concurrent third generation keeps its own id but adopts the running poller.
        let mut peer_relaunched = before.clone();
        peer_relaunched.omp_capture_generation = Some("peer-generation".to_string());
        peer_relaunched.merge_post_restart_with_baseline(&before, &restarted);
        assert_eq!(
            peer_relaunched.omp_capture_generation.as_deref(),
            Some("peer-generation")
        );
        assert!(Arc::ptr_eq(
            peer_relaunched.capture_poller.handle().unwrap(),
            &restarted_poller
        ));
        assert_eq!(peer_relaunched.capture_poller.repair().deferrals(), 0);

        // A relaunch that reached the launch stamp replaced the poller, so the schedule that
        // paced it goes with it, even though the live row's own walk had gone deeper since.
        let relaunched = restarted.clone();
        let mut live = before.clone();
        live.capture_poller.repair_mut().reprobe(now);
        live.capture_poller.repair_mut().reprobe(now);
        live.merge_post_restart_with_baseline(&before, &relaunched);
        assert!(
            live.capture_poller.repair().due(std::time::Instant::now()),
            "the row is due at once rather than waiting out the re-probe the relaunch replaced"
        );

        // A relaunch whose conversation moved under it still replaced the pane, so the row must
        // take its execution and its poller: a poller is only usable by a row holding the
        // execution it was installed for.
        let launch_2 = ActiveExecution {
            launch_id: "launch-2".into(),
            binding: crate::session::instance::ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: PathBuf::from("/tmp"),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            },
            capture: None,
            container: None,
            container_cwd: None,
        };
        let launch_2_poller = running_poller(&before.id, "claude", Some(launch_2.clone()));
        let mut relaunched = restarted.clone();
        relaunched
            .capture_poller
            .set_handle(Some(launch_2_poller.clone()));
        relaunched.active_execution = Some(launch_2.clone());
        let mut live = before.clone();
        live.agent_session_id = Some("peer-sid".to_string());
        live.merge_post_restart_with_baseline(&before, &relaunched);
        assert_eq!(
            live.active_execution.as_ref().map(|e| e.launch_id.as_str()),
            Some("launch-2"),
            "the pane the relaunch created is the row's, whatever became of the conversation"
        );
        assert!(
            Arc::ptr_eq(live.capture_poller.handle().unwrap(), &launch_2_poller),
            "and the poller it installed for that execution comes with it"
        );

        // A relaunch that brought no poller at all says nothing about the row's own, even when it
        // holds the very execution the row has: a third generation on both sides blocks the
        // adoption, so the row keeps the watcher its execution needs.
        let own = running_poller(&before.id, "claude", Some(launch_2.clone()));
        let mut peer = restarted.clone();
        peer.omp_capture_generation = Some("peer-generation".to_string());
        peer.active_execution = Some(launch_2.clone());
        peer.capture_poller.set_handle(None);
        let mut live = before.clone();
        live.omp_capture_generation = Some("live-generation".to_string());
        live.active_execution = Some(launch_2.clone());
        live.capture_poller.set_handle(Some(own.clone()));
        live.merge_post_restart_with_baseline(&before, &peer);
        assert!(
            Arc::ptr_eq(live.capture_poller.handle().unwrap(), &own),
            "the row keeps the watcher its own execution needs"
        );
        stop(&own);

        // A relaunch that replaced the pane without installing a poller carries the superseded
        // launch's own, which watches an execution the row is about to give up: it cannot keep
        // it, and the walk is the only thing that installs one for the pane it launched. The
        // adopt above already stopped that poller, so the schedule reset below is pinned against
        // a relaunch the rule must not consult for one.
        let outgoing = running_poller(&before.id, "claude", Some(launch_2.clone()));
        let mut relaunched = restarted.clone();
        relaunched.capture_poller.set_handle(Some(outgoing.clone()));
        relaunched.active_execution = Some(ActiveExecution {
            launch_id: "launch-3".into(),
            binding: crate::session::instance::ExecutionBinding {
                agent: "claude".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: PathBuf::from("/tmp"),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            },
            capture: None,
            container: None,
            container_cwd: None,
        });
        let mut live = before.clone();
        live.agent_session_id = Some("peer-sid".to_string());
        live.active_execution = Some(launch_2);
        live.capture_poller.set_handle(Some(outgoing.clone()));
        live.merge_post_restart_with_baseline(&before, &relaunched);
        assert_eq!(
            live.active_execution.as_ref().map(|e| e.launch_id.as_str()),
            Some("launch-3")
        );
        assert!(
            !live.capture_poller.is_running(),
            "the superseded launch's poller is stopped, so the walk can install one for launch-3"
        );
        assert!(
            live.capture_poller.handle().is_none(),
            "and it is not handed back beside the execution it cannot watch"
        );
        assert!(
            live.capture_poller.repair().due(std::time::Instant::now()),
            "and the row is due at once rather than waiting out the old schedule"
        );
        stop(&outgoing);

        // A relaunch that never got past its own poller step carries the row's own poller over,
        // and neither row holds an execution: the handle watches what the row already watches, so
        // the merge must leave it running.
        let carried = running_poller(&before.id, "claude", None);
        let mut failed_relaunch = before.clone();
        failed_relaunch
            .capture_poller
            .set_handle(Some(carried.clone()));
        let mut live = before.clone();
        live.capture_poller.set_handle(Some(carried.clone()));
        live.merge_post_restart_with_baseline(&before, &failed_relaunch);
        assert!(
            live.capture_poller.is_running(),
            "a poller the relaunch never got past must not be stopped by the merge"
        );
        stop(&carried);

        // A relaunch that reached its own poller step and could not claim the managed store left
        // a deadline and no handle at all, armed for the execution the row now holds. That is the
        // shape the deadline exists for, so the row takes it.
        let launch_deadline = now + std::time::Duration::from_secs(30);
        let mut deferred = restarted.clone();
        deferred.capture_poller.set_handle(None);
        deferred
            .capture_poller
            .set_retry_after(Some(launch_deadline));
        let mut live = before.clone();
        let stale_deadline = now + std::time::Duration::from_secs(7);
        live.capture_poller.set_retry_after(Some(stale_deadline));
        live.merge_post_restart_with_baseline(&before, &deferred);
        assert_eq!(
            live.capture_poller.retry_after(),
            Some(launch_deadline),
            "the row waits on the deadline the launch armed, not one armed for the old execution"
        );

        // The same launch, unstamped: it never re-evaluated the store, so its deadline is stale and
        // the row keeps whatever its own walk armed.
        let mut died_early = deferred.clone();
        died_early.last_start_time = before.last_start_time;
        let mut live = before.clone();
        let own_deadline = now + std::time::Duration::from_secs(3);
        live.capture_poller.set_retry_after(Some(own_deadline));
        live.merge_post_restart_with_baseline(&before, &died_early);
        assert_eq!(
            live.capture_poller.retry_after(),
            Some(own_deadline),
            "a launch that never stamped has not re-evaluated the store, so it speaks for nothing"
        );

        // A relaunch that died before the launch stamp says nothing about the schedule, and the
        // live row keeps what its own walk armed.
        let mut died_early = restarted.clone();
        died_early.last_start_time = before.last_start_time;
        let mut live = before.clone();
        live.capture_poller.repair_mut().reprobe(now);
        live.capture_poller.repair_mut().reprobe(now);
        live.merge_post_restart_with_baseline(&before, &died_early);
        assert_eq!(
            live.capture_poller.repair().current_reprobe_delay(),
            Some(std::time::Duration::from_secs(10)),
            "an unstamped relaunch leaves the live row's own schedule alone"
        );
        stop(&restarted_poller);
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
    fn passive_status_patch_only_advances_last_accessed_at() {
        let ts = Timestamp::now();
        let older = ts - crate::time::Duration::minutes(5);
        // (disk last_accessed_at, patch last_accessed_at, expected)
        for (disk_ts, patch_ts, expected) in [
            (None, None, None),
            (Some(ts), Some(older), Some(ts)),
            (Some(ts), Some(ts), Some(ts)),
            (Some(older), Some(ts), Some(ts)),
            (None, Some(ts), Some(ts)),
        ] {
            let mut disk = inst();
            disk.status = Status::Running;
            disk.last_accessed_at = disk_ts;
            disk.merge_passive_status_patch(
                &disk.id.clone(),
                &patch(Status::Idle, Some(older), patch_ts),
            );
            assert_eq!(disk.status, Status::Idle);
            assert_eq!(disk.idle_entered_at, Some(older));
            assert_eq!(
                disk.last_accessed_at, expected,
                "{disk_ts:?} <- {patch_ts:?}"
            );
        }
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
    fn merge_from_tui_takes_the_diff_base_pair_together() {
        let mut stored = inst();
        stored.base_branch_override = Some("old".to_string());
        stored.diff_base_generation = 2;

        let pre = stored.clone();
        let mut post = pre.clone();
        post.diff_base_generation = 3;
        post.base_branch_override = Some("new".to_string());
        stored.merge_user_action_diff(&pre, &post);
        assert_eq!(stored.base_branch_override.as_deref(), Some("new"));
        assert_eq!(stored.diff_base_generation, 3);

        // A clear changes only the override; a same-value write only the generation.
        let pre = stored.clone();
        let mut post = pre.clone();
        post.diff_base_generation = 4;
        stored.merge_user_action_diff(&pre, &post);
        assert_eq!(stored.base_branch_override.as_deref(), Some("new"));
        assert_eq!(stored.diff_base_generation, 4);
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

        inst.swap_tool("pi");
        assert_eq!(inst.tool, "pi");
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

    #[test]
    fn swap_tool_reresolves_detect_as() {
        const PROFILE: &str = "detect-as-swap-test";
        let _registry = install_aliases(
            PROFILE,
            &[("claude-personal", "claude"), ("codex-personal", "codex")],
        );
        for (tool, detect_as, new_tool, expected) in [
            ("claude", "", "claude-personal", "claude"),
            ("codex-personal", "codex", "claude-personal", "claude"),
            ("claude-personal", "claude", "codex", ""),
        ] {
            let mut inst = tool_instance(tool, "/tmp/x");
            inst.source_profile = PROFILE.to_string();
            inst.detect_as = detect_as.to_string();
            inst.swap_tool(new_tool);
            assert_eq!(inst.detect_as, expected, "{tool} -> {new_tool}");
        }
    }

    /// A tool swap gives the row no execution, so the poller it may still hold watches files the
    /// row no longer owns. Left running, it would be reported as this row's own start forever.
    #[test]
    fn swap_tool_stops_the_poller_of_the_execution_it_drops() {
        let mut inst = tool_instance("claude", "/home/user/project");
        let execution = ActiveExecution {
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

    /// A poller built while the row had no execution watches nothing that identifies the agent, so
    /// an execution comparison keeps it: only the tool says the watcher belongs to the old one.
    #[test]
    fn swap_tool_stops_a_poller_that_was_built_without_an_execution() {
        let mut inst = tool_instance("claude", "/home/user/project");
        let mut poller =
            SessionPoller::new(format!("test-tmux-{}", inst.id), "claude".to_string(), None);
        assert_eq!(
            poller.start(inst.id.clone(), Box::new(|| None), Box::new(|_| {}), None,),
            crate::session::poller::PollerSpawn::Spawned
        );
        inst.capture_poller
            .set_handle(Some(std::sync::Arc::new(std::sync::Mutex::new(poller))));
        assert!(inst.capture_poller.is_running());
        assert!(
            inst.active_execution.is_none(),
            "fixture: it watches no execution"
        );

        inst.swap_tool("codex");

        assert!(
            !inst.capture_poller.is_running(),
            "the old agent's watcher does not survive the swap, execution or not"
        );
        assert!(inst.capture_poller.handle().is_none());
    }

    /// A tool swap moves neither the lifecycle counter nor the capture generation, so a relaunch
    /// snapshot for the previous agent still looks mergeable. Applying it would leave the row
    /// holding that agent's execution, and its capture would be resolved from it.
    #[test]
    fn a_relaunch_snapshot_for_another_agent_is_refused() {
        let execution = ActiveExecution {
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
    #[test]
    fn terminal_error_metadata_is_transient_and_does_not_cross_generations() {
        let mut observed = Instance::new("error-evidence", "/tmp");
        observed.lifecycle_generation = 3;
        observed.last_error.set("provider request failed");
        let mut evidence = OperationErrorEvidence::new(
            ErrorEvidenceSource::TerminalText,
            ErrorOperation::TerminalObservation,
        );
        evidence.runtime = RuntimeEvidence::PaneAlive;
        evidence.generation = Some(ErrorEvidenceGeneration::TerminalLifecycle(3));
        observed.last_error_evidence = Some(evidence);
        let serialized = serde_json::to_string(&observed).unwrap();
        assert!(!serialized.contains("last_error"));
        let mut reloaded: Instance = serde_json::from_str(&serialized).unwrap();
        assert!(reloaded.last_error.is_none() && reloaded.last_error_evidence.is_none());
        reloaded.merge_runtime_from_reload(&observed);
        assert_eq!(reloaded.last_error_evidence, Some(evidence));
        reloaded.lifecycle_generation = 4;
        reloaded.merge_runtime_from_reload(&observed);
        assert_eq!(
            reloaded.last_error_evidence, None,
            "a newer launch cannot inherit stale evidence"
        );
    }

    /// A reload that moves the status away from what the capture described must not skip the next one.
    #[test]
    fn reload_keeps_capture_evidence_only_for_the_same_status() {
        for (fresh, want) in [(Status::Idle, Some(7)), (Status::Running, None)] {
            let mut prior = inst();
            prior.status = Status::Idle;
            prior.detection.captured_at = Some(7);
            let mut reloaded = inst();
            reloaded.status = fresh;
            reloaded.inherit_runtime(prior, false);
            assert_eq!(reloaded.detection.captured_at, want, "{fresh:?}");
        }
    }
    #[test]
    fn merge_from_tui_never_moves_last_idle_at_back() {
        let early = Timestamp::now() - crate::time::Duration::hours(2);
        let late = early + crate::time::Duration::hours(1);
        let mut stored = Instance::new("s", "/tmp/x");
        stored.last_idle_at = Some(late);
        let mut src = Instance::new("s", "/tmp/x");
        src.last_idle_at = Some(early);
        stored.merge_from_tui(&src);
        assert_eq!(stored.last_idle_at, Some(late));

        src.last_idle_at = Some(late + crate::time::Duration::hours(1));
        stored.merge_from_tui(&src);
        assert_eq!(stored.last_idle_at, src.last_idle_at);
    }
}
