//! Turn state shared between the notification handler and the command loop,
//! and the `session/update` handler itself.

use super::subagents::BackgroundReport;
use crate::acp::agent_profiles::AgentProfile;
use crate::acp::background_agent::{spawn_tailer, TailerStart, TranscriptSource};
use crate::acp::state::{
    BackgroundTaskLaunch, Event, MonitorTask, RateLimitInfo, SubagentRecord, TurnIdentity,
};
use crate::acp::task_transcript::{spawn_task_tailer, ActiveTasks};
use agent_client_protocol::v1::schema::{
    ContentBlock, PromptResponse, SessionId, SessionUpdate, StopReason,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

use crate::acp::acp_client::aoe_ingress::{AoeIngress, Ingested};
use crate::acp::acp_client::between_prompt::BetweenPromptTracker;
use crate::acp::acp_client::control::RunnerPromptCompletion;
use crate::acp::acp_client::lifecycle::{
    forward_lifecycle_signals, BackgroundJobs, LifecycleEnvelope, LifecycleSignal, TerminalClaim,
};
use crate::acp::acp_client::pre_assignment::PreAssignment;
use crate::acp::acp_client::rate_limit::{
    captured_rate_limit_reset, classify_rate_limit_error, clear_captured_rejections,
    is_unsupported_session_error, record_primitive_rate_limit, record_rate_limit_report,
    take_rate_limit_from_captured_rejection, turn_error_limit, AgentTurnText, CapturedWindows,
};
use crate::acp::acp_client::session_identity::{Admitted, SessionIngress};
use crate::acp::acp_client::session_sandbox::SessionSandbox;
use crate::acp::acp_client::tool_context::{
    apply_restored_presentation, restore_presentation, restore_wake_tool_title, shell_command,
    update_tool_context_cache, ToolCallContextCache, ToolContextCache,
};
use crate::acp::acp_client::transcript_filter::{is_transcript_event, transcript_event_kind};
use crate::acp::acp_client::turns::TurnTracker;
use crate::acp::acp_client::update_events::{
    lifecycle_events, map_update_to_events, qualify_compaction_id, restored_wake_tool_event,
    AgentMessageDedup, CompactionFold, CompactionTracker,
};
use crate::acp::acp_client::watchdog::classify_watchdog_notification_signals;
use crate::acp::acp_client::SessionState;
use crate::acp::aoe_meta::{
    OverageStatus, Primitive, RateLimitStatus, RunState, TurnError, TurnErrorKind,
};
use crate::acp::control_protocol::PromptOutcome;
use crate::acp::provider_switch::{PromptCandidate, PromptResponseEvidence};

/// Keyed, so repeated refusals replace the same notice.
fn subagent_limit_notice() -> Event {
    Event::SessionNotice {
        severity: "warning".into(),
        title: "Subagent tracking limit reached".into(),
        description: Some(
            "Too many subagents are tracked at once, so new ones are not shown in this view until one goes idle and the agent announces them again."
                .into(),
        ),
        key: Some("subagent-route-limit".into()),
    }
}

pub(super) fn now_ms() -> i64 {
    crate::time::Timestamp::now().as_millis()
}

/// The runner's receipt stamp on a frame, in epoch ms.
fn received_at(meta: &Option<agent_client_protocol::v1::schema::Meta>) -> Option<i64> {
    meta.as_ref()?
        .get(crate::acp::aoe_meta::RECEIVED_AT_META)?
        .as_i64()
}

/// The stamp, or `now_ms` when there is none. Capped: with no runner to overwrite
/// it, the stamp is the agent's text.
fn received_ms(received_at: Option<i64>, now_ms: i64) -> i64 {
    received_at.map_or(now_ms, |at| at.min(now_ms))
}

/// How long a rejected window with no reset, reported between turns, waits for one.
const UNOWNED_WINDOW_MS: i64 = 60_000;

/// Windows whose receipt time is remembered, as their names are agent text.
const MAX_WINDOW_TIMES: usize = 64;

pub(super) struct Shared {
    pub(super) event_tx: mpsc::Sender<Event>,
    pub(super) prompt_candidate: Arc<std::sync::Mutex<Option<PromptCandidate>>>,
    pub(super) prompt_candidate_invalidated: Arc<AtomicBool>,
    /// Admits only the lifecycle-selected native session; everything the
    /// agent sends for another id is refused or buffered here (#3937).
    pub(super) ingress: Arc<SessionIngress>,
    pub(super) session_label: String,
    pub(super) profile: &'static AgentProfile,
    /// Set between a successful `session/load` and the first prompt, while
    /// the adapter replays history the event store already holds.
    pub(super) suppress_history_replay: AtomicBool,
    /// Set from an import's `session/load` until the first prompt, when
    /// replayed user messages are the only record of them (#2276). Any other
    /// `user_message_chunk` is the agent echoing a prompt already recorded.
    pub(super) seed_user_replay: AtomicBool,
    /// The last AoE prompt's text and when it ended (`0` while running), to
    /// drop an echo that trails its `Stopped`.
    pub(super) last_prompt: std::sync::Mutex<(String, i64)>,
    /// Epoch-ms of the last inbound notification, for the resume-idle
    /// watchdog.
    pub(super) last_event_at: AtomicI64,
    /// A lifecycle-bearing notification arrived after attach. Ambient
    /// updates do not prove turn progress.
    pub(super) first_event_after_attach: AtomicBool,
    pub(super) prompt_sent_since_attach: AtomicBool,
    /// Ensures exactly one path publishes each turn's terminal `Stopped`.
    pub(super) terminal_claim: Arc<TerminalClaim>,
    /// A turn adopted mid-flight on resume, which no local prompt owns
    /// (#2899).
    pub(super) adopted_turn_active: AtomicBool,
    /// The adopted turn's runner predates kept turn signals, so a `turn_error`
    /// the previous daemon consumed is gone; cleared by the next prompt.
    pub(super) adopted_turn_signals_lost: AtomicBool,
    /// While set, the per-prompt watchdog owns idle detection.
    pub(super) prompt_in_flight: Arc<AtomicBool>,
    pub(super) local_prompt_settled: tokio::sync::Notify,
    pub(super) runner_completion_pending: AtomicBool,
    /// Bumped before each prompt so stale lifecycle envelopes are discarded.
    pub(super) prompt_epoch: AtomicU64,
    lifecycle_tx: mpsc::Sender<LifecycleEnvelope>,
    pub(super) between_prompt: BetweenPromptTracker,
    pub(super) background_jobs: BackgroundJobs,
    pub(super) turns: Arc<TurnTracker>,
    /// Rejected quota windows, each with its reset when one was reported (#3028, #3152).
    pub(super) rate_limit_rejections: Arc<CapturedWindows>,
    unowned_windows: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    window_set_at: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    /// Epoch-ms the latest turn opened; an adopted turn's real start is unknown.
    turn_started_ms: AtomicI64,
    turns_opened: AtomicU64,
    pub(super) cancel_deadline: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    /// The `_meta.aoe.turn_error` sent for the current prompt; cleared at each prompt.
    pub(super) turn_error: std::sync::Mutex<Option<TurnError>>,
    #[cfg(test)]
    pub(super) cancel_send_gate: Arc<tokio::sync::RwLock<()>>,
    #[cfg(test)]
    terminal_publication_waiting: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pub(super) transport_settlement_waiting: Arc<tokio::sync::Notify>,
    pub(super) adopted_completion_tx: watch::Sender<Option<RunnerPromptCompletion>>,
    /// A stored-session rejection already emitted its context reset.
    pub(super) context_reset_emitted: AtomicBool,
    /// Scoped to one turn; see `AgentMessageDedup` (#2281).
    pub(super) agent_msg_dedup: std::sync::Mutex<AgentMessageDedup>,
    pub(super) agent_turn_text: std::sync::Mutex<AgentTurnText>,
    compaction: std::sync::Mutex<CompactionTracker>,
    pub(super) tool_context_cache: ToolContextCache,
    /// Card headers for calls whose envelope carries none.
    pub(super) tool_presentations: Arc<crate::acp::agent_profiles::ToolPresentations>,
    /// Merged snapshot per subagent session; see `subagents.rs`.
    pub(super) subagents: std::sync::Mutex<HashMap<String, SubagentRecord>>,
    /// Children the load replayed, in order, merged into `subagents` and
    /// published once when the load replies.
    pub(super) replayed_children: std::sync::Mutex<Vec<String>>,
    /// Children the log holds; a replay or post-load state leaves them as logged.
    pub(super) logged_subagents: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Background children whose card waits for their final answer; see
    /// `subagents.rs`.
    pub(super) background_reports: std::sync::Mutex<HashMap<String, BackgroundReport>>,
    /// Epoch-ms of the last validated child traffic.
    pub(super) subagent_activity_at: AtomicI64,
    /// Epoch-ms of each child's own last validated traffic.
    pub(super) subagent_seen: std::sync::Mutex<HashMap<String, i64>>,
    bg_transcript_source: TranscriptSource,
    pub(super) bg_tasks: Arc<ActiveTasks>,
    pub(super) aoe: AoeIngress,
    /// The agent closed the transport, as opposed to any other connection error.
    pub(super) transport_closed: AtomicBool,
    claude_home: Option<std::path::PathBuf>,
    /// Marked assigned right before each `AcpSessionAssigned`.
    pub(super) pre_assignment: Arc<PreAssignment>,
}

impl Shared {
    #[allow(
        clippy::too_many_arguments,
        reason = "The shared connection binds per-connection channels to existing session state"
    )]
    pub(super) fn new(
        event_tx: mpsc::Sender<Event>,
        session_label: String,
        profile: &'static AgentProfile,
        lifecycle_tx: mpsc::Sender<LifecycleEnvelope>,
        state: Arc<SessionState>,
        prompt_in_flight: Arc<AtomicBool>,
        sandbox: Option<&SessionSandbox>,
        ingress: Arc<SessionIngress>,
        claude_home: Option<std::path::PathBuf>,
        pre_assignment: Arc<PreAssignment>,
    ) -> Self {
        // A sandboxed session's sub-agent transcripts live in the container.
        let bg_transcript_source = match sandbox {
            Some(sandbox) => TranscriptSource::Container {
                runtime: crate::containers::get_container_runtime().base.binary,
                container: sandbox.container_name.clone(),
            },
            None => TranscriptSource::Host,
        };
        Self {
            event_tx,
            prompt_candidate: state.prompt_candidate.clone(),
            prompt_candidate_invalidated: state.prompt_candidate_invalidated.clone(),
            ingress,
            session_label,
            profile,
            suppress_history_replay: AtomicBool::new(false),
            seed_user_replay: AtomicBool::new(false),
            last_prompt: Default::default(),
            last_event_at: AtomicI64::new(now_ms()),
            first_event_after_attach: AtomicBool::new(false),
            prompt_sent_since_attach: AtomicBool::new(false),
            terminal_claim: state.terminal_claim.clone(),
            adopted_turn_active: AtomicBool::new(false),
            adopted_turn_signals_lost: AtomicBool::new(false),
            prompt_in_flight,
            local_prompt_settled: tokio::sync::Notify::new(),
            runner_completion_pending: AtomicBool::new(false),
            prompt_epoch: AtomicU64::new(0),
            lifecycle_tx,
            between_prompt: BetweenPromptTracker::default(),
            background_jobs: Default::default(),
            turns: state.turns.clone(),
            rate_limit_rejections: state.rate_limit_rejections.clone(),
            unowned_windows: state.unowned_windows.clone(),
            window_set_at: state.window_set_at.clone(),
            turn_started_ms: AtomicI64::new(0),
            turns_opened: AtomicU64::new(0),
            cancel_deadline: state.cancel_deadline.clone(),
            turn_error: Default::default(),
            #[cfg(test)]
            cancel_send_gate: state.cancel_send_gate.clone(),
            #[cfg(test)]
            terminal_publication_waiting: state.terminal_publication_waiting.clone(),
            #[cfg(test)]
            transport_settlement_waiting: state.transport_settlement_waiting.clone(),
            adopted_completion_tx: watch::channel(None).0,
            context_reset_emitted: AtomicBool::new(false),
            agent_msg_dedup: Default::default(),
            agent_turn_text: Default::default(),
            compaction: Default::default(),
            tool_context_cache: Arc::new(std::sync::Mutex::new(ToolCallContextCache::default())),
            tool_presentations: state
                .tool_presentations
                .get()
                .cloned()
                .unwrap_or_else(|| Arc::new(profile.execution.tool_presentations.clone())),
            subagents: Default::default(),
            replayed_children: Default::default(),
            logged_subagents: Default::default(),
            background_reports: Default::default(),
            subagent_activity_at: AtomicI64::new(0),
            subagent_seen: Default::default(),
            bg_transcript_source,
            bg_tasks: Arc::default(),
            aoe: AoeIngress::new(state.claims.clone()),
            transport_closed: AtomicBool::new(false),
            claude_home,
            pre_assignment,
        }
    }

    /// Validated child traffic keeps whichever watchdog owns the turn from
    /// reading a parent that waits on its subagents as silent. Call it before
    /// publishing events so a full event channel cannot delay the signal.
    pub(super) async fn note_child_activity(
        &self,
        child: &SessionId,
        local_prompt_signals: bool,
        epoch: u64,
        received_ms: i64,
    ) {
        let now = now_ms();
        self.subagent_seen
            .lock()
            .expect("subagent seen mutex poisoned")
            .insert(child.0.to_string(), now);
        self.subagent_activity_at.store(now, Ordering::Relaxed);
        if self.prompt_in_flight.load(Ordering::Relaxed) {
            forward_lifecycle_signals(
                local_prompt_signals && epoch != 0,
                &self.lifecycle_tx,
                epoch,
                Some(LifecycleSignal::SubagentActivity),
                None,
                &self.session_label,
            )
            .await;
        } else {
            self.arm_for_subagent_activity(received_ms).await;
        }
    }

    pub(super) async fn arm_for_subagent_activity(&self, received_ms: i64) {
        let adopted = self.adopted_turn_active.load(Ordering::Relaxed);
        let armed = self.between_prompt.observe(
            Some(&LifecycleSignal::SubagentActivity),
            None,
            now_ms(),
            adopted,
            &self.terminal_claim,
        );
        if armed && !adopted {
            self.start_turn(received_ms).await;
        }
    }

    /// Records a new turn and publishes its start, so it precedes the turn's
    /// first event. `started_ms` is when the runner received the opening frame,
    /// or now for a turn no frame opens.
    pub(super) async fn start_turn(&self, started_ms: i64) -> TurnIdentity {
        self.turns_opened.fetch_add(1, Ordering::Relaxed);
        self.claim_unowned_windows(started_ms);
        // Kept frames of an adopted turn are older than its attach.
        if !self.adopted_turn_active.load(Ordering::Relaxed) {
            self.turn_started_ms.store(started_ms, Ordering::Relaxed);
        }
        let identity = self.turns.begin();
        // An adopted turn inherits the cancel grace its predecessor armed.
        if self.cancel_deadline.lock().unwrap().is_some() {
            self.turns.begin_cancel(None);
        }
        self.emit(Event::TurnStarted {
            generation: identity.generation,
            ordinal: identity.ordinal,
        })
        .await;
        identity
    }

    pub(super) async fn emit(&self, event: Event) {
        self.observe_turn_text(&event);
        let _ = self.event_tx.send(event).await;
    }

    pub(super) fn observe_turn_text(&self, event: &Event) {
        self.agent_turn_text
            .lock()
            .expect("agent turn text mutex poisoned")
            .observe(event);
    }

    /// Only a canonical raw completion can witness access to the loaded conversation.
    pub(super) fn prompt_response_evidence(
        &self,
        completion: &RunnerPromptCompletion,
        cancelled: bool,
    ) -> Option<PromptResponseEvidence> {
        if cancelled
            || self.prompt_candidate_invalidated.load(Ordering::Acquire)
            || self
                .turn_error
                .lock()
                .expect("turn error mutex poisoned")
                .is_some()
            || self.adopted_turn_signals_lost.load(Ordering::Relaxed)
            || !matches!(&completion.outcome, PromptOutcome::Completed { stop_reason: Some(reason) } if reason == "end_turn")
        {
            return None;
        }
        let candidate = self
            .prompt_candidate
            .lock()
            .expect("prompt candidate mutex poisoned");
        let candidate = candidate.as_ref()?;
        if candidate.request_id != completion.request_id
            || !self
                .ingress
                .current()
                .is_some_and(|id| id.0.as_ref() == candidate.native_session_id.as_str())
        {
            return None;
        }
        Some(PromptResponseEvidence {
            request_id: completion.request_id,
            native_session_id: candidate.native_session_id.clone(),
            original_turn_identity: candidate.turn,
            raw_stop_reason: "end_turn".into(),
            origin: candidate.origin,
        })
    }

    async fn invalidate_prompt_candidate(&self) {
        let request_id = self
            .prompt_candidate
            .lock()
            .expect("prompt candidate mutex poisoned")
            .as_ref()
            .map(|candidate| candidate.request_id);
        if let Some(request_id) = request_id {
            if !self
                .prompt_candidate_invalidated
                .swap(true, Ordering::AcqRel)
            {
                self.emit(Event::ProviderPromptInvalidated { request_id })
                    .await;
            }
        }
    }

    /// A claimed terminal must reach the drain even if SDK teardown cancels its caller.
    /// `owner` is the turn this terminal ends, read before a newer turn could begin.
    pub(super) async fn publish_terminal(
        &self,
        owner: Option<TurnIdentity>,
        reason: String,
        preceding: Vec<Event>,
    ) {
        self.publish_terminal_with_response(owner, reason, preceding, None)
            .await;
    }

    pub(super) async fn publish_terminal_with_response(
        &self,
        owner: Option<TurnIdentity>,
        reason: String,
        preceding: Vec<Event>,
        prompt_response: Option<PromptResponseEvidence>,
    ) {
        // Ended before `Stopped` is visible, so no cancel can claim a finished turn.
        self.turns.end(owner);
        self.observe_turn_text(&Event::Stopped {
            reason: reason.clone(),
            initiator: None,
            prompt_response: None,
        });
        let event_tx = self.event_tx.clone();
        #[cfg(test)]
        let waiting = self.terminal_publication_waiting.clone();
        let publication = tokio::spawn(async move {
            for event in preceding {
                let send = event_tx.send(event);
                #[cfg(not(test))]
                let _ = send.await;
                #[cfg(test)]
                {
                    tokio::pin!(send);
                    let _ = std::future::poll_fn(|cx| {
                        let poll = std::future::Future::poll(send.as_mut(), cx);
                        if poll.is_pending() {
                            waiting.notify_one();
                        }
                        poll
                    })
                    .await;
                }
            }
            let _ = event_tx
                .send(Event::Stopped {
                    reason,
                    initiator: None,
                    prompt_response,
                })
                .await;
        });
        let _ = publication.await;
    }

    /// Publish the native session the lifecycle selected and apply the
    /// updates buffered while it was still pending.
    pub(super) async fn commit_session(
        &self,
        id: SessionId,
    ) -> Result<(), agent_client_protocol::Error> {
        let _guard = self.ingress.fence.write().await;
        let replay = self.ingress.finish(Some(id.clone()))?;
        self.pre_assignment.mark_assigned();
        self.emit(Event::AcpSessionAssigned {
            acp_session_id: id.0.to_string(),
        })
        .await;
        self.apply_replay(replay).await;
        Ok(())
    }

    /// Replayed updates carry no local prompt, so they only rebuild state.
    pub(super) async fn apply_replay(&self, replay: Vec<Admitted>) {
        for admitted in replay {
            self.handle_notification(admitted, false).await;
        }
    }

    /// Re-tail sub-agents a previous daemon launched and left unresolved.
    pub(super) fn resume_background_tailing(&self, launches: Vec<(String, String)>) {
        for (agent_id, output_file) in launches {
            spawn_tailer(
                agent_id,
                output_file,
                self.bg_transcript_source.clone(),
                self.event_tx.clone(),
                self.between_prompt.bg_agents.clone(),
                TailerStart::Resumed,
            );
        }
    }

    /// A user chunk repeating the prompt AoE just finished, arriving within
    /// the grace after its `Stopped`.
    fn is_late_echo(&self, update: &SessionUpdate) -> bool {
        const LATE_ECHO_GRACE_MS: i64 = 2_000;
        let SessionUpdate::UserMessageChunk(chunk) = update else {
            return false;
        };
        let ContentBlock::Text(text) = &chunk.content else {
            return false;
        };
        let (prompt, ended_ms) = &*self.last_prompt.lock().expect("last prompt mutex poisoned");
        *ended_ms != 0 && now_ms() - ended_ms < LATE_ECHO_GRACE_MS && text.text.trim() == prompt
    }

    pub(super) fn reset_message_dedup(&self) {
        self.agent_msg_dedup
            .lock()
            .expect("agent message dedup mutex poisoned")
            .reset();
    }

    /// `local_prompt_signals` is false for a replayed update committed with
    /// the session: it belongs to no local prompt, so it must not reach the
    /// per-prompt watchdog.
    pub(super) async fn handle_notification(&self, admitted: Admitted, local_prompt_signals: bool) {
        // A frame the contract consumes without delivering (a lease renewal)
        // still proves the agent is alive.
        self.last_event_at.store(now_ms(), Ordering::Relaxed);
        self.settle_discarded().await;
        let _gate = self.aoe.lifecycle_gate.lock().await;
        let epoch = self.prompt_epoch.load(Ordering::Relaxed);
        let next = u64::from(!self.turn_open());
        self.aoe
            .note_arrival_turn(self.turns_opened.load(Ordering::Relaxed) + next);
        let ingested = self
            .aoe
            .ingest(admitted, local_prompt_signals, epoch, now_ms());
        self.handle_ingested(ingested).await;
    }

    fn turn_open(&self) -> bool {
        self.between_prompt.is_active()
            || (self.prompt_in_flight.load(Ordering::Acquire) && !self.terminal_claim.claimed())
    }

    /// Frames the session identity dropped still count in the proxy's
    /// numbering, so a tailer frame anchored after them is not held for
    /// adapter output that already happened.
    pub(super) async fn settle_discarded(&self) {
        let skipped = self.ingress.take_discarded_adapter_frames();
        if skipped > 0 {
            let _gate = self.aoe.lifecycle_gate.lock().await;
            let ingested = self.aoe.skip_frames(skipped, now_ms());
            self.handle_ingested(ingested).await;
        }
        if self.ingress.take_route_limit_hit() {
            self.emit(subagent_limit_notice()).await;
        }
    }

    /// The caller holds `lifecycle_gate` from before `ingest` admitted the
    /// leases until the last event is emitted.
    async fn handle_ingested(&self, ingested: Ingested) {
        let (frames, lost) = match ingested {
            Ingested::Deliver(frames) => (frames, None),
            Ingested::Lost(reason, finished) => (Vec::new(), Some((reason, finished))),
            Ingested::DeliverThenLost(frames, reason, finished) => {
                (frames, Some((reason, finished)))
            }
        };
        for frame in frames {
            let meta = &frame.admitted.notification.meta;
            if !frame.admitted.from_child
                && frame.epoch == self.prompt_epoch.load(Ordering::Relaxed)
            {
                if let Some(lifecycle) = &frame.lifecycle {
                    self.capture_limits(&lifecycle.envelope, meta, Some(frame.turn))
                        .await;
                } else if let Some(envelope) =
                    self.adopted_backlog_envelope(&frame.admitted, frame.local_prompt_signals)
                {
                    self.capture_limits(&envelope, meta, None).await;
                }
            }
            if frame.ephemeral {
                continue;
            }
            // Straight to the log: the `BackgroundTask*` interception in
            // `handle_adapter_notification` is for Claude's tool results. An end goes last, or
            // a wait that its own frame arms would outlive it.
            let (ends, events): (Vec<_>, Vec<_>) = frame
                .lifecycle
                .iter()
                .flat_map(lifecycle_events)
                .partition(|event| matches!(event, Event::BackgroundTaskFinished { .. }));
            for event in events {
                self.emit(event).await;
            }
            // A task or run renews its lease by sending `started` again on an empty
            // update: that is not agent activity, so it must not open a turn.
            let renewal = frame.lifecycle.as_ref().is_some_and(|l| {
                let e = &l.envelope;
                e.background_task.as_ref().map(|t| t.state) == Some(RunState::Started)
                    || e.workflow_run.as_ref().map(|r| r.state) == Some(RunState::Started)
            }) && matches!(
                &frame.admitted.notification.update,
                SessionUpdate::ToolCallUpdate(u) if u.fields == Default::default()
            );
            self.handle_adapter_notification(
                frame.admitted,
                frame.local_prompt_signals,
                frame.replayed_history,
                frame.epoch,
                renewal,
            )
            .await;
            for event in ends {
                self.emit(event).await;
            }
        }
        if let Some((reason, finished)) = lost {
            for event in finished {
                self.emit(event).await;
            }
            tracing::warn!(
                target: "acp.protocol",
                session = %self.session_label,
                ?reason,
                "agent integration lost; ignoring further frames"
            );
            self.emit(Event::IntegrationLost { reason }).await;
        }
    }

    async fn handle_adapter_notification(
        &self,
        admitted: Admitted,
        local_prompt_signals: bool,
        replayed_history: bool,
        epoch: u64,
        renewal: bool,
    ) {
        // Subagent traffic never feeds the root session's dedup or compaction
        // state; it only proves the parent's turn is still live.
        let Admitted {
            mut notification,
            from_child,
            announced,
            delegation,
        } = admitted;
        let received_ms = received_ms(received_at(&notification.meta), now_ms());
        // Before the replay drop below, so a loaded child can still be evicted.
        if let (SessionUpdate::SubagentUpdate(update), true) = (&notification.update, announced) {
            self.ingress
                .mark_delivered(&notification.session_id, update);
        }
        let suppressing = self.suppress_history_replay.load(Ordering::Relaxed);
        // Until the first prompt, subagent updates only rebuild the roster.
        if suppressing {
            if let SessionUpdate::SubagentUpdate(update) = notification.update {
                if announced {
                    self.handle_suppressed_subagent_update(notification.session_id, update)
                        .await;
                }
                return;
            }
            if from_child
                || matches!(
                    notification.update,
                    SessionUpdate::SessionMessage(_) | SessionUpdate::SessionMessageChunk(_)
                )
            {
                tracing::trace!(
                    target: "acp.protocol",
                    session = %self.session_label,
                    "dropping post-load subagent replay frame"
                );
                return;
            }
        }
        match notification.update {
            SessionUpdate::SubagentUpdate(_) if !announced => return,
            SessionUpdate::SubagentUpdate(update) => {
                return self
                    .handle_subagent_update(
                        notification.session_id,
                        update,
                        local_prompt_signals,
                        epoch,
                        received_ms,
                    )
                    .await;
            }
            SessionUpdate::SessionMessage(message) => {
                return self
                    .handle_session_message(
                        notification.session_id,
                        message,
                        delegation,
                        local_prompt_signals,
                        epoch,
                        received_ms,
                    )
                    .await;
            }
            SessionUpdate::SessionMessageChunk(_) if !from_child => return,
            update if from_child => {
                return self
                    .handle_child_notification(
                        notification.session_id,
                        update,
                        local_prompt_signals,
                        epoch,
                        received_ms,
                    )
                    .await;
            }
            update => notification.update = update,
        }
        self.last_event_at.store(now_ms(), Ordering::Relaxed);
        // Drop the adapter's leaked restatement before anything sees it
        // (#2281). Replayed history resets rather than feeds the deduper.
        {
            let mut dedup = self
                .agent_msg_dedup
                .lock()
                .expect("agent message dedup mutex poisoned");
            if suppressing {
                dedup.reset();
            } else if dedup.observe(&notification.update) {
                debug!(
                    target: "acp.protocol",
                    session = %self.session_label,
                    "dropping leaked consolidated agent_message_chunk restatement (#2281)"
                );
                return;
            }
        }
        // Replayed compactions carry fresh ids and are dropped as transcript.
        if !suppressing {
            qualify_compaction_id(&notification.session_id, &mut notification.update);
            let fold = self
                .compaction
                .lock()
                .expect("compaction tracker mutex poisoned")
                .observe(&mut notification.update);
            match fold {
                CompactionFold::Pass => {}
                CompactionFold::Skip => return,
                CompactionFold::Patch(event) => return self.emit(*event).await,
            }
        }
        let restored_title =
            restore_wake_tool_title(&self.tool_context_cache, &notification.update);
        let handled = self.aoe.handled();
        // An untitled update may bring the input a declared card header reads.
        let restored_presentation = restore_presentation(
            &self.tool_context_cache,
            &self.tool_presentations,
            &notification.update,
        );
        let restored_wake_event = restored_title.as_deref().and_then(|title| {
            restored_wake_tool_event(self.profile, handled, &notification.update, title)
        });
        // `epoch` is the prompt current when the frame arrived, so its signals
        // belong to that prompt even if the frame was held.
        let (lifecycle, wakeup) = classify_watchdog_notification_signals(
            &notification.update,
            restored_title.as_deref(),
            self.profile,
            handled,
            suppressing,
        );
        if lifecycle.is_some() || wakeup.is_some() {
            self.first_event_after_attach.store(true, Ordering::Relaxed);
        }
        // An imported history replays `running` calls without the ends of their jobs.
        if self.profile.reports_background_jobs
            && !handled.contains(Primitive::BackgroundTask)
            && !suppressing
            && !replayed_history
        {
            let age = u64::try_from(now_ms() - received_ms).unwrap_or(0);
            self.background_jobs
                .observe(&notification.update, Duration::from_millis(age));
        }
        let prompt_active = self.prompt_in_flight.load(Ordering::Acquire);
        let failed_main_turn = !prompt_active && self.terminal_claim.failed();
        let adopted = self.adopted_turn_active.load(Ordering::Relaxed);
        if !prompt_active
            && !renewal
            && self.between_prompt.observe(
                lifecycle.as_ref(),
                wakeup.as_ref(),
                now_ms(),
                adopted,
                &self.terminal_claim,
            )
        {
            debug!(
                target: "acp.protocol",
                session = %self.session_label,
                "between-prompt watchdog armed for an agent-initiated turn"
            );
            // An adopted turn already started when it was adopted.
            if !adopted {
                self.start_turn(received_ms).await;
            }
        }
        self.capture_rate_limit(&notification.update).await;
        let session_id = notification.session_id.0.to_string();
        let update_for_tool_context = notification.update.clone();
        // A chunk while an AoE prompt is in flight echoes it (#5224). Idle, it
        // is a Remote Control message from another client.
        let user_echo =
            prompt_active || !local_prompt_signals || self.is_late_echo(&notification.update);
        // The arm goes first: the mapped events may name the task it runs as.
        let mut events: Vec<Event> = restored_wake_event.into_iter().collect();
        if !matches!(notification.update, SessionUpdate::UserMessageChunk(_))
            || !user_echo
            || self.seed_user_replay.load(Ordering::Relaxed)
        {
            events.extend(map_update_to_events(
                notification.update,
                self.profile,
                handled,
                &self.tool_presentations,
            ));
        }
        apply_restored_presentation(&mut events, restored_presentation);
        // The event log is seeded from a conversation that predates it. The replay may
        // outlast the reply, so this holds until the first local prompt.
        if self.seed_user_replay.load(Ordering::Relaxed) {
            for event in &mut events {
                if let Event::UserPromptSent { origin, .. } = event {
                    *origin = crate::daemon::PromptOrigin::History;
                }
            }
        }
        // Signals go first: if the event send backpressures, the watchdog must
        // not evaluate without a suppression-bearing signal.
        forward_lifecycle_signals(
            local_prompt_signals && prompt_active && epoch != 0,
            &self.lifecycle_tx,
            epoch,
            lifecycle,
            wakeup,
            &self.session_label,
        )
        .await;
        for mut event in events {
            if failed_main_turn && matches!(event, Event::ThinkingStarted) {
                continue;
            }
            if let Event::BackgroundAgentLaunched {
                agent_id,
                output_file,
                ..
            } = &event
            {
                // A subagents session gets the agent's state from its child
                // session, so nothing tails the transcript.
                if !suppressing && !output_file.is_empty() && !self.profile.supports_subagents {
                    spawn_tailer(
                        agent_id.clone(),
                        output_file.clone(),
                        self.bg_transcript_source.clone(),
                        self.event_tx.clone(),
                        self.between_prompt.bg_agents.clone(),
                        TailerStart::Live,
                    );
                }
            }
            // During replay only transcript events are dropped; ambient state
            // and lifecycle events still pass so pickers stay current.
            if suppressing && is_transcript_event(&event) {
                tracing::trace!(
                    target: "acp.protocol",
                    session = %self.session_label,
                    kind = transcript_event_kind(&event),
                    "dropping post-load history-replay event"
                );
                continue;
            }
            if let Event::BackgroundTaskStarted {
                tool_call_id: Some(call),
                description,
                workflow: None,
                ..
            } = &mut event
            {
                if let Some(command) = shell_command(&self.tool_context_cache, call) {
                    *description = Some(command);
                }
            }
            let followed = match &event {
                Event::BackgroundTaskStarted {
                    task_id,
                    tool_call_id,
                    workflow,
                    ..
                } => Some(BackgroundTaskLaunch {
                    task_id: task_id.clone(),
                    tool_call_id: tool_call_id.clone(),
                    workflow: workflow.clone(),
                    workflow_agents: Default::default(),
                    monitor: None,
                }),
                // With no host transcript to read, the monitor's wait keeps its limit.
                Event::MonitorTaskStarted {
                    task_id,
                    tool_call_id,
                    timeout_ms,
                } if matches!(self.bg_transcript_source, TranscriptSource::Host)
                    && self.claude_home.is_some() =>
                {
                    Some(BackgroundTaskLaunch {
                        task_id: task_id.clone(),
                        tool_call_id: Some(tool_call_id.clone()),
                        workflow: None,
                        workflow_agents: Default::default(),
                        monitor: Some(MonitorTask {
                            timeout_ms: *timeout_ms,
                        }),
                    })
                }
                _ => None,
            };
            if let Some(launch) = followed {
                if !matches!(self.bg_transcript_source, TranscriptSource::Host) {
                    // Nothing here sees the task end, so it gets no status.
                    let unseen = Event::BackgroundTaskFinished {
                        task_id: launch.task_id,
                        status: None,
                        exit_code: None,
                        ended_at: None,
                    };
                    if !suppressing && self.event_tx.send(unseen).await.is_err() {
                        break;
                    }
                    continue;
                }
                spawn_task_tailer(
                    launch,
                    session_id.clone(),
                    self.claude_home.clone(),
                    self.bg_tasks.clone(),
                    self.between_prompt.bg_agents.clone(),
                    self.event_tx.downgrade(),
                    TailerStart::Live,
                    Some(event),
                )
                .await;
                if self.event_tx.is_closed() {
                    break;
                }
                continue;
            }
            // Only `TaskStop` ends a task here; a tailer, if any, publishes the end.
            if let Event::BackgroundTaskFinished { task_id, .. } = &event {
                if self.bg_tasks.stop(task_id) || suppressing {
                    continue;
                }
            }
            update_tool_context_cache(
                &self.tool_context_cache,
                &mut event,
                &update_for_tool_context,
            );
            if !suppressing {
                if !user_echo
                    && matches!(event, Event::UserPromptSent { .. })
                    && self
                        .between_prompt
                        .begin_remote_after_failure(now_ms(), &self.terminal_claim)
                {
                    self.start_turn(received_ms).await;
                }
                self.observe_turn_text(&event);
            }
            if self.event_tx.send(event).await.is_err() {
                break;
            }
        }
    }

    /// Re-tail tasks a previous daemon left open: their end may already be in
    /// the transcript, so each tailer reads it from the start.
    pub(super) async fn resume_task_tailing(
        &self,
        session_id: &str,
        tasks: Vec<BackgroundTaskLaunch>,
    ) {
        if !matches!(self.bg_transcript_source, TranscriptSource::Host) {
            return;
        }
        for task in tasks {
            spawn_task_tailer(
                task,
                session_id.to_string(),
                self.claude_home.clone(),
                self.bg_tasks.clone(),
                self.between_prompt.bg_agents.clone(),
                self.event_tx.downgrade(),
                TailerStart::Resumed,
                None,
            )
            .await;
        }
    }

    /// A frame the runner held for this connection while it adopted the turn stays
    /// history, except for the limits that turn ends on.
    fn adopted_backlog_envelope(
        &self,
        admitted: &Admitted,
        local_prompt_signals: bool,
    ) -> Option<crate::acp::aoe_meta::Envelope> {
        if local_prompt_signals
            || !self.adopted_turn_active.load(Ordering::Relaxed)
            || self.aoe.is_loading_history()
        {
            return None;
        }
        let update = serde_json::to_value(&admitted.notification.update).ok()?;
        crate::acp::aoe_meta::from_update_value(&update).ok()?
    }

    async fn capture_limits(
        &self,
        envelope: &crate::acp::aoe_meta::Envelope,
        meta: &Option<agent_client_protocol::v1::schema::Meta>,
        turn: Option<u64>,
    ) {
        let mut invalidates = false;
        if let Some(report) = &envelope.rate_limit {
            let retained = self.record_window(report, received_at(meta), now_ms(), turn);
            // Expired quota cannot park the turn, but the rejection still
            // rules out validation of this request.
            invalidates = report.status == RateLimitStatus::Rejected
                && report.overage != Some(OverageStatus::Allowed);
            debug!(
                target: "acp.protocol",
                session = %self.session_label,
                ?report,
                retained,
                "observed _meta.aoe rate_limit"
            );
        }
        if let Some(turn_error) = &envelope.turn_error {
            *self.turn_error.lock().expect("turn error mutex poisoned") = Some(turn_error.clone());
            invalidates = true;
        }
        if invalidates {
            self.invalidate_prompt_candidate().await;
        }
    }

    fn record_window(
        &self,
        report: &crate::acp::aoe_meta::RateLimit,
        received_at: Option<i64>,
        now_ms: i64,
        turn: Option<u64>,
    ) -> bool {
        let received_ms = received_ms(received_at, now_ms);
        // The ordering gate can hold a report until its turn is over, or until a turn it
        // was too old for has opened.
        let opened = self.turns_opened.load(Ordering::Relaxed);
        if report.status == RateLimitStatus::Rejected
            && report.overage != Some(OverageStatus::Allowed)
            && report.resets_at.is_none()
            && (turn.is_some_and(|turn| opened > turn || (opened == turn && !self.turn_open()))
                || received_ms.saturating_add(UNOWNED_WINDOW_MS)
                    < self.turn_started_ms.load(Ordering::Relaxed))
        {
            return false;
        }
        let window = report.window.clone().unwrap_or_default();
        let rejected = report.status == RateLimitStatus::Rejected
            && report.overage != Some(OverageStatus::Allowed);
        let kept = || {
            let captures = self.rate_limit_rejections.lock();
            captures
                .expect("rate-limit capture mutex poisoned")
                .get(&window)
                .copied()
        };
        let mut set_at = self
            .window_set_at
            .lock()
            .expect("window times mutex poisoned");
        // The gate can release reports out of receipt order. Keep what that order gives:
        // an older one only dates a window left undated, with a reset then still ahead.
        if let Some(&newer) = set_at.get(&window).filter(|&&newer| received_ms < newer) {
            let dates = rejected
                && report
                    .resets_at
                    .as_deref()
                    .and_then(|at| crate::time::Timestamp::parse_rfc3339(at).ok())
                    .is_some_and(|at| at.as_unix_secs() > newer / 1000);
            if !dates || kept() != Some(None) {
                return false;
            }
        }
        let mut unowned = self
            .unowned_windows
            .lock()
            .expect("unowned windows mutex poisoned");
        let retained =
            record_primitive_rate_limit(&self.rate_limit_rejections, report, received_ms / 1000);
        // Also an undated rejection that leaves a kept reset: an older report must not clear it.
        if !rejected || retained {
            let at = set_at.entry(window.clone()).or_insert(received_ms);
            *at = received_ms.max(*at);
            if set_at.len() > MAX_WINDOW_TIMES {
                let oldest = set_at.iter().min_by_key(|(_, at)| **at);
                if let Some(oldest) = oldest.map(|(window, _)| window.clone()) {
                    set_at.remove(&oldest);
                }
            }
        }
        if retained && report.resets_at.is_none() && !self.turn_open() {
            unowned.insert(window, received_ms.saturating_add(UNOWNED_WINDOW_MS));
        } else {
            unowned.remove(&window);
        }
        retained
    }

    /// The opening turn takes the windows still in time; the late ones are dropped.
    fn claim_unowned_windows(&self, now_ms: i64) {
        let mut set_at = self
            .window_set_at
            .lock()
            .expect("window times mutex poisoned");
        let mut unowned = self
            .unowned_windows
            .lock()
            .expect("unowned windows mutex poisoned");
        let mut captures = self
            .rate_limit_rejections
            .lock()
            .expect("rate-limit capture mutex poisoned");
        for (window, deadline) in unowned.drain() {
            if now_ms > deadline && captures.get(&window) == Some(&None) {
                captures.remove(&window);
                set_at.remove(&window);
            }
        }
    }

    /// For a new prompt or conversation, which no earlier report concerns.
    pub(super) fn forget_windows(&self) {
        clear_captured_rejections(&self.rate_limit_rejections);
        self.window_set_at
            .lock()
            .expect("window times mutex poisoned")
            .clear();
    }

    /// The limit a failed prompt hit: from the turn's `turn_error` when one came, else from
    /// the error itself unless the proxy handles turn errors.
    pub(super) fn prompt_error_limit(
        &self,
        error: &agent_client_protocol::Error,
        now: crate::time::Timestamp,
    ) -> Option<RateLimitInfo> {
        let captured = captured_rate_limit_reset(&self.rate_limit_rejections, now);
        match self
            .turn_error
            .lock()
            .expect("turn error mutex poisoned")
            .as_ref()
        {
            Some(turn_error) => turn_error_limit(turn_error, &error.message, captured.as_ref()),
            None if self.turn_errors_claimed() => None,
            None => classify_rate_limit_error(error, captured.as_ref(), now),
        }
    }

    /// The adapter can end a limited turn normally, so a kept rejected
    /// window captured during it is the only evidence; park like the error path.
    /// A cancelled turn never parks. A turn ending in error parks on a kept window
    /// only when the proxy handles `rate_limit`.
    pub(super) fn completion_rate_limit(
        &self,
        result: &Result<PromptResponse, agent_client_protocol::Error>,
        cancelled: bool,
    ) -> Option<RateLimitInfo> {
        match result {
            Err(error) => {
                if cancelled {
                    clear_captured_rejections(&self.rate_limit_rejections);
                    return None;
                }
                let limit = self.prompt_error_limit(error, crate::time::Timestamp::now());
                let sent = self
                    .turn_error
                    .lock()
                    .expect("turn error mutex poisoned")
                    .is_some();
                if limit.is_some()
                    || sent
                    || !self.aoe.handles(Primitive::RateLimit)
                    || self.prompt_needs_auth(error)
                    || is_unsupported_session_error(error)
                {
                    return limit;
                }
            }
            Ok(response) if cancelled || matches!(response.stop_reason, StopReason::Cancelled) => {
                clear_captured_rejections(&self.rate_limit_rejections);
                return None;
            }
            Ok(_) => {}
        }
        let info = take_rate_limit_from_captured_rejection(
            &self.rate_limit_rejections,
            crate::time::Timestamp::now(),
        )?;
        info!(
            target: "acp.protocol",
            session = %self.session_label,
            resets_at = ?info.resets_at,
            "prompted turn ended on a rejected rate-limit window; parking session"
        );
        Some(info)
    }

    /// A dropped completion's turn ended before this daemon attached, so a window
    /// with no reset that no turn owns must not park a later one.
    pub(super) fn drop_kept_captures(&self) {
        if !self.prompt_in_flight.load(Ordering::Acquire) {
            // Past every deadline.
            self.claim_unowned_windows(i64::MAX);
        }
    }

    /// Whether no `turn_error` means none was sent, so core's own parsing stays off.
    fn turn_errors_claimed(&self) -> bool {
        self.aoe.handles(Primitive::TurnError)
            && !self.adopted_turn_signals_lost.load(Ordering::Relaxed)
    }

    /// Whether a failed prompt reports a missing login, by the same precedence.
    pub(super) fn prompt_needs_auth(&self, error: &agent_client_protocol::Error) -> bool {
        match self
            .turn_error
            .lock()
            .expect("turn error mutex poisoned")
            .as_ref()
        {
            Some(turn_error) => turn_error.kind == TurnErrorKind::AuthRequired,
            None if self.turn_errors_claimed() => false,
            None => {
                error.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED
                    && crate::acp::acp_client::is_authentication_failure(&error.message)
            }
        }
    }

    /// Whether a connection that failed with `message` lacks a login: a sent `turn_error`
    /// decides, else the text.
    pub(super) fn connection_needs_auth(&self, message: &str) -> bool {
        self.turn_error
            .lock()
            .expect("turn error mutex poisoned")
            .as_ref()
            .map_or_else(
                || crate::acp::acp_client::is_authentication_failure(message),
                |turn_error| turn_error.kind == TurnErrorKind::AuthRequired,
            )
    }

    /// Whether the proxy sent a `turn_error` of kind `auth_required`; message text never counts.
    pub(super) fn proxy_reported_sign_in(&self) -> bool {
        self.turn_error
            .lock()
            .expect("turn error mutex poisoned")
            .as_ref()
            .is_some_and(|turn_error| turn_error.kind == TurnErrorKind::AuthRequired)
    }

    /// Whether a sign-in the proxy reported outlives its lost control channel; a completed
    /// stored-session reset takes precedence.
    pub(super) fn sign_in_survives_control_loss(&self) -> bool {
        self.aoe.is_proxied()
            && self.proxy_reported_sign_in()
            && !self.context_reset_emitted.load(Ordering::Relaxed)
    }

    /// Whether a failed prompt reports a missing login, naming it as one for text consumers.
    pub(super) fn mark_sign_in_failure(&self, error: &mut agent_client_protocol::Error) -> bool {
        let auth_required = self.prompt_needs_auth(error);
        if auth_required && !crate::acp::acp_client::is_authentication_failure(&error.message) {
            error.message = format!("Authentication required: {}", error.message);
        }
        auth_required
    }

    /// Only rejections are retained (#3152); every observation is logged as
    /// the breadcrumb for a wrong reset time.
    async fn capture_rate_limit(&self, update: &SessionUpdate) {
        let SessionUpdate::UsageUpdate(u) = update else {
            return;
        };
        if self.aoe.handles(Primitive::RateLimit) {
            return;
        }
        let Some(raw) = u.meta.as_ref().and_then(|m| m.get("_claude/rateLimit")) else {
            return;
        };
        let retained = record_rate_limit_report(&self.rate_limit_rejections, &u.meta);
        if retained {
            self.invalidate_prompt_candidate().await;
        }
        debug!(
            target: "acp.protocol",
            session = %self.session_label,
            observed = %raw,
            retained,
            "observed adapter rate-limit meta"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::aoe_meta::Handled;
    use agent_client_protocol::v1::schema::{ContentChunk, SessionNotification, TextContent};

    #[test]
    fn error_aborted_and_unknown_raw_completions_never_carry_validation_evidence() {
        use crate::acp::provider_switch::{PromptValidationKind, PromptValidationOrigin};
        let (shared, _events) = echo_shared(true);
        *shared.prompt_candidate.lock().unwrap() = Some(PromptCandidate {
            request_id: 7,
            origin: PromptValidationOrigin {
                seq: 42,
                kind: PromptValidationKind::User,
            },
            native_session_id: "native".into(),
            turn: TurnIdentity {
                generation: 3,
                ordinal: 1,
            },
        });
        for outcome in [
            PromptOutcome::Aborted,
            PromptOutcome::Error {
                code: -32603,
                message: "rejected".into(),
                data: None,
            },
            PromptOutcome::Completed { stop_reason: None },
            PromptOutcome::Completed {
                stop_reason: Some("not_a_stop_reason".into()),
            },
        ] {
            let completion = RunnerPromptCompletion {
                request_id: 7,
                outcome,
            };
            assert!(shared
                .prompt_response_evidence(&completion, false)
                .is_none());
        }
        let mut completion = RunnerPromptCompletion {
            request_id: 8,
            outcome: PromptOutcome::Completed {
                stop_reason: Some("end_turn".into()),
            },
        };
        assert!(
            shared
                .prompt_response_evidence(&completion, false)
                .is_none(),
            "foreign canonical request"
        );
        completion.request_id = 7;
        assert!(
            shared.prompt_response_evidence(&completion, true).is_none(),
            "cancelled prompt"
        );
        assert!(
            shared
                .prompt_response_evidence(&completion, false)
                .is_some(),
            "matching raw response control"
        );
    }

    fn echo_shared(prompt_in_flight: bool) -> (Shared, mpsc::Receiver<Event>) {
        shared_for(&crate::acp::agent_profiles::CLAUDE, prompt_in_flight)
    }

    fn shared_for(
        profile: &'static AgentProfile,
        prompt_in_flight: bool,
    ) -> (Shared, mpsc::Receiver<Event>) {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (lifecycle_tx, _lifecycle_rx) = mpsc::channel(8);
        let shared = Shared::new(
            event_tx,
            "s-echo".to_string(),
            profile,
            lifecycle_tx,
            Arc::new(SessionState::default()),
            Arc::new(AtomicBool::new(prompt_in_flight)),
            None,
            Arc::new(SessionIngress::new(Some(SessionId::from("native")))),
            None,
            Arc::new(PreAssignment::new(false)),
        );
        (shared, event_rx)
    }

    async fn user_chunk_events(
        shared: Shared,
        mut event_rx: mpsc::Receiver<Event>,
        local_prompt_signals: bool,
    ) -> Vec<Event> {
        let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new("hello")));
        shared
            .handle_notification(
                Admitted {
                    notification: SessionNotification::new(
                        "native",
                        SessionUpdate::UserMessageChunk(chunk),
                    ),
                    from_child: false,
                    announced: false,
                    delegation: None,
                },
                local_prompt_signals,
            )
            .await;
        drop(shared);
        let mut events = Vec::new();
        while let Some(event) = event_rx.recv().await {
            events.push(event);
        }
        events
    }

    async fn user_echo_events(
        seed_user_replay: bool,
        prompt_in_flight: bool,
        local_prompt_signals: bool,
    ) -> Vec<Event> {
        let (shared, event_rx) = echo_shared(prompt_in_flight);
        shared
            .seed_user_replay
            .store(seed_user_replay, Ordering::Relaxed);
        user_chunk_events(shared, event_rx, local_prompt_signals).await
    }

    /// Delivers `updates`, stores what the Worker makes of them, and asks whether it still waits.
    async fn waits_after(
        shared: &Shared,
        event_rx: &mut mpsc::Receiver<Event>,
        store: &crate::acp::event_store::EventStore,
        updates: impl IntoIterator<Item = serde_json::Value>,
    ) -> Option<bool> {
        for update in updates {
            let update: SessionUpdate = serde_json::from_value(update).unwrap();
            let admitted = Admitted {
                notification: SessionNotification::new("native", update),
                from_child: false,
                announced: false,
                delegation: None,
            };
            shared.handle_notification(admitted, true).await;
            while let Ok(event) = event_rx.try_recv() {
                let seq = store.highest_seq("s") + 1;
                store.record("s", seq, &event).unwrap();
            }
        }
        store.awaits_background_wake("s", 0)
    }

    /// An imported history's `running` report that the ordering gate holds past the load
    /// installs no job hold.
    #[tokio::test]
    async fn a_report_held_past_a_load_installs_no_job_hold() {
        use serde_json::json;
        let (shared, _event_rx) = shared_for(&crate::acp::agent_profiles::OMP, false);
        let report = |meta: serde_json::Value| {
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "_meta": meta,
                "rawOutput": {"details": {"async": {"state": "running", "jobId": "j"}}}})
        };
        let send = |update: serde_json::Value| {
            let admitted = Admitted {
                notification: SessionNotification::new(
                    "native",
                    serde_json::from_value::<SessionUpdate>(update).unwrap(),
                ),
                from_child: false,
                announced: false,
                delegation: None,
            };
            shared.handle_notification(admitted, true)
        };
        shared.aoe.set_loading_history(true);
        send(report(
            json!({"aoe": {"v": 4, "key": "k", "after_adapter_sequence": 1}}),
        ))
        .await;
        shared.aoe.set_loading_history(false);
        // Adapter frame 1 releases the held report.
        send(json!({"sessionUpdate": "usage_update", "used": 1, "size": 2})).await;
        assert!(!shared.background_jobs.running());
        send(report(json!(null))).await;
        assert!(shared.background_jobs.running(), "a live report holds");
    }

    /// A proxy that claims `rate_limit` replaces core's Claude meta reading; either way the
    /// turn parks once.
    #[tokio::test]
    async fn a_handled_rate_limit_skips_the_claude_meta_and_parks_once() {
        use serde_json::json;
        let claude = json!({"status": "rejected", "rateLimitType": "five_hour", "resetsAt": 4_070_905_200_i64});
        let primitive = json!({"v": 4, "key": "k", "rate_limit":
            {"status": "rejected", "resets_at": "2099-01-01T00:00:00Z", "window": "seven_day"}});
        for (claimed, meta, want) in [
            (
                true,
                json!({"_claude/rateLimit": claude.clone(), "aoe": primitive}),
                "seven_day",
            ),
            (false, json!({"_claude/rateLimit": claude}), "five_hour"),
        ] {
            let (shared, _event_rx) = echo_shared(false);
            let handled = claimed
                .then_some(Primitive::RateLimit)
                .into_iter()
                .collect();
            shared.aoe.begin_connection(true, handled);
            let update: SessionUpdate = serde_json::from_value(json!({
                "sessionUpdate": "usage_update", "used": 1, "size": 2, "_meta": meta,
            }))
            .unwrap();
            let admitted = Admitted {
                notification: SessionNotification::new("native", update),
                from_child: false,
                announced: false,
                delegation: None,
            };
            shared.handle_notification(admitted, true).await;
            let got: Vec<_> = shared
                .rate_limit_rejections
                .lock()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            assert_eq!(got, [want]);
            let now = crate::time::Timestamp::now();
            let take =
                || take_rate_limit_from_captured_rejection(&shared.rate_limit_rejections, now);
            assert_eq!(take().map(|info| info.kind).as_deref(), Some(want));
            assert!(take().is_none(), "{claimed}: parks once");
        }
    }

    /// A turn ending in error parks on a kept rejected window only when the proxy handles
    /// `rate_limit` and sent no `turn_error`; otherwise the error text or the sent kind decides.
    #[tokio::test]
    async fn an_errored_turn_parks_on_a_kept_window_only_when_rate_limit_is_handled() {
        let plain = agent_client_protocol::Error::internal_error().data("boom");
        let auth = || {
            Some(TurnError {
                kind: TurnErrorKind::AuthRequired,
                message: None,
            })
        };
        let mut auth_err = agent_client_protocol::Error::internal_error();
        auth_err.message = "Authentication required".into();
        auth_err.code = agent_client_protocol::ErrorCode::AUTH_REQUIRED;
        let rl = Handled::from_iter([Primitive::RateLimit]);
        let limited = || {
            Some(TurnError {
                kind: TurnErrorKind::RateLimit,
                message: None,
            })
        };
        for (handles, sent, cancelled, error, parks) in [
            (rl, None, false, &plain, true),
            (Handled::default(), None, false, &plain, false),
            (rl, auth(), false, &plain, false),
            (rl, None, true, &plain, false),
            (rl, limited(), true, &plain, false),
            (rl, None, false, &auth_err, false),
        ] {
            let (shared, _event_rx) = echo_shared(false);
            shared.aoe.begin_connection(true, handles);
            *shared.turn_error.lock().unwrap() = sent;
            shared
                .rate_limit_rejections
                .lock()
                .unwrap()
                .insert("seven_day".into(), Some(4_070_905_200));
            let got = shared.completion_rate_limit(&Err(error.clone()), cancelled);
            assert_eq!(got.is_some(), parks, "{handles:?}");
        }
    }

    /// A replayed report is judged when the runner received it: an undated rejection
    /// keeps a reset that was still ahead then.
    #[tokio::test]
    async fn a_received_stamp_is_the_time_an_undated_rejection_is_judged_at() {
        use serde_json::json;
        for (stamp, want) in [(Some(946_684_800_000_i64), Some(946_771_200)), (None, None)] {
            let (shared, _event_rx) = echo_shared(true);
            shared
                .aoe
                .begin_connection(true, Handled::from_iter([Primitive::RateLimit]));
            for (key, resets_at) in [("a", Some("2000-01-02T00:00:00Z")), ("b", None)] {
                let notification = serde_json::from_value(json!({
                    "sessionId": "native",
                    "_meta": {crate::acp::aoe_meta::RECEIVED_AT_META: stamp},
                    "update": {"sessionUpdate": "usage_update", "used": 1, "size": 2,
                        "_meta": {"aoe": {"v": 4, "key": key,
                            "rate_limit": {"status": "rejected", "resets_at": resets_at}}}},
                }))
                .unwrap();
                let admitted = Admitted {
                    notification,
                    from_child: false,
                    announced: false,
                    delegation: None,
                };
                shared.handle_notification(admitted, true).await;
            }
            let kept = shared
                .rate_limit_rejections
                .lock()
                .unwrap()
                .get("")
                .copied();
            assert_eq!(kept, Some(want), "{stamp:?}");
        }
    }

    /// A window with no reset reported between turns parks only a turn that opens soon.
    #[tokio::test]
    async fn an_undated_window_waits_only_briefly_for_a_turn() {
        let report: crate::acp::aoe_meta::RateLimit =
            serde_json::from_value(serde_json::json!({"status": "rejected"})).unwrap();
        // `held` is the turn the report may count for and the turns opened by its release.
        for (open, held, started, stamp, seen_at, turn_at, parks) in [
            (false, None, 0, None, 0, UNOWNED_WINDOW_MS, true),
            (false, None, 0, None, 0, UNOWNED_WINDOW_MS + 1, false),
            (false, None, 0, Some(0), 120_000, 130_000, false),
            (true, None, 0, None, 0, 86_400_000, true),
            // Held until a later turn had opened.
            (true, None, 120_000, Some(0), 121_000, 121_000, false),
            // Released in its own turn, after it, and in the next one.
            (true, Some((1, 1)), 0, None, 0, 0, true),
            (false, Some((1, 1)), 0, None, 0, 0, false),
            (true, Some((1, 2)), 0, None, 0, 0, false),
        ] {
            let (shared, _event_rx) = echo_shared(open);
            shared.turn_started_ms.store(started, Ordering::Relaxed);
            let turn = held.map(|(turn, opened)| {
                shared.turns_opened.store(opened, Ordering::Relaxed);
                turn
            });
            shared.record_window(&report, stamp, seen_at, turn);
            shared.claim_unowned_windows(turn_at);
            let ok = Ok(PromptResponse::new(StopReason::EndTurn));
            let got = shared.completion_rate_limit(&ok, false);
            assert_eq!(
                got.is_some(),
                parks,
                "open {open}, {held:?}, turn at {turn_at}"
            );
        }
    }

    /// A turn opens when the runner received its first frame, however late it is processed.
    #[tokio::test]
    async fn a_late_processed_turn_takes_the_window_it_was_in_time_for() {
        use serde_json::json;
        let report: crate::acp::aoe_meta::RateLimit =
            serde_json::from_value(json!({"status": "rejected"})).unwrap();
        let (shared, _event_rx) = echo_shared(false);
        shared.record_window(&report, Some(1_000_000), now_ms(), None);
        let notification = serde_json::from_value(json!({
            "sessionId": "native",
            "_meta": {crate::acp::aoe_meta::RECEIVED_AT_META: 1_010_000},
            "update": {"sessionUpdate": "tool_call", "toolCallId": "t", "title": "T"},
        }))
        .unwrap();
        let admitted = Admitted {
            notification,
            from_child: false,
            announced: false,
            delegation: None,
        };
        shared.handle_notification(admitted, true).await;
        assert!(shared.between_prompt.is_active());
        assert!(shared
            .rate_limit_rejections
            .lock()
            .unwrap()
            .contains_key(""));
    }

    /// Reports of one window applied out of order end as receipt order would.
    #[tokio::test]
    async fn an_older_report_applied_late_does_not_undo_a_newer_one() {
        use serde_json::json;
        const FAR: &str = "2100-01-01T00:00:00Z";
        let far = Some(Some(4_102_444_800));
        let dated = json!({"status": "rejected", "resets_at": FAR});
        let past = json!({"status": "rejected", "resets_at": "1970-01-01T00:02:30Z"});
        let undated = json!({"status": "rejected"});
        let allowed = json!({"status": "allowed"});
        // In the order applied, each with its receipt time.
        for (applied, want) in [
            (vec![(&dated, 200_000), (&allowed, 100_000)], far),
            (vec![(&allowed, 200_000), (&dated, 100_000)], None),
            (vec![(&undated, 200_000), (&dated, 100_000)], far),
            (vec![(&undated, 200_000), (&past, 100_000)], Some(None)),
            (
                vec![(&dated, 100_000), (&undated, 200_000), (&allowed, 150_000)],
                far,
            ),
            // Within one second.
            (vec![(&dated, 100_900), (&allowed, 100_100)], far),
        ] {
            let (shared, _event_rx) = echo_shared(true);
            for &(report, stamp) in &applied {
                let report = serde_json::from_value(report.clone()).unwrap();
                shared.record_window(&report, Some(stamp), now_ms(), None);
            }
            let got = shared
                .rate_limit_rejections
                .lock()
                .unwrap()
                .get("")
                .copied();
            assert_eq!(got, want, "{applied:?}");
        }
    }

    /// A cancelled turn that ends normally does not consume a kept rejected window.
    #[tokio::test]
    async fn a_cancelled_turn_ending_normally_does_not_park_on_a_kept_window() {
        for (cancelled, parks) in [(false, true), (true, false)] {
            let (shared, _event_rx) = echo_shared(false);
            shared
                .rate_limit_rejections
                .lock()
                .unwrap()
                .insert("seven_day".into(), Some(4_070_905_200));
            let ok = Ok(PromptResponse::new(StopReason::EndTurn));
            assert_eq!(
                shared.completion_rate_limit(&ok, cancelled).is_some(),
                parks
            );
            if cancelled {
                assert!(shared.rate_limit_rejections.lock().unwrap().is_empty());
            }
        }
    }

    /// A `turn_error` the runner held while this connection adopted the turn decides
    /// how the adopted completion ends (#7744).
    #[tokio::test]
    async fn an_adopted_turn_reads_the_held_turn_error() {
        let (shared, _event_rx) = echo_shared(true);
        shared.aoe.begin_connection(
            true,
            Handled::from_iter([
                Primitive::Ephemeral,
                Primitive::TurnError,
                Primitive::RateLimit,
            ]),
        );
        shared.adopted_turn_active.store(true, Ordering::Relaxed);
        let update: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": ""},
            "_meta": {"aoe": {"v": 4, "key": "k", "ephemeral": true,
                "turn_error": {"kind": "rate_limit"}}},
        }))
        .unwrap();
        shared
            .apply_replay(vec![Admitted {
                notification: SessionNotification::new("native", update),
                from_child: false,
                announced: false,
                delegation: None,
            }])
            .await;
        let error = agent_client_protocol::Error::internal_error();
        assert!(shared.completion_rate_limit(&Err(error), false).is_some());
    }

    /// A missing login that also carries a limit's `errorKind` ends as the sign-in startup error.
    #[tokio::test]
    async fn a_sign_in_failure_is_not_reported_as_a_limit() {
        let (shared, mut event_rx) = echo_shared(false);
        shared
            .aoe
            .begin_connection(true, Handled::from_iter([Primitive::TurnError]));
        *shared.turn_error.lock().unwrap() = Some(TurnError {
            kind: TurnErrorKind::AuthRequired,
            message: None,
        });
        let mut error = agent_client_protocol::Error::internal_error();
        error.data = Some(serde_json::json!({ "errorKind": "rate_limit" }));
        assert!(shared.mark_sign_in_failure(&mut error));
        super::super::report_connection_error(&error, &shared, &Default::default(), false).await;
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            Event::AgentStartupError {
                cause: Some(crate::acp::state::StartupCause::AuthRequired),
                ..
            }
        ));
        // Before the session is ready, the launch itself fails with the typed error.
        let mut error = agent_client_protocol::Error::internal_error();
        assert!(shared.mark_sign_in_failure(&mut error));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let ready_tx = tokio::sync::Mutex::new(Some(ready_tx));
        super::super::report_connection_error(&error, &shared, &ready_tx, false).await;
        assert!(matches!(
            ready_rx.await,
            Ok(Err(crate::acp::acp_client::AcpError::AuthRequired(_)))
        ));
    }

    /// A reported sign-in survives a lost control channel unless a stored-session reset ran.
    #[tokio::test]
    async fn a_stored_session_reset_outranks_a_reported_sign_in_on_control_loss() {
        let (shared, _event_rx) = echo_shared(false);
        shared
            .aoe
            .begin_connection(true, Handled::from_iter([Primitive::TurnError]));
        assert!(!shared.sign_in_survives_control_loss());
        *shared.turn_error.lock().unwrap() = Some(TurnError {
            kind: TurnErrorKind::AuthRequired,
            message: None,
        });
        assert!(shared.sign_in_survives_control_loss());
        shared.context_reset_emitted.store(true, Ordering::Relaxed);
        assert!(!shared.sign_in_survives_control_loss());
    }

    /// A proxy that reported a sign-in and then exited ends as the sign-in error, not a lost
    /// integration; an exit without that signal stays a lost integration.
    #[tokio::test]
    async fn a_proxy_exit_after_a_sign_in_report_is_a_sign_in_error() {
        let (shared, mut event_rx) = echo_shared(false);
        shared
            .aoe
            .begin_connection(true, Handled::from_iter([Primitive::TurnError]));
        shared.transport_closed.store(true, Ordering::Relaxed);
        let mut error = agent_client_protocol::Error::internal_error();
        error.message = "Authentication required".into();
        super::super::report_connection_error(&error, &shared, &Default::default(), false).await;
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            Event::IntegrationLost { .. }
        ));
        *shared.turn_error.lock().unwrap() = Some(TurnError {
            kind: TurnErrorKind::AuthRequired,
            message: None,
        });
        super::super::report_connection_error(&error, &shared, &Default::default(), false).await;
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            Event::AgentStartupError {
                cause: Some(crate::acp::state::StartupCause::AuthRequired),
                ..
            }
        ));
    }

    /// A `turn_error` decides a missing login and a limit; without one, only a proxy that does
    /// not claim turn errors has core read the error itself.
    #[tokio::test]
    async fn a_turn_error_decides_auth_and_limits() {
        let mut claude_auth = agent_client_protocol::Error::internal_error();
        claude_auth.message = "Authentication required".into();
        claude_auth.code = agent_client_protocol::ErrorCode::AUTH_REQUIRED;
        let mut claude_limit = agent_client_protocol::Error::internal_error();
        claude_limit.data = Some(serde_json::json!({ "errorKind": "rate_limit" }));
        let plain = agent_client_protocol::Error::internal_error();
        let sent = |kind| {
            Some(TurnError {
                kind,
                message: None,
            })
        };
        // (handles turn_error, sent turn error, error, needs auth, parks)
        let cases = [
            (false, None, &claude_auth, true, false),
            (true, None, &claude_auth, false, false),
            (true, sent(TurnErrorKind::AuthRequired), &plain, true, false),
            (
                true,
                sent(TurnErrorKind::Overloaded),
                &claude_auth,
                false,
                false,
            ),
            (false, None, &claude_limit, false, true),
            (true, None, &claude_limit, false, false),
            (true, sent(TurnErrorKind::RateLimit), &plain, false, true),
            (
                true,
                sent(TurnErrorKind::Overloaded),
                &claude_limit,
                false,
                false,
            ),
        ];
        for (handled, turn_error, error, auth, parks) in cases {
            let (shared, _event_rx) = echo_shared(false);
            let claims = handled
                .then_some(Primitive::TurnError)
                .into_iter()
                .collect();
            shared.aoe.begin_connection(true, claims);
            *shared.turn_error.lock().unwrap() = turn_error.clone();
            let now = crate::time::Timestamp::now();
            let got = (
                shared.prompt_needs_auth(error),
                shared.prompt_error_limit(error, now).is_some(),
            );
            assert_eq!(
                got,
                (auth, parks),
                "{handled} {turn_error:?} {}",
                error.message
            );
        }
    }

    /// One envelope may arm a monitor and end it, on a frame that also has the raw arguments.
    #[tokio::test]
    async fn a_monitor_ended_in_its_own_frame_leaves_no_wait() {
        use serde_json::json;
        let mut got = Vec::new();
        for raw in [
            json!(null),
            json!({"command": "tail -f log", "persistent": true}),
        ] {
            let (shared, mut event_rx) = echo_shared(false);
            shared.aoe.begin_connection(
                true,
                [Primitive::Monitor, Primitive::BackgroundTask]
                    .into_iter()
                    .collect(),
            );
            let tmp = tempfile::tempdir().unwrap();
            let store = crate::acp::event_store::EventStore::open(&tmp.path().join("acp.db"), 1000)
                .unwrap();
            let call = |id: &str, aoe: serde_json::Value| {
                json!({
                    "sessionUpdate": "tool_call", "toolCallId": id, "title": "Monitor",
                    "rawInput": raw, "_meta": {"aoe": aoe},
                })
            };
            let end = |id: &str| json!({"id": id, "state": "ended"});
            let mut waits = Vec::new();
            for update in [
                call("other", json!({"v": 4, "key": "k1", "monitor": {}})),
                call(
                    "short",
                    json!({"v": 4, "key": "k2", "monitor": {}, "background_task": end("short")}),
                ),
                json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "other",
                    "_meta": {"aoe": {"v": 4, "key": "k3", "background_task": end("other")}},
                }),
            ] {
                waits.push(waits_after(&shared, &mut event_rx, &store, [update]).await);
            }
            got.push(waits);
        }
        // After the other monitor's arm, the short monitor, and the other's end.
        assert_eq!(
            got,
            [[Some(true), Some(true), Some(false)]; 2],
            "without and with raw arguments"
        );
    }

    #[tokio::test]
    async fn a_failed_task_behind_a_proxy_finishes_as_failed() {
        use crate::acp::state::BackgroundTaskStatus;
        let (shared, mut event_rx) = echo_shared(false);
        shared
            .aoe
            .begin_connection(true, Handled::from_iter([Primitive::BackgroundTask]));
        for (key, task) in [
            (
                "k1",
                serde_json::json!({"id": "b", "state": "started", "ttl_ms": 60_000}),
            ),
            (
                "k2",
                serde_json::json!({"id": "b", "state": "ended", "status": "failed", "exit_code": 2}),
            ),
        ] {
            let update: SessionUpdate = serde_json::from_value(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": ""},
                "_meta": {"aoe": {"v": 4, "key": key, "background_task": task}},
            }))
            .unwrap();
            let admitted = Admitted {
                notification: SessionNotification::new("native", update),
                from_child: false,
                announced: false,
                delegation: None,
            };
            shared.handle_notification(admitted, true).await;
        }
        drop(shared);
        let mut ends = Vec::new();
        while let Some(event) = event_rx.recv().await {
            if let Event::BackgroundTaskFinished {
                task_id,
                status,
                exit_code,
                ..
            } = event
            {
                ends.push((task_id, status, exit_code));
            }
        }
        assert_eq!(
            ends,
            [("b".to_string(), Some(BackgroundTaskStatus::Failed), Some(2))]
        );
    }

    /// A lease renewal rides on an empty `tool_call_update`; while idle it opens no turn
    /// (#8468). A real tool update still does.
    #[tokio::test]
    async fn a_lease_renewal_opens_no_turn_between_prompts() {
        use serde_json::json;
        for (primitive, field) in [
            (Primitive::BackgroundTask, "background_task"),
            (Primitive::WorkflowRun, "workflow_run"),
        ] {
            let (shared, _event_rx) = echo_shared(false);
            shared
                .aoe
                .begin_connection(true, Handled::from_iter([primitive]));
            let frame = |key: &str, mut update: serde_json::Value| {
                update["sessionUpdate"] = json!("tool_call_update");
                update["toolCallId"] = json!("call");
                update["_meta"] = json!({"aoe": {"v": 4, "key": key,
                    field: {"id": "r", "state": "started", "ttl_ms": 60_000}}});
                Admitted {
                    notification: SessionNotification::new(
                        "native",
                        serde_json::from_value(update).unwrap(),
                    ),
                    from_child: false,
                    announced: false,
                    delegation: None,
                }
            };
            let opened = || shared.turns_opened.load(Ordering::Relaxed);
            let renewal = frame("k1", json!({}));
            shared.handle_notification(renewal, true).await;
            assert_eq!(opened(), 0, "{field} renewal");
            let update = frame("k2", json!({"status": "in_progress"}));
            shared.handle_notification(update, true).await;
            assert_eq!(opened(), 1, "{field} tool update");
        }
    }

    /// Claude's private results reach the Worker with and without a proxy. Behind one, the typed
    /// end names the call; without one, `TaskStop` names Claude's task id.
    #[tokio::test]
    async fn a_monitor_ends_by_its_call_behind_a_proxy_and_by_its_task_without_one() {
        use serde_json::json;
        for proxied in [true, false] {
            let (shared, mut event_rx) = echo_shared(false);
            shared.aoe.begin_connection(
                proxied,
                proxied
                    .then_some([Primitive::Monitor, Primitive::BackgroundTask])
                    .into_iter()
                    .flatten()
                    .collect(),
            );
            let tmp = tempfile::tempdir().unwrap();
            let store = crate::acp::event_store::EventStore::open(&tmp.path().join("acp.db"), 1000)
                .unwrap();
            let started = |call: &str| {
                let mut update = json!({
                    "sessionUpdate": "tool_call", "toolCallId": call, "title": "Monitor",
                    "rawInput": {"command": "tail -f log", "persistent": true},
                });
                if proxied {
                    update["_meta"] = json!({"aoe": {
                        "v": 4, "key": format!("arm-{call}"), "monitor": {"description": "log"},
                    }});
                }
                update
            };
            let answered = |call: &str, tool: &str, response: serde_json::Value| {
                json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": call,
                    "_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}},
                })
            };
            let ran = |call: &str, task: &str| {
                answered(call, "Monitor", json!({"taskId": task, "persistent": true}))
            };
            // A monitor that ends by itself leaves no private `TaskStop` beside the typed end.
            let ended = |call: &str, task: &str| {
                if proxied {
                    return json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": call,
                        "_meta": {"aoe": {
                            "v": 4, "key": format!("end-{call}"),
                            "background_task": {"id": call, "state": "ended"},
                        }},
                    });
                }
                let message = format!("Successfully stopped task: {task}");
                let response = json!({"message": message, "task_id": task});
                answered(&format!("stop-{call}"), "TaskStop", response)
            };
            let mut waits = Vec::new();
            for updates in [
                vec![
                    started("call-a"),
                    started("call-b"),
                    ran("call-a", "task-a"),
                    ran("call-b", "task-b"),
                ],
                vec![ended("call-a", "task-a")],
                vec![ended("call-b", "task-b")],
            ] {
                waits.push(waits_after(&shared, &mut event_rx, &store, updates).await);
            }
            assert_eq!(
                waits,
                [Some(true), Some(true), Some(false)],
                "proxied={proxied}, after both started, after each end"
            );
        }
    }

    /// A script that exits says so only in the transcript.
    #[tokio::test]
    async fn a_monitor_releases_its_wait_by_its_own_end_or_a_stop() {
        use crate::acp::state::BackgroundTaskStatus::{Completed, Stopped};
        use serde_json::json;
        use std::time::Duration;
        let notification = |body: &str| {
            json!({"type": "queue-operation", "operation": "enqueue", "content": format!(
                "<task-notification><task-id>task-a</task-id><tool-use-id>call-a</tool-use-id>{body}</task-notification>"
            )})
        };
        let end = notification("<status>completed</status>");
        let other = json!({"type": "user"});
        // (case, timeout, transcript, status of the end, still followed before a stop)
        for (name, timeout_ms, transcript, status, followed) in [
            ("persistent", None, Some(&end), Completed, false),
            ("bounded", Some(300_000), Some(&end), Completed, false),
            ("followed", None, Some(&other), Stopped, true),
            ("timed out", Some(1), Some(&other), Stopped, false),
            ("no transcript", None, None, Stopped, false),
        ] {
            let persistent = timeout_ms.is_none();
            let tmp = tempfile::tempdir().unwrap();
            let project = tmp.path().join("projects/p");
            std::fs::create_dir_all(&project).unwrap();
            if let Some(entry) = transcript {
                std::fs::write(project.join("native.jsonl"), format!("{entry}\n")).unwrap();
            }
            let (mut shared, mut event_rx) = echo_shared(false);
            shared.claude_home = Some(tmp.path().to_path_buf());
            shared.aoe.begin_connection(false, Handled::default());
            let store = crate::acp::event_store::EventStore::open(&tmp.path().join("acp.db"), 1000)
                .unwrap();
            let answered = |call: &str, tool: &str, response: serde_json::Value| {
                json!({"sessionUpdate": "tool_call_update", "toolCallId": call,
                    "_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}}})
            };
            let arm = [
                json!({"sessionUpdate": "tool_call", "toolCallId": "call-a", "title": "Monitor",
                    "rawInput": {"command": "tail -f log", "persistent": persistent}}),
                answered(
                    "call-a",
                    "Monitor",
                    json!({"taskId": "task-a", "timeoutMs": timeout_ms.unwrap_or(300_000), "persistent": persistent}),
                ),
            ];
            waits_after(&shared, &mut event_rx, &store, arm).await;
            if status == Stopped {
                if followed {
                    assert!(Arc::strong_count(&shared.bg_tasks) > 1, "{name}: followed");
                    assert!(
                        !shared.bg_tasks.has_non_monitor(),
                        "{name}: a reset is not refused"
                    );
                } else {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while Arc::strong_count(&shared.bg_tasks) > 1 {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .expect("following was given up");
                }
                let waits = store.awaits_background_wake("s", 0);
                assert_eq!(waits, Some(true), "{name}: before the stop");
                let message = "Successfully stopped task: task-a";
                let response = json!({"message": message, "task_id": "task-a"});
                let stop = answered("call-stop", "TaskStop", response);
                waits_after(&shared, &mut event_rx, &store, [stop]).await;
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut waits = store.awaits_background_wake("s", 0);
            while waits == Some(true) {
                let Ok(Some(event)) = tokio::time::timeout_at(deadline, event_rx.recv()).await
                else {
                    break;
                };
                store
                    .record("s", store.highest_seq("s") + 1, &event)
                    .unwrap();
                waits = store.awaits_background_wake("s", 0);
            }
            assert_eq!(waits, Some(false), "{name}: released");
            drop(shared);
            while let Some(event) = tokio::time::timeout_at(deadline, event_rx.recv())
                .await
                .expect("the channel closes")
            {
                store
                    .record("s", store.highest_seq("s") + 1, &event)
                    .unwrap();
            }
            let ends: Vec<_> = store
                .replay_from("s", 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    Event::BackgroundTaskFinished { status, .. } => Some(status),
                    _ => None,
                })
                .collect();
            assert_eq!(ends, [Some(status)], "{name}: one known end");
        }
    }

    /// Nothing sees the task end, so only its own stop may end it, and no monitor is shown.
    #[tokio::test]
    async fn a_background_task_in_a_sandbox_has_no_seen_end_until_it_is_stopped() {
        use crate::acp::state::{AcpState, BackgroundTaskStatus};
        let (mut shared, mut event_rx) = echo_shared(false);
        shared.bg_transcript_source = TranscriptSource::Container {
            runtime: "docker",
            container: "box".into(),
        };
        shared.claude_home = Some("/nonexistent".into());
        for meta in [
            serde_json::json!({
                "toolName": "Monitor",
                "toolResponse": {"taskId": "m1", "timeoutMs": 300_000, "persistent": true},
            }),
            serde_json::json!({
                "toolName": "Workflow",
                "toolResponse": {"status": "async_launched", "taskId": "w1", "runId": "r1"},
            }),
            serde_json::json!({
                "toolName": "TaskStop",
                "toolResponse": {"message": "Successfully stopped task: w1", "task_id": "w1"},
            }),
        ] {
            let mut update = agent_client_protocol::v1::schema::ToolCallUpdate::new(
                "tc-1",
                agent_client_protocol::v1::schema::ToolCallUpdateFields::new(),
            );
            update.meta = serde_json::json!({ "claudeCode": meta })
                .as_object()
                .cloned();
            shared
                .handle_notification(
                    Admitted {
                        notification: SessionNotification::new(
                            "native",
                            SessionUpdate::ToolCallUpdate(update),
                        ),
                        from_child: false,
                        announced: false,
                        delegation: None,
                    },
                    true,
                )
                .await;
        }
        drop(shared);
        let mut state = AcpState::default();
        let armed = Event::MonitorArmed {
            description: Some("ci".into()),
            timeout_ms: None,
            tool_call_id: None,
        };
        state.apply_event(1, armed).unwrap();
        let mut ends = Vec::new();
        let mut seq = 1;
        let mut monitor_started = false;
        while let Some(event) = event_rx.recv().await {
            monitor_started |= matches!(event, Event::MonitorTaskStarted { .. });
            if let Event::BackgroundTaskFinished {
                task_id, status, ..
            } = &event
            {
                ends.push((task_id.clone(), *status));
            }
            seq += 1;
            state.apply_event(seq, event).unwrap();
        }
        assert!(monitor_started);
        assert_eq!(
            ends,
            [
                ("w1".to_string(), None),
                ("w1".to_string(), Some(BackgroundTaskStatus::Stopped)),
            ]
        );
        assert!(state.background_tasks.is_empty());
        assert_eq!(
            state.armed_monitor.and_then(|m| m.description).as_deref(),
            Some("ci")
        );
    }

    #[tokio::test]
    async fn user_message_chunk_records_replay_and_remote_messages_only() {
        // Echo of an AoE prompt is already recorded locally (#5224).
        assert!(user_echo_events(false, true, true).await.is_empty());
        // Replayed update committed with the session belongs to no live message.
        assert!(user_echo_events(false, false, false).await.is_empty());
        // Import replay and an idle Remote Control message are recorded.
        for (seed, in_flight) in [(true, true), (true, false), (false, false)] {
            assert!(
                matches!(
                    user_echo_events(seed, in_flight, true).await.as_slice(),
                    [Event::UserPromptSent { text, .. }] if text == "hello"
                ),
                "seed={seed} in_flight={in_flight}"
            );
        }
    }

    /// A replay may reach us before or after the load or fork reply.
    #[tokio::test]
    async fn prompts_seeding_the_log_are_recorded_as_history() {
        use crate::daemon::PromptOrigin;
        for (seed, live, want) in [
            (true, false, PromptOrigin::History),
            (true, true, PromptOrigin::History),
            (false, true, PromptOrigin::Unknown),
        ] {
            let events = user_echo_events(seed, false, live).await;
            assert!(
                matches!(events.as_slice(), [Event::UserPromptSent { origin, .. }] if *origin == want),
                "seed={seed} live={live}: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_live_remote_prompt_after_rejection_can_finish_but_echoes_and_replay_cannot() {
        let (shared, mut events) = echo_shared(false);
        assert!(shared.terminal_claim.claim_failed());
        let failed_epoch = shared.terminal_claim.current_turn();
        *shared.last_prompt.lock().unwrap() = ("rejected".into(), now_ms());
        let notify = |update, live| {
            shared.handle_notification(
                Admitted {
                    notification: SessionNotification::new("native", update),
                    from_child: false,
                    announced: false,
                    delegation: None,
                },
                live,
            )
        };
        let chunk = |text| ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
        notify(SessionUpdate::UserMessageChunk(chunk("rejected")), true).await;
        notify(SessionUpdate::UserMessageChunk(chunk("historical")), false).await;
        notify(
            SessionUpdate::AgentMessageChunk(chunk("late rejected reply")),
            true,
        )
        .await;
        assert!(shared.terminal_claim.failed());
        assert_eq!(
            shared.between_prompt.take_idle_fire(i64::MAX, false, false),
            None
        );
        assert_eq!(shared.terminal_claim.current_turn(), failed_epoch);
        assert!(matches!(
            events.try_recv(),
            Ok(Event::AgentMessageChunk { .. })
        ));
        assert!(events.try_recv().is_err());

        notify(
            SessionUpdate::UserMessageChunk(chunk("remote request")),
            true,
        )
        .await;
        notify(SessionUpdate::AgentMessageChunk(chunk("new reply")), true).await;
        assert!(matches!(events.try_recv(), Ok(Event::TurnStarted { .. })));
        assert!(
            matches!(events.try_recv(), Ok(Event::UserPromptSent { text, .. }) if text == "remote request")
        );
        assert!(
            matches!(events.try_recv(), Ok(Event::AgentMessageChunk { text, .. }) if text == "new reply")
        );
        assert!(shared
            .between_prompt
            .take_idle_fire(i64::MAX, false, false)
            .is_some());
        assert!(shared.terminal_claim.claim());
    }
}
