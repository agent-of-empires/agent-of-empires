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
    merge_transcript_rows, patch_transcript_row, prepend_transcript_rows, upsert_transcript_row,
    TranscriptDelta, TranscriptRow, TranscriptRowKind,
};

#[derive(Debug, Clone)]
pub struct AcpTranscript {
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
    /// Used as the `since` cursor for reconnect and to drop stale frames.
    pub last_seq: u64,
    /// Highest seq the held rows are known to include. Unlike `last_seq`, a
    /// connect's `reduced_state` does not advance it ahead of the rows.
    pub rows_seq: u64,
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
    pub completed: Option<ToolCompletion>,
}

#[derive(Debug, Clone)]
pub struct ToolCompletion {
    pub outcome: ToolOutcome,
    /// Empty string when the agent didn't ship a content body; the
    /// view layer falls back to a status word in that case.
    pub content: String,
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
        }
    }

    /// Reconcile a batch of server-folded transcript rows (a WS
    /// `transcript_snapshot`, or a `?view=rows` replay) into `server_rows`
    /// by id. Idempotent, so the connect snapshot overlapping the initial
    /// replay is a no-op. See [`upsert_transcript_row`].
    pub fn merge_server_rows(&mut self, rows: Vec<TranscriptRow>) {
        merge_transcript_rows(&mut self.server_rows, rows);
        self.projection_revision += 1;
    }

    /// Insert older rows in front of the ones held; see [`prepend_transcript_rows`].
    pub fn prepend_older_rows(&mut self, rows: Vec<TranscriptRow>) {
        prepend_transcript_rows(&mut self.server_rows, rows);
        self.projection_revision += 1;
    }

    /// The ordered transcript rows, as the daemon folded them.
    pub fn rows(&self) -> &[TranscriptRow] {
        &self.server_rows
    }

    /// Replace the whole row buffer (a replay reseed, or a fold this view
    /// built itself in the retained reader).
    pub fn set_rows(&mut self, rows: Vec<TranscriptRow>) {
        self.server_rows = rows;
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
        self.rows_seq = self.rows_seq.max(seq);
        match delta {
            TranscriptDelta::Append(row) => upsert_transcript_row(&mut self.server_rows, row),
            TranscriptDelta::Patch { row, .. } => patch_transcript_row(&mut self.server_rows, row),
            TranscriptDelta::Remove(id) => self.server_rows.retain(|r| r.id != id),
        }
        self.projection_revision += 1;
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
    use crate::acp::state::{
        AcpSessionId, AgentName, AuthStatusKind, Event, Plan, PlanStep, ThinkingSignal, ToolCall,
    };
    use crate::acp::transcript::{TranscriptModel, TranscriptRowKind};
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
            diffs: Vec::new(),
        }
    }

    /// Build the server's transcript rows for a sequence of events, the way
    /// the daemon does before shipping them over the WS transcript channel /
    /// `?view=rows`. Lets a test feed realistic rows without hand-writing
    /// `TranscriptRow` literals.
    fn server_rows(events: &[Event]) -> Vec<TranscriptRow> {
        let mut m = TranscriptModel::new();
        for (i, e) in events.iter().enumerate() {
            m.apply_event(i as u64 + 1, e);
        }
        m.rows().to_vec()
    }

    /// The daemon's control state, folded from `events` exactly as the WS
    /// handler does before emitting a `reduced_state` frame.
    fn reduced(events: &[Event]) -> AcpState {
        let mut s = AcpState::new(
            AcpSessionId("s-1".into()),
            AgentName("claude".into()),
            Some("claude-opus-5".into()),
        );
        for e in events {
            s.apply_event(s.last_seq.saturating_add(1), e.clone())
                .expect("apply ok");
        }
        s
    }

    /// The status bar reads `auth_status` straight off the transcript, so a
    /// report and its clear must both survive `apply_reduced_state`.
    #[test]
    fn reduced_state_carries_auth_status_and_its_clear() {
        let mut t = AcpTranscript::new("s-1");
        t.apply_reduced_state(
            1,
            reduced(&[Event::AuthStatusUpdated {
                status: Some(AuthStatus {
                    kind: AuthStatusKind::Account,
                    label: "Claude Max".into(),
                    detail: None,
                    account: None,
                }),
            }]),
            &[],
        );
        let status = t.auth_status.as_ref().expect("reported");
        assert_eq!(status.label, "Claude Max");
        assert_eq!(status.kind, AuthStatusKind::Account);

        // An adapter that cannot report clears it rather than going stale.
        t.apply_reduced_state(
            2,
            reduced(&[Event::AuthStatusUpdated { status: None }]),
            &[],
        );
        assert!(t.auth_status.is_none());
    }

    #[test]
    fn reduced_state_carries_integration_lost_and_its_clear() {
        let mut t = AcpTranscript::new("s-1");
        let mut lost = reduced(&[]);
        lost.integration_lost = Some(IntegrationLostReason::ProxyExited);
        t.apply_reduced_state(1, lost, &[]);
        assert_eq!(t.integration_lost, Some(IntegrationLostReason::ProxyExited));

        t.apply_reduced_state(2, reduced(&[]), &[]);
        assert!(t.integration_lost.is_none());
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

    /// The banner only shows inside a running turn, so the phases that end
    /// one never reach it; compaction outranks thinking because the adapter
    /// goes silent for minutes there.
    #[test]
    fn status_banner_follows_the_server_phase() {
        let cases: [(&str, Option<ThinkingSignal>, bool, Option<&str>); 4] = [
            ("idle", None, false, None),
            (
                "thinking",
                Some(ThinkingSignal {
                    started_at: Timestamp::now(),
                }),
                false,
                Some("thinking…"),
            ),
            ("compacting", None, true, Some("compacting…")),
            (
                "compacting outranks thinking",
                Some(ThinkingSignal {
                    started_at: Timestamp::now(),
                }),
                true,
                Some("compacting…"),
            ),
        ];
        for (label, thinking, compacting, expected) in cases {
            let mut t = AcpTranscript::new("s-1");
            let mut s = reduced(&[]);
            s.thinking = thinking;
            s.compacting = compacting;
            t.apply_reduced_state(1, s, &[]);
            assert_eq!(t.status_text.as_deref(), expected, "{label}");
        }
    }

    /// The server omits cold fields this connection already holds (a ~30 KB
    /// command list re-sent after every event dominated the socket). They
    /// arrive as empty defaults, so adopting them blindly would blank the
    /// slash and mode pickers mid-session.
    #[test]
    fn omitted_cold_fields_keep_their_current_value() {
        let mut t = AcpTranscript::new("s-1");
        let full = reduced(&[
            Event::AvailableCommandsUpdated {
                commands: vec![AvailableCommand {
                    name: "review".into(),
                    description: "Review".into(),
                    accepts_input: false,
                    input_hint: None,
                }],
            },
            Event::ModesAvailable {
                current_mode_id: "plan".into(),
                modes: vec![ModeInfo {
                    id: "plan".into(),
                    name: "Plan".into(),
                    description: None,
                }],
            },
        ]);
        t.apply_reduced_state(1, full, &[]);
        assert_eq!(t.available_commands.len(), 1);
        assert_eq!(t.available_modes.len(), 1);
        t.config_options = vec![crate::acp::state::ConfigOptionDescriptor {
            id: "fast".into(),
            name: "Fast mode".into(),
            description: None,
            category: crate::acp::state::ConfigOptionCategory::Other("model_config".into()),
            current_value: "on".into(),
            options: vec![],
        }];

        // The next frame omits both, naming them as unchanged.
        t.apply_reduced_state(
            2,
            reduced(&[]),
            &[
                "available_commands".to_string(),
                "available_modes".to_string(),
                "config_options".to_string(),
            ],
        );
        assert_eq!(t.config_options.len(), 1, "config options survived");
        assert_eq!(t.available_commands.len(), 1, "commands survived");
        assert_eq!(t.available_modes.len(), 1, "modes survived");

        // A frame that does NOT name them is authoritative, including empty.
        t.apply_reduced_state(3, reduced(&[]), &[]);
        assert!(t.available_commands.is_empty());
        assert!(t.available_modes.is_empty());
    }

    /// #4001: a live background sub-agent must reach the TUI's busy
    /// signal via `apply_reduced_state`, distinct from `turn_active` (which
    /// stays false since the main turn itself may be genuinely idle).
    #[test]
    fn apply_reduced_state_picks_up_a_live_background_agent() {
        let mut t = AcpTranscript::new("s-1");
        let state = reduced(&[Event::BackgroundAgentLaunched {
            agent_id: "a1".into(),
            tool_call_id: "tc1".into(),
            description: "map backend".into(),
            prompt: "do the thing".into(),
            model: "claude-opus-4-8".into(),
            output_file: "/tmp/a1.output".into(),
            started_at: crate::time::Timestamp::now(),
            workflow: None,
        }]);
        assert!(!state.turn_active, "fixture invariant: no main turn opened");
        t.apply_reduced_state(1, state, &[]);
        assert!(!t.turn_active);
        assert!(t.background_agent_active);
    }

    /// `background_agents` rides the same cold-field elision as the pickers:
    /// a frame that omits it while it is unchanged must not read as "no
    /// sub-agent running", or a still-busy shelf loses its indicator.
    #[test]
    fn an_omitted_background_agents_field_keeps_the_busy_signal() {
        let mut t = AcpTranscript::new("s-1");
        let launched = reduced(&[Event::BackgroundAgentLaunched {
            agent_id: "a1".into(),
            tool_call_id: "tc1".into(),
            description: "map backend".into(),
            prompt: "do the thing".into(),
            model: "claude-opus-4-8".into(),
            output_file: "/tmp/a1.output".into(),
            started_at: crate::time::Timestamp::now(),
            workflow: None,
        }]);
        t.apply_reduced_state(1, launched, &[]);
        assert!(t.background_agent_active);

        // The sub-agent list is unchanged, so the server omits the field.
        t.apply_reduced_state(2, reduced(&[]), &["background_agents".to_string()]);
        assert!(
            t.background_agent_active,
            "an omitted cold field must keep the held value"
        );

        // A frame that does not name it is authoritative, including empty.
        t.apply_reduced_state(3, reduced(&[]), &[]);
        assert!(!t.background_agent_active);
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
    fn task_activity_updates_when_the_subagent_list_is_omitted() {
        let mut transcript = AcpTranscript::new("s-1");
        transcript.apply_reduced_state(1, reduced(&[]), &[]);
        let mut busy = reduced(&[]);
        busy.background_tasks
            .push(crate::acp::state::BackgroundTaskRecord {
                task_id: "task-1".into(),
                command: "sleep".into(),
                status: crate::acp::state::BackgroundTaskStatus::Running,
                exit_code: None,
                started_at: None,
                ended_at: None,
                workflow: false,
            });
        transcript.apply_reduced_state(2, busy.clone(), &["background_agents".into()]);
        assert!(transcript.background_agent_active);
        transcript.apply_reduced_state(3, reduced(&[]), &["background_agents".into()]);
        assert!(!transcript.background_agent_active);
        transcript.apply_reduced_state(4, busy.clone(), &[]);
        transcript.apply_reduced_state(5, reduced(&[]), &["background_agents".into()]);
        assert!(!transcript.background_agent_active);
        let mut done = busy.clone();
        done.background_tasks[0].status = crate::acp::state::BackgroundTaskStatus::Completed;
        transcript.apply_reduced_state(6, busy, &[]);
        assert!(transcript.background_agent_active);
        transcript.apply_reduced_state(7, done, &["background_agents".into()]);
        assert!(
            !transcript.background_agent_active,
            "a retained finished task is not activity"
        );
    }

    /// A child running again after the cap dropped its background agent record
    /// still counts, as the daemon's activity check does.
    #[test]
    fn an_active_subagent_counts_as_background_activity() {
        let mut busy = reduced(&[]);
        busy.subagents.push(crate::acp::state::SubagentRecord {
            session_id: "child".into(),
            parent_session_id: "s-1".into(),
            parent_tool_call_id: None,
            title: None,
            description: None,
            state: crate::acp::state::SubagentState::Running,
            stop_reason: None,
            error: None,
            cancel_capable: false,
            model: None,
            background: true,
            runs: 2,
        });
        assert!(busy.has_active_background_agent());
        let mut t = AcpTranscript::new("s-1");
        t.apply_reduced_state(1, busy, &[]);
        assert!(t.background_agent_active);
    }

    #[test]
    fn stoppable_subagent_is_the_newest_running_cancel_capable() {
        use crate::acp::state::{SubagentRecord, SubagentState::*};
        let record = |id: &str, state, cancel_capable| SubagentRecord {
            session_id: id.into(),
            parent_session_id: "s-1".into(),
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

    /// A snapshot that races live deltas must not rewind the view.
    #[test]
    fn stale_reduced_state_frame_is_dropped() {
        let mut t = AcpTranscript::new("s-1");
        let mut live = reduced(&[]);
        live.turn_active = true;
        t.apply_reduced_state(7, live, &[]);
        assert!(t.turn_active);

        t.apply_reduced_state(3, reduced(&[]), &[]);
        assert!(t.turn_active, "an older frame cannot clear a live turn");
        assert_eq!(t.last_seq, 7);

        // The same seq is applied: the connect snapshot lands on the seq the
        // socket dialled from, and it is the authority there.
        t.apply_reduced_state(7, reduced(&[]), &[]);
        assert!(!t.turn_active);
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

    /// A retained reset shows a notice until a later prompt dismisses it.
    #[test]
    fn context_primer_pending_tracks_the_newest_reset_or_prompt() {
        let prompt = || Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: "go".into(),
            attachments: vec![],
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let reset = || Event::SessionContextReset {
            reason: "worker restarted".into(),
        };
        let cases: [(&str, Vec<Event>, bool); 5] = [
            ("empty", vec![], false),
            (
                "reset before any prompt has nothing to re-prime",
                vec![reset()],
                false,
            ),
            ("reset with nothing after", vec![prompt(), reset()], true),
            (
                "prompt dismisses the notice",
                vec![prompt(), reset(), prompt()],
                false,
            ),
            (
                "the newest reset wins",
                vec![reset(), prompt(), reset()],
                true,
            ),
        ];
        for (label, events, expected) in cases {
            let mut t = AcpTranscript::new("s-1");
            t.merge_server_rows(server_rows(&events));
            assert_eq!(t.context_primer_pending(), expected, "{label}");
        }
    }

    /// A lag rebuilds the rows but leaves control state alone: every frame is
    /// a whole-state snapshot, so a gap in the event stream cannot stale it.
    #[test]
    fn drop_rows_clears_the_buffer_and_keeps_control_state() {
        let mut t = AcpTranscript::new("s-1");
        let mut s = reduced(&[]);
        s.turn_active = true;
        s.pending_approvals = vec![approval("n-1")];
        t.apply_reduced_state(4, s, &[]);
        t.merge_server_rows(server_rows(&[Event::AgentMessageChunk {
            text: "hi".into(),
            message_id: None,
        }]));
        assert!(!t.server_rows.is_empty());

        t.oldest_seq = 7;
        t.has_more_older = true;
        t.drop_rows();
        assert_eq!((t.oldest_seq, t.has_more_older), (0, false));
        assert!(t.server_rows.is_empty());
        assert!(t.turn_active, "a lag does not end the running turn");
        assert_eq!(t.pending_approvals.len(), 1, "the shelf survives a lag");
        assert_eq!(t.last_seq, 4, "the reconnect cursor survives a lag");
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
    fn merge_server_rows_upserts_by_id_and_guards_rich_tool_start() {
        // The snapshot / `?view=rows` reconcile is idempotent by id and must
        // not let a sparse synth `tool_start` clobber a richer one already
        // buffered (the #1713/#2711 seam, mirrored from web `mergeServerRows`).
        let mut t = AcpTranscript::new("s-1");
        let rich = TranscriptModel::new();
        let mut m = rich;
        let mut tc = tool("dup", "Bash");
        tc.args_preview = r#"{"x":1}"#.into();
        m.apply_event(1, &Event::ToolCallStarted { tool_call: tc });
        let rich_rows = m.rows().to_vec();
        t.merge_server_rows(rich_rows.clone());
        // Re-applying the same rows is a no-op (idempotent overlap).
        t.merge_server_rows(rich_rows);
        assert_eq!(
            t.server_rows
                .iter()
                .filter(|r| r.kind == TranscriptRowKind::ToolStart)
                .count(),
            1
        );
        // A sparse synth start for the same id must not overwrite the args.
        let mut sparse = TranscriptModel::new();
        sparse.apply_event(
            1,
            &Event::ToolCallStarted {
                tool_call: ToolCall {
                    kind: "other".into(),
                    args_preview: String::new(),
                    ..tool("dup", "Bash")
                },
            },
        );
        t.merge_server_rows(sparse.rows().to_vec());
        let start = t
            .server_rows
            .iter()
            .find(|r| r.kind == TranscriptRowKind::ToolStart)
            .unwrap();
        assert_eq!(
            start.tool.as_ref().unwrap().args_preview,
            r#"{"x":1}"#,
            "richer args survive the merge"
        );
    }

    /// A resume after a reset sends only the terminal of a tool whose start sat
    /// below the reset's rows. The merge gives it a start so it renders, and a
    /// client that holds the start keeps exactly that one.
    #[test]
    fn a_resumed_terminal_without_a_held_start_gets_a_placeholder() {
        use crate::acp::state::test_support::stopped;
        let start = Event::ToolCallStarted {
            tool_call: tool("t", "Read"),
        };
        let completed = Event::ToolCallCompleted {
            tool_call_id: "t".into(),
            is_error: false,
            content: "ok".into(),
            output: Vec::new(),
            completed_at: Timestamp::from_unix_secs(200).unwrap(),
            async_subagent: false,
        };
        for end in [completed, stopped("end_turn")] {
            let mut resume = TranscriptModel::new();
            resume.observe_prior(1, &start);
            resume.apply_event(2, &end);
            let terminal: Vec<_> = resume
                .rows()
                .iter()
                .filter(|r| r.tool_call_id.as_deref() == Some("t"))
                .cloned()
                .collect();
            assert!(matches!(
                terminal.as_slice(),
                [r] if r.kind != TranscriptRowKind::ToolStart
            ));
            for (held_start, delta) in [(false, false), (false, true), (true, false), (true, true)]
            {
                let mut t = AcpTranscript::new("s-1");
                if held_start {
                    t.merge_server_rows(server_rows(std::slice::from_ref(&start)));
                }
                if delta {
                    t.apply_transcript_delta(2, TranscriptDelta::Append(terminal[0].clone()));
                } else {
                    t.merge_server_rows(terminal.clone());
                }
                let ids: Vec<_> = t.rows().iter().map(|r| r.id.as_str()).collect();
                assert_eq!(ids, ["start-t", terminal[0].id.as_str()], "{end:?} {delta}");
                let name = &t.rows()[0].tool.as_ref().unwrap().name;
                assert_eq!(name, if held_start { "Read" } else { "tool call" });
            }
        }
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

    #[test]
    fn transcript_delta_advances_the_cursor_and_never_rewinds_it() {
        let mut t = AcpTranscript::new("s-1");
        t.apply_transcript_delta(9, TranscriptDelta::Remove("a".into()));
        assert_eq!(t.last_seq, 9);
        t.apply_transcript_delta(4, TranscriptDelta::Remove("a".into()));
        assert_eq!(t.last_seq, 9);
    }
}
