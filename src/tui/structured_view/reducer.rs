//! Server-fed view state for the native TUI structured view: the daemon's
//! folded control state plus its ordered transcript rows. Nothing here
//! reduces the raw event stream any more.
//!
//! Since Tier 4 the ORDERED TRANSCRIPT (assistant messages, tool cards,
//! dividers, elicitation answers) is owned by the daemon: it folds the
//! event stream through `TranscriptModel` (`src/acp/transcript.rs`) once and
//! streams the built `TranscriptRow`s over the WS transcript channel (a
//! `transcript_snapshot` on connect, a `transcript_delta` per live event)
//! and via `GET /acp/replay?view=rows`. This reducer holds those rows in
//! `server_rows` and reconciles them by id; `render.rs` projects them to the
//! TUI's text presentation. The web reducer (`web/src/hooks/useAcpSession.ts`)
//! is the authoritative reference for this split.
//!
//! CONTROL state (turn flags, pending approvals / elicitations, usage, mode,
//! available commands, the plan snapshot, the compaction / cancel phases)
//! arrives the same way since Tier 1.3: the daemon folds `AcpState` once and
//! pushes it as a `reduced_state` frame, which
//! [`AcpTranscript::apply_reduced_state`] adopts wholesale. Notes:
//!
//! - Approvals are pure control state (`pending_approvals`), rendered as the
//!   modal approval shelf, not interleaved into the transcript. This matches
//!   the migrated web, whose `ActivityRow` union carries no approval kind:
//!   the tool card the approval gates already sits in `server_rows`.
//! - The two `resolve_*_locally` helpers are the only optimism left: they hide
//!   a card the user just answered until the server's list catches up.
//! - The context-loss notice is derived from the rows rather than latched
//!   from an event. See [`AcpTranscript::context_primer_pending`].

use crate::acp::elicitations::ElicitationKind;
use crate::acp::state::{
    AcpState, ArmedMonitor, AuthStatus, AvailableCommand, ConfigOptionDescriptor,
    ConfigOptionSwitchFailure, DiffPreview, IntegrationLostReason, LifecycleRunRecord, ModeInfo,
    PendingWakeup, PlanStepStatus, SessionNotice, SessionUsage, SubagentRecord, SubagentState,
};
use crate::acp::transcript::{
    label_handoff, merge_transcript_rows, patch_transcript_row, prepend_transcript_rows,
    upsert_transcript_row, TranscriptDelta, TranscriptRow, TranscriptRowKind,
};

#[derive(Debug, Clone)]
pub struct AcpTranscript {
    /// Independent daemon projection, never inferred from transcript terminals.
    pub provider_switch_outcome: Option<crate::acp::provider_switch::ProviderSwitchOutcome>,
    retired_provider_switch_ids: Vec<String>,
    provider_switch_unavailable: bool,
    pub session_id: String,
    /// Friendly session title hydrated from `/api/sessions`.
    pub session_title: Option<String>,
    /// Resolved ACP registry key shown in the header. Updated when the backend
    /// switches mid-session.
    pub agent_name: Option<String>,
    /// The daemon-owned ordered transcript, reconciled by row id from the WS
    /// `transcript_snapshot` / `transcript_delta` channel and the
    /// `?view=rows` replay. `render.rs` projects these to text; nothing here
    /// builds them. See the module docs. Private so every change bumps
    /// `projection_revision`, which the render cache keys on.
    server_rows: Vec<TranscriptRow>,
    /// Bumped on every change to what `render.rs` projects from this struct:
    /// the rows, and the subagent roster their cards read. A change that skips
    /// it leaves the cached transcript stale.
    projection_revision: u64,
    pub pending_approvals: Vec<PendingApproval>,
    /// Pending `AskUserQuestion` elicitations. The native TUI does not
    /// render the answer form (that is web-only); it surfaces a notice and
    /// lets the user skip/cancel so the agent's turn never hangs. See the
    /// `ElicitationRequested` arm.
    pub pending_elicitations: Vec<PendingElicitation>,
    /// Live status banner ("thinking…" / "compacting…"), shown only while a
    /// turn runs. Derived from the server's phase in `apply_reduced_state`.
    pub status_text: Option<String>,
    /// Agent-pushed advisories for the current turn. The daemon retires them;
    /// dismissal is local to this view, so it never clears another client.
    pub session_notices: Vec<SessionNotice>,
    /// Why the Agent's plugin integration failed mid-session; the daemon
    /// clears it when the session resets.
    pub integration_lost: Option<IntegrationLostReason>,
    /// Id of the agent's currently selected mode. `None` until the agent
    /// advertises one.
    pub current_mode: Option<String>,
    /// Permission modes the agent advertised (`ModesAvailable`). Drives
    /// the `m` mode picker; empty when the agent never announced any.
    pub available_modes: Vec<ModeInfo>,
    /// Agent-advertised config options; the `model_config` on/off ones (Fast
    /// mode, Ultracode) drive the `t` toggle picker and the status line.
    pub config_options: Vec<ConfigOptionDescriptor>,
    /// The adapter's latest rejection of a config-option pick, until a
    /// snapshot confirms the value.
    pub config_option_switch_failed: Option<ConfigOptionSwitchFailure>,
    /// Auth identity the agent reported for itself. `None` when it never
    /// reported, which renders as nothing rather than as logged out.
    pub auth_status: Option<AuthStatus>,
    /// Slash commands the agent has advertised. Drives the composer's
    /// `/` picker (followup #1018).
    pub available_commands: Vec<AvailableCommand>,
    /// Nonces of approvals / elicitations the user resolved here, held until
    /// the daemon's own pending list stops carrying them. See
    /// [`Self::apply_reduced_state`].
    locally_resolved: Vec<String>,
    /// Whether the agent is mid-turn. The composer reads it to decide whether
    /// Enter sends now or parks the prompt in the daemon's queue.
    pub turn_active: bool,
    /// Outstanding background sub-agents or Bash tasks. Display-only: combine
    /// with `turn_active` for the busy spinner, never for send-vs-park or Esc.
    pub background_agent_active: bool,
    background_subagent_active: bool,
    /// Open background tasks, workflow runs, wakeup and monitor, for the
    /// status-line badges.
    pub background_task_count: usize,
    pub lifecycle_runs: Vec<LifecycleRunRecord>,
    pub pending_wakeup: Option<PendingWakeup>,
    pub armed_monitor: Option<ArmedMonitor>,
    /// ACP subagents roster; titles and badges the parent tool cards. Private
    /// for the same reason as the rows: a write that skips the revision leaves
    /// the cached transcript showing a child's old state.
    subagents: Vec<SubagentRecord>,
    /// Whether the agent accepts `_session/steering`. When true the composer
    /// sends a mid-turn prompt straight through instead of parking it: the
    /// daemon injects it into the running turn. Re-derived as `false` on a
    /// respawn onto an adapter that lacks the capability, so it cannot go
    /// stale. See #2805.
    pub steering: bool,
    /// Whether a `/compact` cycle is running. The adapter goes silent for 90
    /// to 170 seconds in that window, so the composer must park a send rather
    /// than steer it: a summarization turn has nothing to steer and never
    /// answers the injected message. See #3219.
    pub compacting: bool,
    /// Whether a `session/cancel` is in flight. Only consulted by the
    /// composer's park decision: the daemon reads a prompt arriving mid-cancel
    /// as a wedged agent and escalates to a runner restart, so a steerable
    /// agent must still park here rather than route Stop-then-type into that
    /// path. See #2805 / #1727.
    pub cancelling: bool,
    /// Latest context-window usage / cost snapshot the agent reported.
    /// Rendered as a token meter in the status line, mirroring the web
    /// composer's usage chip.
    pub usage: Option<SessionUsage>,
    /// Latest plan snapshot. Kept separate from the append-only transcript so
    /// repeated progress updates render as one sticky summary instead of a
    /// growing stack of near-identical checklists.
    pub current_plan: Vec<PlanLine>,
    /// Seq to pass as `before` for the next older page of rows; 0 when no
    /// page has been loaded. Meaningful with [`Self::has_more_older`].
    pub oldest_seq: u64,
    /// Older history remains to page in over `?view=rows&before=`.
    pub has_more_older: bool,
    /// Highest seq applied from a `reduced_state` or `transcript_delta` frame.
    /// Used to drop stale frames.
    pub last_seq: u64,
    /// Highest seq the held rows are known to include, and the `since` cursor
    /// for reconnect. Unlike `last_seq`, a `reduced_state` does not advance it
    /// ahead of the rows.
    pub rows_seq: u64,
    /// Authority belongs only to an accepted live snapshot, never transcript
    /// replay or management transport presence. Revoked across reconnect.
    pub native_snapshot_seq: Option<u64>,
    /// Live host-only cancellation identity, revoked with the snapshot.
    pub host_prompt_intent: Option<uuid::Uuid>,
    /// Exact Original requests certified by the latest canonical live snapshot.
    /// These allow only a reply to that nonce, never general native input.
    pub original_decision_nonces: Vec<crate::acp::approvals::Nonce>,
    pub connection_ready: bool,
    pub connection_unavailable: Option<crate::acp::state::AcpConnectionUnavailability>,
    pub prompt_wake_eligible: bool,
}

/// A tool card the renderer builds from a server `tool_start` row (plus its
/// paired terminal row). No longer produced by this reducer; it is a pure
/// presentation view-model that `render::render_tool_lines` consumes, kept
/// here so the render helpers keep their existing shape.
#[derive(Debug, Clone)]
pub struct ToolCallRow {
    pub name: String,
    /// ACP `ToolKind` lowercased (`read` / `edit` / `delete` / `execute`
    /// / …), forwarded from `ToolCall::kind`. Drives the per-kind
    /// renderer in `render_tool_lines`; empty string falls back to the
    /// generic one-liner.
    pub kind: String,
    pub args: String,
    /// Structured per-file diffs the agent attached to the call (edit /
    /// apply_patch tools). When non-empty the renderer prefers these over
    /// the compact diff derived from `old_string`/`new_string` args.
    pub diffs: Vec<DiffPreview>,
    /// Header the agent or its profile supplied; replaces the raw name and target.
    pub presentation: Option<crate::acp::state::ToolPresentation>,
    pub completed: Option<ToolCompletion>,
}

#[derive(Debug, Clone)]
pub struct ToolCompletion {
    pub outcome: ToolOutcome,
    /// Empty string when the agent didn't ship a content body; the
    /// view layer falls back to a status word in that case.
    pub content: String,
    pub output_redacted: bool,
}

/// How a tool call ended. `Stopped` is not a failure: it is the turn-end
/// sweep closing a call the adapter left open (#1646), so it reads neutral,
/// matching the web's third tool-card status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOutcome {
    Ok,
    Error,
    Stopped,
}

#[derive(Debug, Clone)]
pub struct PlanLine {
    pub title: String,
    pub status: PlanStepStatus,
}

/// A pending approval, control state that drives the modal approval shelf.
/// Carries the full request payload (previously read off the inline
/// `ApprovalRow`) so the shelf renders without an approval transcript row:
/// the daemon transcript emits none, since the gated tool card already sits
/// in `server_rows`.
#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub nonce: String,
    pub title: String,
    pub kind: String,
    pub args: String,
    pub destructive: bool,
    /// Options the agent offered, kept so the option picker can render
    /// their labels and submit the chosen `option_id`. See #3741.
    pub options: Vec<crate::acp::approvals::ApprovalOption>,
    /// The options carry a question, so `a` opens the option picker
    /// instead of resolving allow-once.
    pub choice: bool,
}

#[derive(Debug, Clone)]
pub struct PendingElicitation {
    pub nonce: String,
    /// Human-readable prompt (the question text, or a lead-in for a
    /// multi-question form).
    pub message: String,
    /// The form's fields (answered natively via the `a` picker) or the link
    /// to open.
    pub kind: ElicitationKind,
}

/// Styling class for a divider / notice line the transcript projection
/// renders (session cleared, compacted, summary, context reset, ...).
#[derive(Debug, Clone, Copy)]
pub enum NoteKind {
    Info,
    Warning,
    Error,
}

impl AcpTranscript {
    /// The advertised Fast mode / Ultracode style on/off options.
    pub fn toggles(&self) -> impl Iterator<Item = &ConfigOptionDescriptor> {
        self.config_options
            .iter()
            .filter(|o| o.is_model_config_toggle())
    }

    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            provider_switch_outcome: None,
            retired_provider_switch_ids: Vec::new(),
            provider_switch_unavailable: false,
            session_title: None,
            agent_name: None,
            server_rows: Vec::new(),
            projection_revision: 0,
            pending_approvals: Vec::new(),
            pending_elicitations: Vec::new(),
            status_text: None,
            session_notices: Vec::new(),
            integration_lost: None,
            current_mode: None,
            available_modes: Vec::new(),
            config_options: Vec::new(),
            config_option_switch_failed: None,
            auth_status: None,
            available_commands: Vec::new(),
            locally_resolved: Vec::new(),
            steering: false,
            cancelling: false,
            compacting: false,
            turn_active: false,
            background_agent_active: false,
            background_task_count: 0,
            lifecycle_runs: Vec::new(),
            pending_wakeup: None,
            armed_monitor: None,
            background_subagent_active: false,
            subagents: Vec::new(),
            usage: None,
            current_plan: Vec::new(),
            oldest_seq: 0,
            has_more_older: false,
            last_seq: 0,
            rows_seq: 0,
            native_snapshot_seq: None,
            host_prompt_intent: None,
            original_decision_nonces: Vec::new(),
            connection_ready: false,
            connection_unavailable: None,
            prompt_wake_eligible: false,
        }
    }

    pub fn revoke_native_authority(&mut self) {
        self.native_snapshot_seq = None;
        self.host_prompt_intent = None;
        self.original_decision_nonces.clear();
        self.connection_ready = false;
        self.connection_unavailable = None;
        self.prompt_wake_eligible = false;
    }

    /// Reconcile a batch of server-folded transcript rows (a WS
    /// `transcript_snapshot`, or a `?view=rows` replay) into `server_rows`
    /// by id. Idempotent, so the connect snapshot overlapping the initial
    /// replay is a no-op. See [`upsert_transcript_row`].
    pub fn merge_server_rows(&mut self, rows: Vec<TranscriptRow>) {
        merge_transcript_rows(&mut self.server_rows, rows);
        crate::acp::transcript::project_transcript_clear_boundaries(&mut self.server_rows);
        self.projection_revision += 1;
    }

    /// Insert older rows in front of the ones held; see [`prepend_transcript_rows`].
    pub fn prepend_older_rows(&mut self, rows: Vec<TranscriptRow>) {
        prepend_transcript_rows(&mut self.server_rows, rows);
        crate::acp::transcript::project_transcript_clear_boundaries(&mut self.server_rows);
        self.projection_revision += 1;
    }

    /// Label a held prompt whose failed handoff no row update brought: its row
    /// lay below the socket's replay.
    pub fn label_failed_handoff(&mut self, event: &crate::acp::state::Event) {
        if let crate::acp::state::Event::PromptHandoffFailed { row_id, failure } = event {
            if label_handoff(&mut self.server_rows, row_id, failure).is_some() {
                self.projection_revision += 1;
            }
        }
    }

    /// The ordered transcript rows, as the daemon folded them.
    pub fn rows(&self) -> &[TranscriptRow] {
        &self.server_rows
    }

    /// Replace the whole row buffer (a replay reseed, or a fold this view
    /// built itself in the retained reader).
    pub fn set_rows(&mut self, rows: Vec<TranscriptRow>) {
        self.server_rows = rows;
        crate::acp::transcript::project_transcript_clear_boundaries(&mut self.server_rows);
        self.projection_revision += 1;
    }

    /// Identifies the projected content for render caching: it changes with
    /// every row write and roster change, so an unchanged value means an
    /// unchanged projection.
    pub fn projection_revision(&self) -> u64 {
        self.projection_revision
    }

    /// The subagent roster, as the daemon last folded it.
    pub fn subagents(&self) -> &[SubagentRecord] {
        &self.subagents
    }

    /// Replace the subagent roster. A child's state closes or reopens its
    /// parent's card without a row delta, so this bumps the revision too.
    pub fn set_subagents(&mut self, subagents: Vec<SubagentRecord>) {
        if self.subagents != subagents {
            self.subagents = subagents;
            self.projection_revision += 1;
        }
    }

    /// Apply one incremental transcript row change (a WS `transcript_delta`):
    /// `Append`/`Patch` upsert by id, `Remove` drops the row. `Append` uses
    /// the same reconcile as the snapshot so a live append that raced a
    /// replayed row does not double it. Advances `last_seq` to `seq`, never
    /// back.
    pub fn apply_transcript_delta(&mut self, seq: u64, delta: TranscriptDelta) {
        self.last_seq = self.last_seq.max(seq);
        // One event can change several rows, so its own seq is not complete yet.
        self.rows_seq = self.rows_seq.max(seq.saturating_sub(1));
        match delta {
            TranscriptDelta::Append(row) => upsert_transcript_row(&mut self.server_rows, row),
            TranscriptDelta::Patch { row, .. } => patch_transcript_row(&mut self.server_rows, row),
            TranscriptDelta::Remove(id) => self.server_rows.retain(|r| r.id != id),
        }
        crate::acp::transcript::project_transcript_clear_boundaries(&mut self.server_rows);
        self.projection_revision += 1;
    }

    /// Snapshots are complete; revisions only order updates to the same switch.
    pub fn apply_provider_switch_outcome(
        &mut self,
        outcome: crate::acp::provider_switch::ProviderSwitchOutcome,
    ) {
        if outcome.version != 1
            || outcome.session_id != self.session_id
            || self
                .retired_provider_switch_ids
                .contains(&outcome.switch_id)
        {
            return;
        }
        if let Some(previous) = &self.provider_switch_outcome {
            if previous.switch_id == outcome.switch_id {
                if previous.revision > outcome.revision {
                    return;
                }
                if previous.revision == outcome.revision {
                    self.provider_switch_unavailable = false;
                    return;
                }
            } else {
                self.retired_provider_switch_ids
                    .push(previous.switch_id.clone());
            }
        }
        self.provider_switch_unavailable = false;
        self.provider_switch_outcome = Some(outcome);
    }

    pub fn provider_switch_unavailable(&mut self, switch_id: &str, temporary: bool) {
        if switch_id.is_empty() && temporary {
            self.provider_switch_unavailable = true;
            return;
        }
        if self
            .provider_switch_outcome
            .as_ref()
            .is_some_and(|o| o.switch_id == switch_id)
        {
            if !temporary {
                self.provider_switch_outcome = None;
                self.retired_provider_switch_ids.push(switch_id.to_owned());
            }
            self.provider_switch_unavailable = true;
        }
    }

    /// Bounded, nonblocking status; the existing reset row remains the loss warning.
    pub fn provider_switch_notice(&self) -> Option<&'static str> {
        use crate::acp::provider_switch::ProviderSwitchOutcomeState;
        if self.provider_switch_unavailable {
            return Some("Provider switch status unavailable; conversation access unconfirmed.");
        }
        let outcome = self.provider_switch_outcome.as_ref()?;
        match outcome.state {
            ProviderSwitchOutcomeState::Switching => {
                Some("Provider switch starting; conversation access not yet confirmed.")
            }
            ProviderSwitchOutcomeState::Pending => Some(
                "Waiting for a message to confirm conversation access. You can keep messaging.",
            ),
            ProviderSwitchOutcomeState::Validated => None,
            ProviderSwitchOutcomeState::Reset => (!self
                .server_rows
                .iter()
                .any(|r| matches!(r.kind, TranscriptRowKind::ContextReset)))
            .then_some("Agent lost its prior model context after the provider switch."),
            ProviderSwitchOutcomeState::Refused if outcome.committed => Some(
                "New provider refused the conversation. Switch back with `aoe acp switch-provider`, or recover in the web dashboard.",
            ),
            ProviderSwitchOutcomeState::Refused => {
                Some("New provider refused the conversation. Still on the previous provider.")
            }
            ProviderSwitchOutcomeState::Interrupted => {
                Some("Provider switch observation interrupted. Conversation access is unconfirmed.")
            }
            ProviderSwitchOutcomeState::Superseded => {
                Some("Another switch replaced this one before conversation access was confirmed.")
            }
            ProviderSwitchOutcomeState::Failed => {
                Some("Provider switch failed. Conversation access is unconfirmed.")
            }
        }
    }

    /// Drop the transcript rows ahead of a `?view=rows` rebuild, used when the
    /// daemon signals `lagged` and rows we never saw may have been evicted.
    /// Control state is left alone here because the daemon repairs it at the
    /// source: on a lag it re-folds the session from the event store and
    /// pushes a corrected `reduced_state`, so the next frame is authoritative.
    pub fn drop_rows(&mut self) {
        self.server_rows.clear();
        self.oldest_seq = 0;
        self.rows_seq = 0;
        self.has_more_older = false;
        self.projection_revision += 1;
    }

    /// Forget the cursor and rows when the server reports our cursor is
    /// outside its retained history. The snapshots that follow carry the
    /// retained head, which may be below the old cursor, and must be applied.
    pub fn reset_for_resync(&mut self) {
        self.revoke_native_authority();
        self.last_seq = 0;
        self.drop_rows();
    }

    /// Optimistically clear an approval card by nonce after the resolve
    /// POST succeeded (204) or the daemon reported the nonce already gone
    /// (404), instead of waiting on the `ApprovalResolved` broadcast, which
    /// the seq dedupe can swallow and leave the card stuck. Mirrors the
    /// `ApprovalResolved` event arm. See #1821.
    pub fn resolve_approval_locally(&mut self, nonce: &str) {
        self.pending_approvals.retain(|p| p.nonce != nonce);
        self.locally_resolved.push(nonce.to_string());
    }

    /// Optimistically clear a pending elicitation after the skip/cancel
    /// POST succeeded (or 404'd), mirroring `resolve_approval_locally`.
    pub fn resolve_elicitation_locally(&mut self, nonce: &str) {
        self.pending_elicitations.retain(|p| p.nonce != nonce);
        self.locally_resolved.push(nonce.to_string());
    }

    /// The newest running subagent that accepts `session/cancel`.
    pub fn stoppable_subagent(&self) -> Option<&SubagentRecord> {
        self.subagents.iter().rev().find(|record| {
            record.cancel_capable
                && matches!(
                    record.state,
                    SubagentState::Running | SubagentState::RequiresAction
                )
        })
    }

    /// Adopt the daemon's folded control state, carried by a WS
    /// `reduced_state` frame on connect and after events that change it. This is the
    /// whole control reduction now: nothing here folds raw events, so the
    /// native view and the web render the same server-derived truth.
    ///
    /// A frame older than the last one applied is dropped, so a snapshot that
    /// races live deltas cannot rewind the view.
    ///
    /// `unchanged` names cold fields the server omitted because this
    /// connection already holds them; they arrive as empty defaults, so
    /// adopting them blindly would blank the pickers.
    pub fn apply_reduced_state(&mut self, seq: u64, state: AcpState, unchanged: &[String]) {
        if seq < self.last_seq {
            tracing::debug!(
                target: "acp.tui.reducer",
                session = %self.session_id,
                seq,
                last_seq = self.last_seq,
                "dropped stale reduced_state frame"
            );
            return;
        }
        self.last_seq = seq;
        self.native_snapshot_seq = Some(seq);
        self.original_decision_nonces = state.original_decision_nonces;
        self.connection_unavailable = state.connection_unavailable;
        // The socket handshake excludes old daemons that omit readiness.
        self.connection_ready = state.connection_ready && self.connection_unavailable.is_none();
        self.prompt_wake_eligible =
            state.prompt_wake_eligible == Some(true) && self.connection_unavailable.is_none();
        self.host_prompt_intent = state
            .host_prompt_intent
            .filter(|_| self.connection_unavailable.is_none());

        let holds = |field: &str| unchanged.iter().any(|f| f == field);
        if !holds("background_agents") {
            self.background_subagent_active = state
                .background_agents
                .iter()
                .any(|agent| agent.ended_at.is_none());
        }
        self.background_agent_active = self.background_subagent_active
            || state
                .background_tasks
                .iter()
                .any(|t| t.status == crate::acp::state::BackgroundTaskStatus::Running)
            || !state.lifecycle_runs.is_empty()
            || state.subagents.iter().any(|s| s.state.is_active());
        self.background_task_count = state
            .background_tasks
            .iter()
            .filter(|t| t.status == crate::acp::state::BackgroundTaskStatus::Running)
            .count();
        self.lifecycle_runs = state.lifecycle_runs;
        self.pending_wakeup = state.pending_wakeup;
        self.armed_monitor = state.armed_monitor;
        self.set_subagents(state.subagents);
        self.agent_name = Some(state.agent.0);
        self.turn_active = state.turn_active;
        self.steering = state.steering;
        self.cancelling = state.cancelling;
        self.compacting = state.compacting;
        self.usage = state.usage;
        if !holds("available_commands") {
            self.available_commands = state.available_commands;
        }
        if !holds("available_modes") {
            self.available_modes = state.available_modes;
        }
        if !holds("config_options") {
            self.config_options = state.config_options;
        }
        self.config_option_switch_failed = state.config_option_switch_failed;
        self.session_notices = state.session_notices;
        self.integration_lost = state.integration_lost;
        self.current_mode = state.current_mode_id;
        self.auth_status = state.auth_status;
        self.current_plan = state
            .current_plan
            .map(|plan| {
                plan.steps
                    .into_iter()
                    .map(|s| PlanLine {
                        title: s.title,
                        status: s.status,
                    })
                    .collect()
            })
            .unwrap_or_default();

        // The status banner only renders while a turn is running or a
        // background sub-agent is active, so the phases that end one
        // (stopped, startup / prompt errors) never reach the screen.
        // Compaction outranks thinking: the adapter goes silent for 90 to
        // 170 seconds there and the user needs to know why.
        self.status_text = if state.compacting {
            Some("compacting…".to_string())
        } else if state.thinking.is_some() {
            Some("thinking…".to_string())
        } else {
            None
        };

        // A locally-resolved card stays hidden until the daemon's own list
        // agrees. The shelf clears on the resolve POST's 204/404 rather than
        // waiting for the broadcast (#1821), and without this filter the very
        // next event's reduced state would paint the card straight back.
        let still_pending: Vec<&str> = state
            .pending_approvals
            .iter()
            .map(|a| a.nonce.0.as_str())
            .chain(
                state
                    .pending_elicitations
                    .iter()
                    .map(|e| e.nonce.0.as_str()),
            )
            .collect();
        self.locally_resolved
            .retain(|n| still_pending.contains(&n.as_str()));

        self.pending_approvals = state
            .pending_approvals
            .into_iter()
            .filter(|a| !self.locally_resolved.contains(&a.nonce.0))
            .map(|a| PendingApproval {
                nonce: a.nonce.0,
                title: a.tool_call.name,
                kind: a.tool_call.kind,
                args: a.tool_call.args_preview,
                destructive: a.destructive,
                options: a.options,
                choice: a.choice,
            })
            .collect();
        self.pending_elicitations = state
            .pending_elicitations
            .into_iter()
            .filter(|e| !self.locally_resolved.contains(&e.nonce.0))
            .map(|e| PendingElicitation {
                nonce: e.nonce.0,
                message: e.message,
                kind: e.kind,
            })
            .collect();
    }

    /// Derived from the rows, so it survives a reconnect with no client-side
    /// latch: a reset with no prompt after it means the context is gone. A
    /// session that was never prompted has nothing to re-prime, so a pre-prompt
    /// reset (an isolated native history, a refused fork) is a message without
    /// a badge, which is what the dashboard's own gate does.
    pub fn context_primer_pending(&self) -> bool {
        let prompted = self.server_rows.iter().any(|row| {
            matches!(
                row.kind,
                TranscriptRowKind::UserPrompt | TranscriptRowKind::UserDiffComments
            )
        });
        prompted
            && self
                .server_rows
                .iter()
                .rev()
                .find_map(|row| match row.kind {
                    TranscriptRowKind::ContextReset => Some(true),
                    TranscriptRowKind::UserPrompt | TranscriptRowKind::UserDiffComments => {
                        Some(false)
                    }
                    _ => None,
                })
                .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::approvals::{Approval, Nonce};
    use crate::acp::elicitations::{Elicitation, ElicitationKind};
    use crate::acp::event_sender::{EventMetadata, EventScope};
    use crate::acp::state::{AcpSessionId, AgentName, Event, Plan, PlanStep, ToolCall};
    use crate::acp::transcript::TranscriptModel;
    use crate::time::Timestamp;

    fn tool(id: &str, name: &str) -> ToolCall {
        ToolCall {
            prompt: None,
            id: id.into(),
            name: name.into(),
            kind: "execute".into(),
            args_preview: "ls".into(),
            started_at: Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            tool_presentation: None,
            diffs: Vec::new(),
        }
    }

    fn server_rows(events: &[Event]) -> Vec<TranscriptRow> {
        let mut model = TranscriptModel::new();
        let metadata = EventMetadata::history();
        for (index, event) in events.iter().enumerate() {
            model.apply_scoped_event(index as u64 + 1, event, &metadata);
        }
        model.rows().to_vec()
    }

    fn reduced(events: &[Event]) -> AcpState {
        let mut state = AcpState::new(
            AcpSessionId("s-1".into()),
            AgentName("claude".into()),
            Some("claude-opus-5".into()),
        );
        let metadata = EventMetadata {
            scope: EventScope::SessionCurrent,
            ..EventMetadata::history()
        };
        for event in events {
            state
                .apply_scoped_event(state.last_seq.saturating_add(1), event, &metadata)
                .expect("apply ok");
        }
        state
    }

    fn approval(nonce: &str) -> Approval {
        Approval {
            nonce: Nonce(nonce.into()),
            tool_call: tool("t-1", "Edit a file"),
            destructive: true,
            options: Vec::new(),
            choice: false,
            plan: None,
            requested_at: Timestamp::now(),
            resolved: None,
        }
    }

    /// Every control field the view renders comes off the frame verbatim: the
    /// TUI holds no derivation of its own any more, so a mapping slip here is
    /// the whole class of bug this tier can still introduce.
    #[test]
    fn reduced_state_maps_every_rendered_control_field() {
        let mut t = AcpTranscript::new("s-1");
        let mut s = reduced(&[
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                prompt_id: None,
                text: "go".into(),
                attachments: vec![],
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::PromptCapabilities {
                steering: true,
                image: false,
                audio: false,
                embedded_context: false,
                load_session: None,
            },
            Event::CancelRequested {
                escalates_at: Timestamp::now(),
            },
            Event::ModesAvailable {
                current_mode_id: "plan".into(),
                modes: vec![ModeInfo {
                    id: "plan".into(),
                    name: "Plan".into(),
                    description: None,
                }],
            },
            Event::AvailableCommandsUpdated {
                commands: vec![AvailableCommand {
                    name: "review".into(),
                    description: "Review".into(),
                    accepts_input: true,
                    input_hint: None,
                }],
            },
            Event::PlanUpdated {
                plan: Plan {
                    plan_id: "p-1".into(),
                    version: 1,
                    steps: vec![PlanStep {
                        id: "s-1".into(),
                        title: "Step one".into(),
                        detail: None,
                        status: PlanStepStatus::InProgress,
                    }],
                },
            },
            Event::UsageUpdated {
                usage: SessionUsage {
                    used: 5_000,
                    size: 200_000,
                    cost: None,
                },
            },
        ]);
        s.connection_ready = true;
        s.pending_approvals = vec![approval("n-1")];
        s.pending_elicitations = vec![Elicitation {
            nonce: Nonce("n-2".into()),
            message: "Which one?".into(),
            title: None,
            description: None,
            tool_call_id: None,
            kind: ElicitationKind::Form {
                questions: Vec::new(),
            },
            requested_at: Timestamp::now(),
            resolved: None,
        }];

        t.apply_reduced_state(9, s, &[]);

        assert_eq!(t.last_seq, 9);
        assert_eq!(t.agent_name.as_deref(), Some("claude"));
        assert!(t.turn_active && t.steering && t.cancelling);
        assert!(t.connection_ready);
        assert!(!t.compacting);
        assert_eq!(t.usage.as_ref().map(|u| u.used), Some(5_000));
        assert_eq!(t.current_mode.as_deref(), Some("plan"));
        assert_eq!(t.available_modes.len(), 1);
        assert_eq!(t.available_commands.len(), 1);
        assert_eq!(t.current_plan.len(), 1);
        assert_eq!(t.current_plan[0].title, "Step one");
        // Approvals carry the whole request: the shelf renders from these
        // fields, since the transcript holds no approval row.
        assert_eq!(t.pending_approvals.len(), 1);
        assert_eq!(t.pending_approvals[0].nonce, "n-1");
        assert_eq!(t.pending_approvals[0].title, "Edit a file");
        assert_eq!(t.pending_approvals[0].kind, "execute");
        assert_eq!(t.pending_approvals[0].args, "ls");
        assert!(t.pending_approvals[0].destructive);
        assert_eq!(t.pending_elicitations.len(), 1);
        assert_eq!(t.pending_elicitations[0].message, "Which one?");
    }

    #[test]
    fn reduced_state_carries_lifecycle_badges_and_their_end() {
        use crate::acp::state::WorkflowProgress;
        let at = crate::time::Timestamp::now();
        let open = reduced(&[
            Event::BackgroundTaskStarted {
                task_id: "g".into(),
                tool_call_id: None,
                description: None,
                workflow: None,
                started_at: None,
            },
            Event::WorkflowRunStarted {
                run_id: "r".into(),
                started_at: None,
            },
            Event::WorkflowRunProgress {
                run_id: "r".into(),
                progress: WorkflowProgress {
                    label: Some("build".into()),
                    completed: Some(2),
                    total: Some(5),
                },
            },
            Event::WakeupScheduled {
                at,
                reason: Some("check ci".into()),
                tool_call_id: None,
            },
            Event::MonitorArmed {
                description: Some("tail logs".into()),
                timeout_ms: None,
                tool_call_id: None,
            },
        ]);
        let mut t = AcpTranscript::new("s-1");
        t.apply_reduced_state(1, open, &[]);
        assert_eq!(t.background_task_count, 1);
        assert_eq!(t.lifecycle_runs.len(), 1);
        assert_eq!(
            t.lifecycle_runs[0].progress.as_ref().unwrap().completed,
            Some(2)
        );
        assert_eq!(
            t.pending_wakeup.as_ref().unwrap().reason.as_deref(),
            Some("check ci")
        );
        assert_eq!(
            t.armed_monitor.as_ref().unwrap().description.as_deref(),
            Some("tail logs")
        );
        assert!(t.background_agent_active);

        t.apply_reduced_state(2, reduced(&[]), &[]);
        assert_eq!(t.background_task_count, 0);
        assert!(t.lifecycle_runs.is_empty());
        assert!(t.pending_wakeup.is_none() && t.armed_monitor.is_none());
        assert!(!t.background_agent_active);
    }

    #[test]
    fn stoppable_subagent_is_the_newest_running_cancel_capable() {
        use crate::acp::state::{SubagentRecord, SubagentState::*};
        let record = |id: &str, state, cancel_capable| SubagentRecord {
            session_id: id.into(),
            parent_session_id: "s-1".into(),
            provenance: None,
            parent_tool_call_id: None,
            title: None,
            description: None,
            state,
            stop_reason: None,
            error: None,
            cancel_capable,
            model: None,
            background: false,
            runs: 0,
        };
        let cases = [
            (vec![], None),
            (
                vec![record("a", Idle, true), record("b", Unknown, true)],
                None,
            ),
            (vec![record("a", Running, false)], None),
            (
                vec![record("a", Running, true), record("b", Idle, true)],
                Some("a"),
            ),
            (
                vec![
                    record("a", Running, true),
                    record("b", RequiresAction, true),
                ],
                Some("b"),
            ),
            (
                vec![record("a", Running, true), record("b", Running, false)],
                Some("a"),
            ),
        ];
        for (roster, want) in cases {
            let mut t = AcpTranscript::new("s-1");
            t.set_subagents(roster);
            assert_eq!(t.stoppable_subagent().map(|r| r.session_id.as_str()), want);
        }
    }

    /// The shelf clears on the resolve POST's 204/404 rather than waiting for
    /// the broadcast (#1821). Without the optimistic filter the next event's
    /// reduced state would paint the answered card straight back.
    #[test]
    fn locally_resolved_card_stays_hidden_until_the_server_agrees() {
        let mut t = AcpTranscript::new("s-1");
        let mut with_approval = reduced(&[]);
        with_approval.pending_approvals = vec![approval("n-1")];
        t.apply_reduced_state(1, with_approval.clone(), &[]);
        assert_eq!(t.pending_approvals.len(), 1);

        t.resolve_approval_locally("n-1");
        assert!(t.pending_approvals.is_empty());

        // An unrelated event still lists the approval: the daemon has not
        // processed the resolve yet.
        t.apply_reduced_state(2, with_approval, &[]);
        assert!(
            t.pending_approvals.is_empty(),
            "a locally-resolved card must not come back"
        );

        // Once the daemon drops it, the local memory of it goes too, so a
        // later approval reusing the nonce is not swallowed.
        t.apply_reduced_state(3, reduced(&[]), &[]);
        assert!(t.pending_approvals.is_empty());
        let mut again = reduced(&[]);
        again.pending_approvals = vec![approval("n-1")];
        t.apply_reduced_state(4, again, &[]);
        assert_eq!(t.pending_approvals.len(), 1, "the filter must not latch");
    }

    #[test]
    fn provider_switch_snapshots_survive_resync_without_reopening_retired_operations() {
        use crate::acp::provider_switch::{ProviderSwitchOutcome, ProviderSwitchOutcomeState};
        let pending = ProviderSwitchOutcome {
            version: 1,
            switch_id: "old".into(),
            session_id: "s-1".into(),
            provider: "vertex".into(),
            revision: 4,
            state: ProviderSwitchOutcomeState::Pending,
            committed: true,
            context_reset: None,
            reason: None,
            validation: None,
            successor_switch_id: None,
        };
        let mut transcript = AcpTranscript::new("s-1");
        transcript.apply_provider_switch_outcome(pending.clone());
        transcript.reset_for_resync();
        assert_eq!(transcript.provider_switch_outcome.as_ref(), Some(&pending));
        let mut newer = pending.clone();
        newer.switch_id = "new".into();
        newer.revision = 1;
        transcript.apply_provider_switch_outcome(newer.clone());
        transcript.apply_provider_switch_outcome(pending.clone());
        transcript.provider_switch_unavailable("old", false);
        assert_eq!(transcript.provider_switch_outcome.as_ref(), Some(&newer));
        newer.revision = 2;
        newer.state = ProviderSwitchOutcomeState::Validated;
        newer.context_reset = Some(false);
        transcript.apply_provider_switch_outcome(newer.clone());
        let mut stale = newer.clone();
        stale.revision = 1;
        stale.state = ProviderSwitchOutcomeState::Pending;
        transcript.apply_provider_switch_outcome(stale);
        assert_eq!(transcript.provider_switch_outcome.as_ref(), Some(&newer));
        assert!(transcript.provider_switch_notice().is_none());
        assert!(!transcript.turn_active);
        transcript.provider_switch_unavailable("new", true);
        assert!(transcript.provider_switch_notice().is_some());
        transcript.apply_provider_switch_outcome(newer.clone());
        assert!(transcript.provider_switch_notice().is_none());
        transcript.provider_switch_unavailable("new", false);
        transcript.apply_provider_switch_outcome(newer);
        assert!(transcript.provider_switch_outcome.is_none());
        assert!(transcript
            .provider_switch_notice()
            .unwrap()
            .contains("unconfirmed"));
    }

    #[test]
    fn provider_switch_reset_reuses_the_existing_context_reset_row() {
        use crate::acp::provider_switch::{ProviderSwitchOutcome, ProviderSwitchOutcomeState};
        let mut transcript = AcpTranscript::new("s-1");
        transcript.apply_provider_switch_outcome(ProviderSwitchOutcome {
            version: 1,
            switch_id: "reset".into(),
            session_id: "s-1".into(),
            provider: "vertex".into(),
            revision: 4,
            state: ProviderSwitchOutcomeState::Reset,
            committed: true,
            context_reset: Some(true),
            reason: None,
            validation: None,
            successor_switch_id: None,
        });
        assert!(transcript
            .provider_switch_notice()
            .unwrap()
            .contains("lost"));
        transcript.merge_server_rows(server_rows(&[Event::SessionContextReset {
            reason: "The previous conversation could not be resumed".into(),
        }]));
        assert!(transcript.provider_switch_notice().is_none());
        assert_eq!(transcript.rows().len(), 1);
    }

    #[test]
    fn reset_for_resync_accepts_a_snapshot_below_the_old_cursor() {
        let mut t = AcpTranscript::new("s-1");
        t.apply_reduced_state(20, reduced(&[]), &[]);
        t.merge_server_rows(server_rows(&[Event::AgentMessageChunk {
            text: "gone".into(),
            message_id: None,
        }]));

        t.reset_for_resync();
        let mut head = reduced(&[]);
        head.turn_active = true;
        t.apply_reduced_state(8, head, &[]);
        assert_eq!(t.last_seq, 8);
        assert!(t.turn_active, "the head-8 snapshot is applied");
        assert!(t.server_rows.is_empty(), "stale rows are dropped");

        let mut next = reduced(&[]);
        next.turn_active = false;
        t.apply_reduced_state(9, next, &[]);
        assert_eq!(t.last_seq, 9);
        assert!(!t.turn_active, "the following frame is applied");
    }

    #[test]
    fn apply_transcript_delta_appends_patches_and_removes() {
        let mut t = AcpTranscript::new("s-1");
        let rows = server_rows(&[
            Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                prompt_id: None,
                text: "hi".into(),
                attachments: Vec::new(),
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
            Event::AgentMessageChunk {
                text: "one".into(),
                message_id: None,
            },
        ]);
        // Append each row via a delta.
        for row in rows.clone() {
            t.apply_transcript_delta(0, TranscriptDelta::Append(row));
        }
        assert_eq!(t.server_rows.len(), 2);
        // An Append with an id already present is idempotent, not a dupe.
        t.apply_transcript_delta(0, TranscriptDelta::Append(rows[0].clone()));
        assert_eq!(t.server_rows.len(), 2);
        // Patch replaces the matching row's payload.
        let mut patched = rows[1].clone();
        patched.text = "one-edited".into();
        t.apply_transcript_delta(
            0,
            TranscriptDelta::Patch {
                id: patched.id.clone(),
                row: patched.clone(),
            },
        );
        assert_eq!(
            t.server_rows
                .iter()
                .find(|r| r.id == patched.id)
                .unwrap()
                .text,
            "one-edited"
        );
        // Remove drops it.
        t.apply_transcript_delta(0, TranscriptDelta::Remove(patched.id.clone()));
        assert!(!t.server_rows.iter().any(|r| r.id == patched.id));
        assert_eq!(t.server_rows.len(), 1);
    }
}
