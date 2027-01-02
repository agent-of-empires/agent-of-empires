//! Turn state shared between the notification handler and the command loop,
//! and the `session/update` handler itself.

use super::subagents::BackgroundReport;
use crate::acp::acp_client::aoe_ingress::{
    received_at, received_ms, AoeIngress, Delivered, Ingested,
};
use crate::acp::acp_client::between_prompt::BetweenPromptTracker;
use crate::acp::acp_client::control::{
    publish_adopted_completion, AdoptedCompletionPublication, DaemonControlClient,
};
use crate::acp::acp_client::lifecycle::{
    classify_lifecycle_signal, forward_lifecycle_signals, BackgroundJobs, LifecycleEnvelope,
    LifecycleSignal, TerminalClaim,
};
use crate::acp::acp_client::rate_limit::{
    captured_rate_limit_reset, classify_rate_limit_error, clear_captured_rejections,
    latest_future_reset, primitive_rate_limit_update, record_primitive_rate_limit,
    record_rate_limit_report, take_rate_limit_from_captured_rejection, turn_error_limit,
    AgentTurnText, CapturedWindows,
};
use crate::acp::acp_client::session_identity::{IngressUpdate, PendingIngress, SessionIngress};
use crate::acp::acp_client::session_sandbox::SessionSandbox;
use crate::acp::acp_client::tool_context::{
    apply_restored_presentation, capture_tool_context_input, restore_presentation,
    restore_wake_tool_title, shell_command, update_tool_context_cache, ToolCallContextCache,
    ToolContextCache,
};
use crate::acp::acp_client::transcript_filter::{is_transcript_event, transcript_event_kind};
use crate::acp::acp_client::turns::TurnTracker;
use crate::acp::acp_client::update_events::{
    lifecycle_events, map_update_to_events, qualify_compaction_id, restored_wake_tool_event,
    AgentMessageDedup, CompactionFold, CompactionTracker,
};
use crate::acp::acp_client::watchdog::classify_watchdog_notification_signals;
use crate::acp::acp_client::{SessionState, WindowTimes};
use crate::acp::agent_profiles::AgentProfile;
use crate::acp::aoe_meta::{
    OverageStatus, Primitive, RateLimitStatus, RunState, TurnError, TurnErrorKind,
};
use crate::acp::background_agent::{spawn_tailer, TailerStart, TranscriptSource};
use crate::acp::establishment::{
    NativeEstablishmentReceipt, NativeRequestContext, NativeResourceAuthority,
    NativeResourceLocation, NativeResourceSelector, NativeWorkflowSelector,
};
use crate::acp::event_sender::{EventMetadata, EventScope, EventSender, LegacyIdleQuota};
use crate::acp::protocol::AcpPromptObservation;
use crate::acp::state::{
    BackgroundTaskLaunch, Event, MonitorTask, NativeEventOrigin, RateLimitInfo, SubagentRecord,
    TurnIdentity,
};
use crate::acp::task_transcript::{spawn_task_tailer, ActiveTasks};
use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    ContentBlock, PromptResponse, SessionId, SessionNotification, SessionUpdate, StopReason,
    ToolCallStatus,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info};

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

fn unseen_task_end(task_id: &str) -> Event {
    Event::BackgroundTaskFinished {
        task_id: task_id.to_owned(),
        status: None,
        exit_code: None,
        ended_at: None,
    }
}

pub(super) fn now_ms() -> i64 {
    crate::time::Timestamp::now().as_millis()
}

#[derive(Default)]
pub(super) struct NativeIdleSignals {
    origin: Option<NativeEventOrigin>,
    pub(super) scope: Option<Arc<NativeRequestContext>>,
    pub(super) text: AgentTurnText,
    pub(super) rate_limit: CapturedWindows,
}

/// How long a rejected window with no reset, reported between turns, waits for one.
const UNOWNED_WINDOW_MS: i64 = 60_000;

/// Windows whose receipt time is remembered, as their names are agent text.
const MAX_WINDOW_TIMES: usize = 64;

pub(in crate::acp::acp_client) struct Shared {
    pub(super) event_tx: EventSender,
    pub(super) state: Arc<SessionState>,
    pub(super) connection_state: Arc<super::ConnectionState>,
    pub(super) control: Option<Arc<DaemonControlClient>>,
    pending_responders: crate::acp::acp_client::pending::PendingResponders,
    /// Admits only the lifecycle-selected native session; everything the
    /// agent sends for another id is refused or buffered here (#3937).
    pub(super) ingress: Arc<SessionIngress>,
    pub(super) session_label: String,
    pub(super) profile: &'static AgentProfile,
    /// Set while a `session/load` replays history the event store already holds;
    /// until the first prompt for a profile that `replays_after_load`.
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
    /// While set, the per-prompt watchdog owns idle detection.
    pub(super) prompt_in_flight: Arc<AtomicBool>,
    pub(super) local_prompt_settled: tokio::sync::Notify,
    /// Bumped before each prompt so stale lifecycle envelopes are discarded.
    pub(super) prompt_epoch: AtomicU64,
    lifecycle_tx: mpsc::Sender<LifecycleEnvelope>,
    pub(super) between_prompt: BetweenPromptTracker,
    pub(super) native_idle: std::sync::Mutex<NativeIdleSignals>,
    pub(super) background_jobs: BackgroundJobs,
    pub(super) turns: Arc<TurnTracker>,
    /// SDK quota windows, cleared at each prompt. Native captures belong to
    /// their admitted original and Written window in ingress.
    pub(super) rate_limit_rejections: Arc<CapturedWindows>,
    unowned_windows: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    window_set_at: Arc<std::sync::Mutex<HashMap<String, WindowTimes>>>,
    turn_started_ms: AtomicI64,
    turns_opened: AtomicU64,
    pub(super) cancel_deadline: Arc<std::sync::Mutex<Option<crate::acp::acp_client::CancelGrace>>>,
    pub(super) turn_error: std::sync::Mutex<Option<TurnError>>,
    proxy_sign_in: std::sync::Mutex<Option<(u64, crate::acp::state::NativeEventOrigin)>>,
    #[cfg(any(test, debug_assertions))]
    pub(super) cancel_send_gate: Arc<tokio::sync::RwLock<()>>,
    /// Scoped to one turn; see `AgentMessageDedup` (#2281).
    pub(super) agent_msg_dedup: std::sync::Mutex<AgentMessageDedup>,
    pub(super) agent_turn_text: std::sync::Mutex<AgentTurnText>,
    /// Native runtime uses only current-qualified updates; original history folds separately.
    compaction: std::sync::Mutex<CompactionTracker>,
    pub(super) tool_context_cache: ToolContextCache,
    /// Card headers for calls whose envelope carries none.
    pub(super) tool_presentations: Arc<crate::acp::agent_profiles::ToolPresentations>,
    /// Merged snapshot per subagent session; see `subagents.rs`.
    pub(super) pre_assignment: Arc<super::super::pre_assignment::PreAssignment>,
    pub(super) carried_prompts: super::super::pre_assignment::CarriedPrompts,
    pub(super) subagents: std::sync::Mutex<HashMap<String, SubagentRecord>>,
    /// Children the load replayed, in order, merged into `subagents` and
    /// published once when the load replies.
    pub(super) replayed_children: std::sync::Mutex<Vec<String>>,
    /// Children of the adapter a load replaced; each keeps its logged row until
    /// it works again. Empty on a reattach, whose children are still live.
    pub(super) logged_subagents: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Background children whose card waits for their final answer; see
    /// `subagents.rs`.
    pub(super) background_reports: std::sync::Mutex<HashMap<String, BackgroundReport>>,
    /// Epoch-ms of the last validated child traffic.
    pub(super) subagent_activity_at: AtomicI64,
    /// Each child's last validated traffic, including prompt-specific activity.
    pub(super) subagent_seen: std::sync::Mutex<HashMap<String, super::subagents::ChildActivity>>,
    bg_transcript_source: TranscriptSource,
    pub(super) bg_tasks: Arc<ActiveTasks>,
    pub(super) aoe: AoeIngress,
    claude_home: Option<std::path::PathBuf>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Readers must release strong senders before the SDK drain can join.
        self.bg_tasks.clear();
        self.between_prompt.bg_agents.clear();
    }
}

impl Shared {
    #[allow(
        clippy::too_many_arguments,
        reason = "The shared connection binds per-connection channels to existing session state"
    )]
    pub(super) fn new(
        event_tx: EventSender,
        session_label: String,
        profile: &'static AgentProfile,
        lifecycle_tx: mpsc::Sender<LifecycleEnvelope>,
        state: Arc<SessionState>,
        prompt_in_flight: Arc<AtomicBool>,
        sandbox: Option<&SessionSandbox>,
        ingress: Arc<SessionIngress>,
        claude_home: Option<std::path::PathBuf>,
        connection_state: Arc<super::ConnectionState>,
        control: Option<Arc<DaemonControlClient>>,
        pending_responders: crate::acp::acp_client::pending::PendingResponders,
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
            connection_state,
            control,
            pending_responders,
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
            prompt_in_flight,
            local_prompt_settled: tokio::sync::Notify::new(),
            prompt_epoch: AtomicU64::new(0),
            lifecycle_tx,
            between_prompt: BetweenPromptTracker::default(),
            native_idle: Default::default(),
            background_jobs: Default::default(),
            rate_limit_rejections: state.rate_limit_rejections.clone(),
            unowned_windows: state.unowned_windows.clone(),
            window_set_at: state.window_set_at.clone(),
            turn_started_ms: AtomicI64::new(0),
            turns_opened: AtomicU64::new(0),
            cancel_deadline: state.cancel_deadline.clone(),
            turn_error: Default::default(),
            proxy_sign_in: Default::default(),
            #[cfg(any(test, debug_assertions))]
            cancel_send_gate: state.cancel_send_gate.clone(),
            agent_msg_dedup: Default::default(),
            agent_turn_text: Default::default(),
            compaction: Default::default(),
            tool_context_cache: Arc::new(std::sync::Mutex::new(ToolCallContextCache::default())),
            tool_presentations: state
                .tool_presentations
                .get()
                .cloned()
                .unwrap_or_else(|| Arc::new(profile.execution.tool_presentations.clone())),
            pre_assignment: Arc::new(super::super::pre_assignment::PreAssignment::new(true)),
            carried_prompts: Default::default(),
            subagents: Default::default(),
            replayed_children: Default::default(),
            logged_subagents: Default::default(),
            background_reports: Default::default(),
            subagent_activity_at: AtomicI64::new(0),
            subagent_seen: Default::default(),
            bg_transcript_source,
            bg_tasks: Arc::default(),
            aoe: AoeIngress::new(state.claims.clone()),
            claude_home,
            turns: state.turns.clone(),
            state,
        }
    }

    pub(super) fn native_compacting(&self) -> bool {
        self.compaction
            .lock()
            .expect("compaction tracker mutex poisoned")
            .is_active()
    }

    pub(super) fn begin_native_compaction_original(
        &self,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        attempt: crate::acp::establishment::AttemptId,
    ) {
        self.compaction
            .lock()
            .expect("compaction tracker mutex poisoned")
            .begin_original(owner, attempt);
    }

    pub(super) async fn emit(&self, event: Event) {
        self.observe_turn_text(&event);
        let constructor = self
            .control
            .as_ref()
            .and_then(|_| self.ingress.constructor_scope());
        self.emit_with_constructor(event, constructor).await;
    }

    pub(super) async fn emit_with_constructor(
        &self,
        mut event: Event,
        constructor: Option<Arc<crate::acp::establishment::NativeConstructorObservation>>,
    ) {
        let sender = match &constructor {
            Some(constructor) => self.event_tx.with_constructor(Arc::clone(constructor)),
            None => self.event_tx.historical(),
        };
        let Ok(permit) = sender.reserve().await else {
            return;
        };
        let current = constructor
            .as_deref()
            .map(|constructor| constructor.try_publication_guard())
            .transpose();
        let stale = current
            .as_ref()
            .is_err_and(|error| !error.is::<crate::process::worker_registry::RegistryBusy>());
        let permit = if stale { permit.historical() } else { permit };
        if let Event::AcpSessionAssigned {
            connection_ready, ..
        } = &mut event
        {
            let _admission = self
                .connection_state
                .admission
                .lock()
                .expect("connection admission lock");
            self.pre_assignment.mark_assigned();
            self.connection_state.established();
            *connection_ready &= self.connection_state.loss().is_none();
            if *connection_ready {
                self.connection_state.record_usable();
            }
            permit.send(event);
        } else {
            permit.send(event);
        }
    }

    /// Inferred idle/watchdog terminals recheck native admission after channel
    /// backpressure. Genuine correlated outcomes use `emit` instead.
    pub(super) async fn emit_while_available(
        &self,
        scope: Option<Arc<NativeRequestContext>>,
        events: impl IntoIterator<Item = Event>,
    ) -> bool {
        let turn = self.terminal_claim.current_turn();
        let failed = self.terminal_claim.failed();
        let native = self.control.is_some();
        let sender = match &scope {
            Some(scope) => self.event_tx.with_scoped_metadata(
                EventMetadata {
                    scope: EventScope::SessionCurrent,
                    native_origin: scope.origin(),
                    reported_session_id: scope
                        .receipt
                        .as_ref()
                        .and_then(|receipt| receipt.session_id())
                        .map(|sid| SessionId::from(sid.to_owned())),
                    prompt_observation: Some(AcpPromptObservation::NoWrittenPrompt),
                    ..EventMetadata::history()
                },
                Some(scope.clone()),
            ),
            None => self.event_tx.clone(),
        };
        for event in events {
            let publication = self.state.publication.lock().await;
            let Ok(permit) = sender.reserve().await else {
                return false;
            };
            let (confirmed, completion) = if native {
                let (confirmed, completion) = tokio::sync::oneshot::channel();
                (Some(confirmed), Some(completion))
            } else {
                (None, None)
            };
            let published = super::command_loop::current_effect_wait(
                scope.as_deref(),
                native,
                &self.connection_state,
                || {
                    self.connection_state
                        .admit(|| {
                            self.terminal_claim.publish_claimed(turn, failed, || {
                                permit.send_data(event, confirmed);
                            })
                        })
                        .ok()
                        == Some(true)
                },
            )
            .await;
            drop(publication);
            if !matches!(published, Ok(true)) {
                return false;
            }
            if let Some(completion) = completion {
                if !matches!(completion.await, Ok(true)) {
                    return false;
                }
            }
        }
        true
    }

    pub(super) async fn wait_local_prompt_settled(&self) {
        loop {
            let settled = self.local_prompt_settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if self.prompt_epoch.load(Ordering::Acquire) == 0
                || !self.prompt_in_flight.load(Ordering::Acquire)
            {
                return;
            }
            settled.await;
        }
    }

    fn direct_proxy_exited(&self) -> bool {
        self.control.is_none() && self.connection_state.sdk_is_closing() && self.aoe.is_proxied()
    }

    pub(super) fn unavailable_ready(
        &self,
        observation: super::AcpConnectionUnavailability,
    ) -> Result<(), super::AcpError> {
        if self.direct_proxy_exited() {
            // A proved proxy exit must never trigger raw fallback.
            if self.proxy_reported_sign_in() {
                Err(super::AcpError::AuthRequired(
                    "Authentication required".into(),
                ))
            } else {
                Ok(())
            }
        } else {
            Err(super::AcpError::ConnectionUnavailable(observation))
        }
    }

    pub(super) async fn publish_connection_unavailable(&self) {
        self.wait_local_prompt_settled().await;
        if self.connection_state.is_stopping() {
            return;
        }
        if let Some(observation) = self.connection_state.take_unreported_loss() {
            self.qualify_proxy_sign_in_on_loss();
            self.pending_responders.lock().await.clear();
            if observation.source != crate::acp::state::AcpConnectionSource::Control {
                self.terminal_claim.claim();
                self.adopted_turn_active.store(false, Ordering::Release);
                self.between_prompt.deactivate();
            }
            if self.direct_proxy_exited() {
                let event = if self.proxy_reported_sign_in() {
                    Event::AgentStartupError {
                        message: "Agent connection failed: Authentication required".into(),
                        cause: Some(crate::acp::state::StartupCause::AuthRequired),
                        scheduled_wake: false,
                        native_subject: None,
                    }
                } else {
                    Event::IntegrationLost {
                        reason: crate::acp::state::IntegrationLostReason::ProxyExited,
                    }
                };
                _ = self.event_tx.send(event).await;
            } else {
                _ = self
                    .event_tx
                    .send_control_plane_loss(Arc::clone(&self.connection_state), observation)
                    .await;
            }
        }
    }

    pub(super) fn qualify_proxy_sign_in_on_loss(&self) {
        if self
            .proxy_sign_in
            .lock()
            .unwrap()
            .take()
            .is_some_and(|(epoch, origin)| {
                self.prompt_epoch.load(Ordering::Acquire) == epoch
                    && Some(origin) == self.connection_state.observed_native_origin()
                    && !self.connection_state.is_stopping()
            })
        {
            self.connection_state.record_proxy_sign_in_on_loss();
        }
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) async fn wait_after_cancel_send(&self) {
        let gate = self.state.cancel_after_send.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            _ = entered.send(());
            _ = release.await;
        }
    }

    pub(super) async fn emit_lifecycle(
        &self,
        events: impl IntoIterator<Item = Event>,
        scope: Option<Arc<crate::acp::establishment::NativeRequestContext>>,
    ) {
        let (sender, task_sender) = if self.control.is_some() {
            let current = self.event_tx.with_context(scope);
            // Lease primitives do not own Claude's tracked resources, even
            // when their task ids match. The history reducer checks resource custody.
            let task = current.historical();
            (current, task)
        } else {
            (self.event_tx.clone(), self.event_tx.clone())
        };
        for event in events {
            let sender = if matches!(
                event,
                Event::BackgroundTaskStarted { .. } | Event::BackgroundTaskFinished { .. }
            ) {
                &task_sender
            } else {
                &sender
            };
            _ = sender.send(event).await;
        }
    }

    pub(super) async fn activate_session(
        &self,
        id: SessionId,
    ) -> Result<(), agent_client_protocol::Error> {
        if self.ingress.is_current_stable(&id) {
            return Ok(());
        }
        let _guard = self.ingress.fence.write().await;
        let changed = self
            .ingress
            .current()
            .as_ref()
            .is_some_and(|current| current != &id);
        let old_scope = if changed {
            self.ingress.captured_notification_scope()
        } else {
            None
        };
        let replay = self.ingress.finish(Some(id))?;
        if changed {
            {
                let _gate = self.aoe.lifecycle_gate.lock().await;
                self.forget_windows();
                self.between_prompt.reset_for_prompt(self.control.is_some());
                *self.native_idle.lock().unwrap() = Default::default();
                let events = self.aoe.session_reset();
                self.emit_lifecycle(events, old_scope).await;
            }
            self.settle_discarded().await;
        }
        self.apply_replay(replay).await;
        Ok(())
    }

    /// Replayed updates carry no local prompt. Private barriers retain their
    /// exact position without blocking SDK ingress on initial establishment.
    pub(super) async fn apply_replay(&self, replay: Vec<PendingIngress>) {
        for entry in replay {
            Box::pin(self.apply_ingress(entry)).await;
        }
    }

    /// Record traffic only after its dispatcher admits the source and replay fences.
    pub(super) fn record_child_activity(&self, child: &SessionId, epoch: Option<u64>) {
        let now = now_ms();
        let mut seen = self
            .subagent_seen
            .lock()
            .expect("subagent seen mutex poisoned");
        let activity = match seen.get_mut(child.0.as_ref()) {
            Some(activity) => activity,
            None => seen.entry(child.0.to_string()).or_default(),
        };
        activity.last = now;
        if let Some(epoch) = epoch {
            activity.prompt = Some((epoch, now));
        }
        self.subagent_activity_at.store(now, Ordering::Relaxed);
    }

    pub(super) async fn note_child_activity(
        &self,
        child: &SessionId,
        local_prompt_signals: bool,
        epoch: u64,
        received_ms: i64,
    ) {
        if self.control.is_some() {
            return;
        }
        self.record_child_activity(child, None);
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
        if self.control.is_some() {
            return;
        }
        let _publication = self.state.publication.lock().await;
        let adopted = self.adopted_turn_active.load(Ordering::Relaxed);
        if self.between_prompt.observe(
            Some(&LifecycleSignal::SubagentActivity),
            None,
            now_ms(),
            adopted,
            &self.terminal_claim,
        ) && !adopted
        {
            self.start_turn(received_ms).await;
        }
    }

    /// Terminal repair's `publish` for an agent-initiated turn this
    /// connection's idle tick has not ended. Declines while that tick can
    /// still park the turn on a kept rejected window. Once published, ends
    /// `owner` and its between-prompt tracking with no notification folded in
    /// between.
    ///
    /// Runs on the event writer, which must never wait, so every lock is only
    /// tried and a contended one declines until the next pass. Taken in the
    /// order publication, between-prompt state, Native idle signals, ingress
    /// state (released at once), turn text, rate-limit captures, live turn; `publish`
    /// then takes the Supervisor lifecycle and sequence slot. The captures and
    /// the live turn stay held through `publish`, so no rejection lands between
    /// the check and the terminal, and a stored terminal always ends its turn.
    pub(in crate::acp::acp_client) fn try_repair_turn(
        &self,
        owner: Option<TurnIdentity>,
        publish: impl FnOnce() -> bool,
    ) -> bool {
        let Ok(_publication) = self.state.publication.try_lock() else {
            return false;
        };
        let Some(tracking) = self.between_prompt.try_hold_for_repair() else {
            return false;
        };
        let native = self.control.is_some();
        let mut native_idle = if native {
            match self.native_idle.try_lock() {
                Ok(idle) => Some(idle),
                Err(_) => return false,
            }
        } else {
            None
        };
        // The turn's text, which the idle boundary would start over.
        let mut turn_text = if native {
            None
        } else {
            match self.agent_turn_text.try_lock() {
                Ok(text) => Some(text),
                Err(_) => return false,
            }
        };
        let Some(captures) = (match &native_idle {
            Some(idle) => idle.rate_limit.try_lock().ok(),
            None => self.rate_limit_rejections.try_lock().ok(),
        }) else {
            return false;
        };
        // The same gates as `between_prompt_idle_tick`, which parks on a kept
        // window once any lease besides wakeups ends.
        let tick_can_park = tracking.active()
            && match &native_idle {
                Some(idle) => {
                    let Some(autonomous) = self.ingress.try_autonomous_negotiated() else {
                        return false;
                    };
                    !autonomous
                        && idle.scope.is_some()
                        && !self.prompt_in_flight.load(Ordering::Acquire)
                        && !self.adopted_turn_active.load(Ordering::Acquire)
                }
                None => true,
            };
        if tick_can_park
            && latest_future_reset(captures.iter(), crate::time::Timestamp::now()).is_some()
        {
            return false;
        }
        let Some(live_turn) = self.turns.try_hold() else {
            return false;
        };
        if !publish() {
            return false;
        }
        drop(captures);
        if owner.is_some_and(|owner| live_turn.end(owner)) {
            // As the idle boundary does, without touching Native open tools.
            tracking.reset(native);
            match (&mut native_idle, &mut turn_text) {
                (Some(idle), _) => idle.text = AgentTurnText::default(),
                (None, Some(text)) => **text = AgentTurnText::default(),
                (None, None) => {}
            }
        }
        true
    }

    /// A proxy's rejected window in the current unprompted Native turn is the
    /// idle watchdog's to park on, as unclaimed usage metadata is there.
    fn capture_idle_proxy_window(
        &self,
        update: &IngressUpdate,
        report: &crate::acp::aoe_meta::RateLimit,
        received_ms: i64,
    ) {
        let Some(origin) = update.evidence.physical_source.map(|source| source.witness) else {
            return;
        };
        if update.evidence.prompt_observation != Some(AcpPromptObservation::NoWrittenPrompt)
            || update.original_source != Some(origin)
            || self.prompt_in_flight.load(Ordering::Acquire)
            || self.ingress.autonomous_negotiated()
        {
            return;
        }
        let idle = self.native_idle.lock().unwrap();
        if idle.origin == Some(origin) {
            record_primitive_rate_limit(&idle.rate_limit, report, received_ms / 1000);
        }
    }

    pub(super) fn observe_turn_text(&self, event: &Event) {
        self.agent_turn_text
            .lock()
            .expect("agent turn text mutex poisoned")
            .observe(event);
    }

    /// A claimed terminal must reach the drain even if SDK teardown cancels its caller.
    /// `turn` is the terminal epoch, read before a newer turn could begin.
    pub(super) async fn publish_terminal(
        self: &Arc<Self>,
        turn: u64,
        original: (EventSender, Option<NativeRequestContext>),
        stop_scope: Option<NativeRequestContext>,
        reason: String,
        preceding: Vec<Event>,
        result_observed: bool,
    ) -> bool {
        let shared = Arc::clone(self);
        let publication = tokio::spawn(async move {
            use super::command_loop::{publish_scoped, publish_submitted_stop, scoped_sender};
            let _publication = shared.state.publication.lock().await;
            if shared.terminal_claim.claimed_turn() != Some(turn) {
                return false;
            }
            let native = shared.control.is_some();
            let (sender, scope) = original;
            for event in preceding {
                shared.observe_turn_text(&event);
                if !publish_scoped(&shared, native, &scope, &sender, event, !result_observed).await
                {
                    return false;
                }
            }
            let window_id = scope.as_ref().and_then(|scope| {
                shared
                    .connection_state
                    .native_prompt_window
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|window| {
                        scope.correlation() == Some(window.correlation)
                            && scope.origin() == Some(window.origin)
                    })
                    .and_then(|window| window.id)
            });
            let (mut sender, scope) = if stop_scope.is_some() {
                (scoped_sender(&shared, native, &stop_scope), stop_scope)
            } else {
                (sender, scope)
            };
            if let Some(window_id) = window_id {
                sender.set_native_stop_window(window_id);
            }
            let event = Event::Stopped {
                reason,
                initiator: None,
            };
            shared.observe_turn_text(&event);
            let published = match scope.as_ref() {
                Some(context) if context.is_submitted_stop_terminal() => {
                    publish_submitted_stop(&shared, context, &sender, event).await
                }
                _ => {
                    publish_scoped(&shared, native, &scope, &sender, event, !result_observed).await
                }
            };
            if !published {
                return false;
            }
            #[cfg(any(test, debug_assertions))]
            {
                let gate = shared.state.terminal_before_clear.lock().unwrap().take();
                if let Some((entered, release)) = gate {
                    _ = entered.send(());
                    release
                        .await
                        .expect("release original terminal publication cleanup");
                }
            }
            shared.terminal_claim.with_current_epoch(turn, || {
                *shared.cancel_deadline.lock().unwrap() = None;
                shared.prompt_in_flight.store(false, Ordering::Release);
                shared.local_prompt_settled.notify_waiters();
            });
            true
        });
        #[cfg(any(test, debug_assertions))]
        let _settle = self.state.terminal_settle_gate.read().await;
        publication.await.expect("terminal publisher completes")
    }

    pub(super) async fn handle_ingress_marker(
        &self,
        marker: PendingIngress,
    ) -> agent_client_protocol::Result<()> {
        if matches!(&marker, PendingIngress::NativeLost) {
            self.connection_state.mark_ordered_loss();
            if let Some(control) = self.control.as_ref() {
                control.deliver_native_lost();
            }
        }
        if matches!(&marker, PendingIngress::Replayed(_)) {
            if let Some(marker) = self.ingress.marker(marker)? {
                let _guard = self.ingress.fence.write().await;
                if let Some(marker) = self.ingress.marker(marker)? {
                    self.apply_ingress(marker).await;
                }
            }
            return Ok(());
        }
        if let Some(marker) = self.ingress.marker(marker)? {
            if matches!(&marker, PendingIngress::NativeLost) {
                self.connection_state.wait_completed_outcomes().await;
            }
            let _guard = self.ingress.fence.read().await;
            if let Some(marker) = self.ingress.marker(marker)? {
                self.apply_ingress(marker).await;
            }
        }
        Ok(())
    }

    async fn apply_ingress(&self, entry: PendingIngress) {
        match entry {
            PendingIngress::AdapterFramesShed(count) => {
                self.ingress.skip_adapter_frames(count);
                self.settle_discarded().await;
            }
            PendingIngress::Autonomous { first, second } => {
                for notification in [Some(first), second].into_iter().flatten() {
                    let sender = self
                        .event_tx
                        .with_autonomous(notification.metadata, notification.constructor_scope);
                    _ = sender.send(notification.event).await;
                }
            }
            PendingIngress::Update(notification) => {
                self.handle_notification(*notification, false).await
            }
            PendingIngress::Auth(auth) => {
                let mut metadata = EventMetadata::history();
                metadata.native_origin = auth.evidence.physical_source.map(|source| source.witness);
                if let Some(context) = &auth.current_scope {
                    metadata.scope = EventScope::SessionCurrent;
                    metadata.native_origin = context.origin();
                }
                let sender = self
                    .event_tx
                    .with_scoped_metadata(metadata, auth.current_scope);
                _ = sender
                    .send(Event::AuthStatusUpdated {
                        status: Some(auth.status),
                    })
                    .await;
            }
            PendingIngress::PromptCompleted(adopted) => {
                if let Some(control) = self.control.as_ref() {
                    let control = Arc::clone(control);
                    let events = self.event_tx.clone();
                    let in_flight = Arc::clone(&self.prompt_in_flight);
                    let state = Arc::clone(&self.state);
                    let ingress = Arc::clone(&self.ingress);
                    let identity = self.turns.current();
                    let published = tokio::spawn(async move {
                        let publication = if adopted.turn.is_some() {
                            Some(state.publication.clone().lock_owned().await)
                        } else {
                            None
                        };
                        let result = publish_adopted_completion(
                            *adopted,
                            &events,
                            &control,
                            &in_flight,
                            &state.terminal_claim,
                            |evidence| {
                                ingress.take_original_turn_signals(
                                    evidence,
                                    crate::time::Timestamp::now(),
                                )
                            },
                            publication,
                        )
                        .await;
                        if let AdoptedCompletionPublication::Settled(turn) = result {
                            state.terminal_claim.with_current_epoch(turn, || {
                                state.turns.end(identity);
                                *state.cancel_deadline.lock().unwrap() = None;
                            });
                        }
                        result
                    })
                    .await
                    .expect("terminal publisher completes");
                    if let AdoptedCompletionPublication::Settled(turn) = published {
                        self.terminal_claim.with_current_epoch(turn, || {
                            clear_captured_rejections(&self.rate_limit_rejections);
                            self.adopted_turn_active.store(false, Ordering::Release);
                            self.local_prompt_settled.notify_waiters();
                        });
                        self.between_prompt
                            .deactivate_unsuccessful_turn(&self.terminal_claim, turn);
                    }
                }
            }
            PendingIngress::NativeLost => self.publish_connection_unavailable().await,
            PendingIngress::Replayed(marker) => {
                self.aoe.set_loading_history(false);
                if !self.profile.replays_after_load {
                    self.end_history_replay();
                }
                if let Some(control) = &self.control {
                    control.mark_session_replayed(marker);
                }
            }
        }
    }

    pub(super) async fn finish_unavailable_ingress(&self) {
        let _guard = self.ingress.fence.write().await;
        if let Ok(replay) = self.ingress.finish(self.ingress.current()) {
            self.apply_replay(replay).await;
        }
    }

    /// Re-tail sub-agents a previous daemon launched and left unresolved.
    pub(super) async fn resume_background_tailing(
        &self,
        launches: Vec<crate::acp::event_store::UnresolvedBackgroundAgentLaunch>,
        receipt: Option<Arc<NativeEstablishmentReceipt>>,
    ) {
        let Some(receipt) = receipt.as_deref() else {
            return;
        };
        for launch in launches {
            let Some(witness) = launch.witness else {
                continue;
            };
            let authority = match NativeResourceAuthority::adopt(witness, receipt) {
                Ok(authority) => authority,
                Err(error) => {
                    tracing::warn!(target: "acp.resource", agent = %launch.agent_id, %error,
                        "retained tracking allocation was not adopted");
                    continue;
                }
            };
            let NativeResourceSelector::Agent { source, .. } = authority.selector() else {
                continue;
            };
            let Some(source) = TranscriptSource::from_location(source) else {
                tracing::warn!(target: "acp.resource", agent = %launch.agent_id,
                    "retained transcript runtime is unsupported");
                continue;
            };
            spawn_tailer(
                (launch.agent_id, launch.output_file),
                source,
                self.event_tx.clone(),
                Arc::clone(&self.between_prompt.bg_agents),
                TailerStart::Resumed,
                authority,
                None,
            )
            .await;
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
        if self.control.is_some() {
            return;
        }
        self.agent_msg_dedup
            .lock()
            .expect("agent message dedup mutex poisoned")
            .reset();
    }

    pub(super) async fn handle_notification(
        &self,
        update: IngressUpdate,
        local_prompt_signals: bool,
    ) {
        let (update, local_prompt_signals) = if self.control.is_some() {
            let Some(update) = self
                .prepare_native_notification(update, local_prompt_signals)
                .await
            else {
                return;
            };
            if !self.aoe.handles(Primitive::RateLimit)
                && !self.ingress.capture_original_rate_limit(&update)
            {
                return;
            }
            let local_prompt_signals =
                local_prompt_signals && update.evidence.physical_source.is_some();
            (update, local_prompt_signals)
        } else {
            (update, local_prompt_signals)
        };
        self.ingest_notification(update, local_prompt_signals).await;
    }

    async fn prepare_native_notification(
        &self,
        mut update: IngressUpdate,
        live: bool,
    ) -> Option<IngressUpdate> {
        // Child traffic is never interpreted by the root contract or ordering gate.
        update.child_route = update.child_route.take().filter(|(_, route)| {
            route.source == update.original_source
                && route.source
                    == update
                        .evidence
                        .physical_source
                        .map(|physical| physical.witness)
                && route
                    .provenance
                    .as_ref()
                    .is_some_and(|proof| Some(proof.origin) == update.original_source)
        });
        if let Some(route) = &update.child_route {
            let activity_epoch = if live && !update.suppress_replay {
                let window_id = if update.notification.session_id == route.1.parent {
                    match update.evidence.prompt_observation {
                        Some(AcpPromptObservation::Written { window_id }) => Some(window_id),
                        _ => None,
                    }
                } else {
                    update.evidence.child_prompt_window_id
                };
                window_id.and_then(|id| {
                    self.connection_state
                        .native_prompt_window
                        .lock()
                        .unwrap()
                        .as_ref()
                        .filter(|local| {
                            local.id == Some(id) && Some(local.origin) == route.1.source
                        })
                        .map(|local| local.epoch)
                })
            } else {
                None
            };
            if !update.suppress_replay {
                if activity_epoch.is_some() {
                    self.record_child_activity(&route.0, activity_epoch);
                } else if let Some(context) = update
                    .current_scope
                    .clone()
                    .or_else(|| self.ingress.captured_notification_scope())
                    .filter(|context| context.origin() == route.1.source)
                {
                    if let Ok(_guard) = context.try_effect_guard() {
                        self.record_child_activity(&route.0, None);
                    }
                }
            }
            if let Some(epoch) = activity_epoch {
                forward_lifecycle_signals(
                    true,
                    &self.lifecycle_tx,
                    epoch,
                    Some(LifecycleSignal::SubagentActivity),
                    None,
                    &self.session_label,
                )
                .await;
            }
            let mut metadata = EventMetadata::history();
            metadata.native_origin = update.evidence.physical_source.map(|source| source.witness);
            metadata.reported_session_id = Some(update.notification.session_id.clone());
            metadata.prompt_observation = update.evidence.prompt_observation;
            metadata.child_provenance = route.1.provenance.clone();
            let sender = match update.current_scope.as_ref() {
                Some(context) => {
                    metadata.scope = EventScope::SessionCurrent;
                    self.event_tx
                        .with_scoped_metadata(metadata, Some(Arc::clone(context)))
                }
                None => self.event_tx.with_metadata(metadata),
            };
            match update.notification.update {
                SessionUpdate::SubagentUpdate(child) => {
                    self.ingress
                        .mark_delivered(&update.notification.session_id, &child);
                    if update.suppress_replay {
                        self.merge_replayed_subagent(route, update.notification.session_id, child);
                        return None;
                    }
                    self.handle_subagent_update(
                        &sender,
                        route,
                        update.notification.session_id,
                        child,
                    )
                    .await;
                    return None;
                }
                SessionUpdate::SessionMessage(message) => {
                    self.handle_session_message(
                        &sender,
                        route,
                        update.notification.session_id,
                        message,
                    )
                    .await;
                    return None;
                }
                SessionUpdate::SessionMessageChunk(_) => return None,
                child if route.0 == update.notification.session_id => {
                    self.handle_child_notification(
                        &sender,
                        route,
                        update.notification.session_id,
                        child,
                    )
                    .await;
                    return None;
                }
                other => update.notification.update = other,
            }
        } else if matches!(
            update.notification.update,
            SessionUpdate::SubagentUpdate(_)
                | SessionUpdate::SessionMessage(_)
                | SessionUpdate::SessionMessageChunk(_)
        ) {
            return None;
        }
        Some(update)
    }

    async fn handle_native_notification(
        &self,
        update: IngressUpdate,
        live_current: bool,
        replayed_history: bool,
        renewal: bool,
    ) {
        let IngressUpdate {
            mut notification,
            evidence,
            original_source,
            child_route,
            current_scope,
            metadata_scope,
            resource_start,
            history,
            suppress_replay,
        } = update;
        // A fork prefix freezes only its original custody before the result.
        // Certify its child identity now, without refreshing any Current scope.
        let history =
            history.filter(|history| history.accepts_session(notification.session_id.0.as_ref()));
        let mut metadata = EventMetadata::history();
        metadata.native_origin = evidence.physical_source.map(|source| source.witness);
        metadata.reported_session_id = Some(notification.session_id.clone());
        metadata.prompt_observation = evidence.prompt_observation;
        let root_update = child_route.is_none();
        metadata.child_provenance = child_route.and_then(|(_, route)| route.provenance);
        let historical = self.event_tx.with_metadata(metadata.clone());
        if let Some(history) = &history {
            if !suppress_replay
                && history
                    .dedup
                    .lock()
                    .expect("original message dedup")
                    .observe(&notification.update)
            {
                return;
            }
        }
        if !suppress_replay {
            qualify_compaction_id(&notification.session_id, &mut notification.update);
            let compaction_lifecycle = matches!(
                &notification.update,
                SessionUpdate::AgentMessageChunk(_) | SessionUpdate::CompactionUpdate(_)
            ) && matches!(
                classify_lifecycle_signal(&notification.update),
                Some(
                    LifecycleSignal::CompactionStarted
                        | LifecycleSignal::CompactionCompleted
                        | LifecycleSignal::CompactionFailed
                )
            );
            if let Some(context) = current_scope.as_ref().filter(|_| compaction_lifecycle) {
                let pending = self
                    .compaction
                    .lock()
                    .expect("compaction tracker mutex poisoned")
                    .observe_current(&mut notification.update, Arc::clone(context));
                #[cfg(any(test, debug_assertions))]
                if pending {
                    if let Some(entered) = self
                        .connection_state
                        .test_prompt_admission_busy
                        .lock()
                        .unwrap()
                        .take()
                    {
                        _ = entered.send(());
                    }
                }
                #[cfg(not(test))]
                let _ = pending;
                #[cfg(any(test, debug_assertions))]
                if let Some(folded) = crate::acp::acp_client::steer::COMPACTION_FOLD_OBSERVED
                    .lock()
                    .unwrap()
                    .remove(&(Arc::as_ptr(&self.connection_state) as usize))
                {
                    _ = folded.send(());
                }
            }
            let fold = history.as_ref().map(|history| {
                history
                    .compaction
                    .lock()
                    .expect("original compaction")
                    .observe(&mut notification.update)
            });
            match fold {
                Some(CompactionFold::Skip) => return,
                Some(CompactionFold::Patch(event)) => {
                    _ = historical.send(*event).await;
                    return;
                }
                _ => {}
            }
        }
        if !suppress_replay && history.is_some() {
            let tool_activity = match &notification.update {
                SessionUpdate::ToolCall(tool) => Some((
                    tool.tool_call_id.0.as_ref(),
                    !matches!(
                        tool.status,
                        ToolCallStatus::Completed | ToolCallStatus::Failed
                    ),
                )),
                SessionUpdate::ToolCallUpdate(tool) => tool.fields.status.map(|status| {
                    (
                        tool.tool_call_id.0.as_ref(),
                        !matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed),
                    )
                }),
                _ => None,
            };
            if let Some((id, in_flight)) = tool_activity {
                _ = super::command_loop::current_effect_wait(
                    current_scope.as_deref(),
                    true,
                    &self.connection_state,
                    || self.between_prompt.record_native_tool(id, in_flight),
                )
                .await;
            }
        }
        let session_metadata = matches!(
            &notification.update,
            SessionUpdate::CurrentModeUpdate(_)
                | SessionUpdate::UsageUpdate(_)
                | SessionUpdate::AvailableCommandsUpdate(_)
                | SessionUpdate::ConfigOptionUpdate(_)
        );
        let idle_origin = evidence
            .physical_source
            .map(|source| source.witness)
            .filter(|origin| {
                !replayed_history
                    && !renewal
                    && root_update
                    && !self.ingress.autonomous_negotiated()
                    && evidence.prompt_observation == Some(AcpPromptObservation::NoWrittenPrompt)
                    && !self.prompt_in_flight.load(Ordering::Acquire)
                    && original_source == Some(*origin)
                    && history.is_some()
            });
        let historical = if let Some(origin) = idle_origin {
            let eligible = self
                .observe_native_idle(
                    origin,
                    current_scope.as_ref().filter(|_| live_current),
                    &notification.update,
                )
                .await;
            if eligible
                && self.profile.native_config_agent == Some("claude")
                && !self.aoe.handles(Primitive::RateLimit)
                && metadata.child_provenance.is_none()
                && matches!(
                    notification.update,
                    SessionUpdate::AgentMessageChunk(_) | SessionUpdate::UsageUpdate(_)
                )
            {
                metadata.legacy_idle_quota = Some(LegacyIdleQuota::ObservedOutput);
                self.event_tx.with_metadata(metadata.clone())
            } else {
                historical
            }
        } else {
            historical
        };
        let compaction_sender =
            current_scope
                .as_ref()
                .filter(|_| !suppress_replay)
                .map(|context| {
                    let mut metadata = metadata.clone();
                    metadata.scope = EventScope::SessionCurrent;
                    metadata.native_origin = context.origin();
                    self.event_tx
                        .with_scoped_metadata(metadata, Some(Arc::clone(context)))
                });
        let sender = if matches!(notification.update, SessionUpdate::UserMessageChunk(_)) {
            historical
        } else if let (true, Some(context)) = (session_metadata, current_scope.as_ref()) {
            metadata.scope = EventScope::SessionCurrent;
            metadata.native_origin = context.origin();
            self.event_tx
                .with_scoped_metadata(metadata, Some(Arc::clone(context)))
        } else if let Some(context) = metadata_scope {
            self.event_tx.with_constructor(context)
        } else {
            historical
        };
        let handled = self.aoe.handled();
        let restored_title = history.as_ref().and_then(|history| {
            restore_wake_tool_title(&history.tool_context, &notification.update)
        });
        // Only an authenticated root update from this locally written turn
        // may drive the watchdog. Retained replay and foreign windows cannot.
        if !replayed_history && root_update {
            if let (Some(_), Some(AcpPromptObservation::Written { window_id })) =
                (&history, evidence.prompt_observation)
            {
                let epoch = self
                    .connection_state
                    .native_prompt_window
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|local| {
                        local.id == Some(window_id)
                            && original_source == Some(local.origin)
                            && evidence.physical_source.map(|source| source.witness)
                                == Some(local.origin)
                    })
                    .map(|local| local.epoch);
                if let Some(epoch) = epoch {
                    let (lifecycle, wakeup) = classify_watchdog_notification_signals(
                        &notification.update,
                        restored_title.as_deref(),
                        self.profile,
                        handled,
                        false,
                    );
                    forward_lifecycle_signals(
                        true,
                        &self.lifecycle_tx,
                        epoch,
                        lifecycle,
                        wakeup,
                        &self.session_label,
                    )
                    .await;
                }
            }
        }
        let restored = restored_title.as_deref().and_then(|title| {
            restored_wake_tool_event(self.profile, handled, &notification.update, title)
        });
        let native_session = notification.session_id;
        let mut tool_input = history
            .as_ref()
            .and_then(|_| capture_tool_context_input(&notification.update));
        // A local prompt's live/late echoes are already journaled. Independent
        // Native user text is retained by this historical sender, never admitted input.
        if matches!(notification.update, SessionUpdate::UserMessageChunk(_))
            && !(history.is_some() && self.seed_user_replay.load(Ordering::Relaxed))
            && (self.prompt_in_flight.load(Ordering::Acquire)
                || self.is_late_echo(&notification.update))
        {
            return;
        }
        let presentation = history.as_ref().and_then(|history| {
            restore_presentation(
                &history.tool_context,
                &self.tool_presentations,
                &notification.update,
            )
        });
        let mut mapped = map_update_to_events(
            notification.update,
            self.profile,
            handled,
            &self.tool_presentations,
        );
        apply_restored_presentation(&mut mapped, presentation);
        let events = restored.into_iter().chain(mapped);
        // Late callback bookkeeping remains history, not a new main turn.
        let failed_main_turn =
            !self.prompt_in_flight.load(Ordering::Acquire) && self.terminal_claim.failed();
        for mut event in events {
            if failed_main_turn && matches!(event, Event::ThinkingStarted) {
                continue;
            }
            if self.seed_user_replay.load(Ordering::Relaxed) {
                if let Event::UserPromptSent { origin, .. } = &mut event {
                    *origin = crate::daemon::PromptOrigin::History;
                }
            }
            if suppress_replay && is_transcript_event(&event) {
                continue;
            }
            if let Some(history) = &history {
                describe_background_task(&mut event, &history.tool_context);
            }
            let sender = if matches!(
                event,
                Event::ConversationCompactionStarted
                    | Event::ConversationCompacted
                    | Event::ConversationCompactionFailed
            ) {
                compaction_sender.as_ref().unwrap_or(&sender)
            } else {
                &sender
            };
            if let Some(start) = &resource_start {
                if let Event::BackgroundAgentLaunched {
                    agent_id,
                    tool_call_id,
                    output_file,
                    ..
                } = &event
                {
                    if !output_file.is_empty() && !self.profile.supports_subagents {
                        let source = match &self.bg_transcript_source {
                            TranscriptSource::Host => NativeResourceLocation::Host,
                            TranscriptSource::Container { runtime, container } => {
                                NativeResourceLocation::Container {
                                    runtime: runtime.to_string(),
                                    container: container.clone(),
                                }
                            }
                        };
                        if let Ok(authority) = NativeResourceAuthority::start(
                            Arc::clone(start),
                            NativeResourceSelector::Agent {
                                agent_id: agent_id.clone(),
                                tool_call_id: tool_call_id.clone(),
                                output_file: output_file.clone(),
                                source,
                            },
                        ) {
                            spawn_tailer(
                                (agent_id.clone(), output_file.clone()),
                                self.bg_transcript_source.clone(),
                                sender.clone(),
                                Arc::clone(&self.between_prompt.bg_agents),
                                TailerStart::Live,
                                authority,
                                Some(event),
                            )
                            .await;
                            continue;
                        }
                    }
                }
                if let (TranscriptSource::Host, Some(home), Some(launch)) = (
                    &self.bg_transcript_source,
                    &self.claude_home,
                    Self::task_launch(&event),
                ) {
                    let selector = NativeResourceSelector::Task {
                        task_id: launch.task_id.clone(),
                        tool_call_id: launch.tool_call_id.clone(),
                        session_id: native_session.0.to_string(),
                        claude_home: home.clone(),
                        workflow: launch
                            .workflow
                            .as_ref()
                            .map(|workflow| NativeWorkflowSelector {
                                run_id: workflow.run_id.clone(),
                                transcript_dir: workflow.transcript_dir.clone(),
                            }),
                    };
                    if let Ok(authority) =
                        NativeResourceAuthority::start(Arc::clone(start), selector)
                    {
                        spawn_task_tailer(
                            launch,
                            native_session.0.to_string(),
                            Some(home.clone()),
                            Arc::clone(&self.bg_tasks),
                            Arc::clone(&self.between_prompt.bg_agents),
                            sender.downgrade(),
                            TailerStart::Live,
                            Some(event),
                            authority,
                        )
                        .await;
                        continue;
                    }
                }
            }
            if let Event::BackgroundTaskStarted { task_id, .. } = &event {
                if !matches!(self.bg_transcript_source, TranscriptSource::Host) {
                    if !suppress_replay {
                        _ = sender.send(unseen_task_end(task_id)).await;
                    }
                    continue;
                }
            }
            if let Event::BackgroundTaskFinished { task_id, .. } = &event {
                let stopped = super::command_loop::current_effect_wait(
                    current_scope.as_deref(),
                    true,
                    &self.connection_state,
                    || self.bg_tasks.stop(task_id),
                )
                .await;
                if !matches!(stopped, Ok(false)) || suppress_replay {
                    continue;
                }
            }
            if let Some(history) = &history {
                update_tool_context_cache(&history.tool_context, &mut event, &mut tool_input);
            }
            if let Some(origin) = idle_origin {
                let mut idle = self.native_idle.lock().unwrap();
                if idle.origin == Some(origin) && !self.prompt_in_flight.load(Ordering::Acquire) {
                    idle.text.observe(&event);
                }
            }
            if sender.send(event).await.is_err() {
                break;
            }
        }
    }

    async fn observe_native_idle(
        &self,
        origin: NativeEventOrigin,
        scope: Option<&Arc<NativeRequestContext>>,
        update: &SessionUpdate,
    ) -> bool {
        let _publication = self.state.publication.lock().await;
        if self.prompt_in_flight.load(Ordering::Acquire)
            || self.adopted_turn_active.load(Ordering::Acquire)
            || self.connection_state.loss().is_some()
        {
            return false;
        }
        let Some(scope) = scope.filter(|scope| scope.origin() == Some(origin)) else {
            // Unstamped output may feed the separate legacy quota repair, but
            // cannot arm the idle watchdog or publish a current turn.
            return true;
        };
        let (lifecycle, wakeup) = classify_watchdog_notification_signals(
            update,
            None,
            self.profile,
            self.aoe.handled(),
            false,
        );
        let observation = super::command_loop::current_effect_wait(
            Some(scope),
            true,
            &self.connection_state,
            || {
                let mut idle = self.native_idle.lock().unwrap();
                if idle.origin != Some(origin) {
                    self.between_prompt.deactivate();
                    *idle = NativeIdleSignals {
                        origin: Some(origin),
                        ..Default::default()
                    };
                }
                idle.scope = Some(scope.clone());
                if !self.aoe.handles(Primitive::RateLimit) {
                    if let SessionUpdate::UsageUpdate(usage) = update {
                        record_rate_limit_report(&idle.rate_limit, &usage.meta);
                    }
                }
                if matches!(lifecycle, Some(LifecycleSignal::TerminalUsage))
                    && self.turns.current().is_none()
                {
                    return None;
                }
                self.between_prompt
                    .observe(
                        lifecycle.as_ref(),
                        wakeup.as_ref(),
                        now_ms(),
                        false,
                        &self.terminal_claim,
                    )
                    .then(|| self.begin_turn())
            },
        )
        .await;
        let Ok(started) = observation else {
            return false;
        };
        if let Some(identity) = started {
            let sender = self.event_tx.with_scoped_metadata(
                EventMetadata {
                    scope: EventScope::SessionCurrent,
                    native_origin: Some(origin),
                    reported_session_id: scope
                        .receipt
                        .as_ref()
                        .and_then(|receipt| receipt.session_id())
                        .map(|session| SessionId::from(session.to_owned())),
                    prompt_observation: Some(AcpPromptObservation::NoWrittenPrompt),
                    ..EventMetadata::history()
                },
                Some(Arc::clone(scope)),
            );
            _ = sender
                .send(Event::TurnStarted {
                    generation: identity.generation,
                    ordinal: identity.ordinal,
                })
                .await;
        }
        true
    }

    fn task_launch(event: &Event) -> Option<BackgroundTaskLaunch> {
        let (task_id, tool_call_id, workflow, monitor) = match event {
            Event::BackgroundTaskStarted {
                task_id,
                tool_call_id,
                workflow,
                ..
            } => (
                task_id.clone(),
                tool_call_id.clone(),
                workflow.clone(),
                None,
            ),
            Event::MonitorTaskStarted {
                task_id,
                tool_call_id,
                timeout_ms,
            } => (
                task_id.clone(),
                Some(tool_call_id.clone()),
                None,
                Some(MonitorTask {
                    timeout_ms: *timeout_ms,
                }),
            ),
            _ => return None,
        };
        Some(BackgroundTaskLaunch {
            task_id,
            tool_call_id,
            workflow,
            workflow_agents: Default::default(),
            monitor,
            witness: None,
        })
    }

    /// `local_prompt_signals` is false for a replayed update committed with
    /// the session: it belongs to no local prompt, so it must not reach the
    /// per-prompt watchdog.
    async fn ingest_notification(
        &self,
        mut notification: IngressUpdate,
        local_prompt_signals: bool,
    ) {
        // Native already froze this bit when the callback captured its original.
        if self.control.is_none() {
            notification.suppress_replay = self.suppress_history_replay.load(Ordering::Relaxed);
        }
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
            .ingest(notification, local_prompt_signals, epoch, now_ms());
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
            let scope = frame.notification.current_scope.clone();
            if self.control.is_some() {
                let envelope = frame
                    .lifecycle
                    .as_ref()
                    .map(|lifecycle| &lifecycle.envelope)
                    .or(frame.original_signals.as_ref());
                if let Some(envelope) = envelope.filter(|envelope| {
                    (envelope.rate_limit.is_some() && self.aoe.handles(Primitive::RateLimit))
                        || (envelope.turn_error.is_some() && self.aoe.handles(Primitive::TurnError))
                }) {
                    if !self.ingress.capture_original_proxy_signals(
                        &frame.notification,
                        envelope,
                        frame.received_ms,
                    ) {
                        continue;
                    }
                    if let Some(report) = envelope
                        .rate_limit
                        .as_ref()
                        .filter(|_| self.aoe.handles(Primitive::RateLimit))
                    {
                        self.capture_idle_proxy_window(
                            &frame.notification,
                            report,
                            frame.received_ms,
                        );
                    }
                    if let Some(error) = envelope
                        .turn_error
                        .as_ref()
                        .filter(|_| self.aoe.handles(Primitive::TurnError))
                    {
                        self.capture_proxy_sign_in(&frame, error);
                    }
                }
            } else if let Some(lifecycle) = &frame.lifecycle {
                if frame.epoch == self.prompt_epoch.load(Ordering::Relaxed)
                    && self
                        .ingress
                        .child_route(&frame.notification.notification.session_id)
                        .is_none()
                {
                    self.capture_limits(
                        &lifecycle.envelope,
                        &frame.notification.notification.meta,
                        Some(frame.turn),
                    );
                }
            }
            if frame.ephemeral {
                continue;
            }
            self.observe_background_jobs(&frame).await;
            let (ends, events): (Vec<_>, Vec<_>) = frame
                .lifecycle
                .iter()
                .flat_map(lifecycle_events)
                .partition(|event| matches!(event, Event::BackgroundTaskFinished { .. }));
            if !events.is_empty() {
                self.emit_lifecycle(events, scope.clone()).await;
            }
            // A lease-only frame updates resources but cannot start an idle turn.
            let renewal = frame.lifecycle.as_ref().is_some_and(|lifecycle| {
                let envelope = &lifecycle.envelope;
                envelope.background_task.as_ref().map(|task| task.state) == Some(RunState::Started)
                    || envelope.workflow_run.as_ref().map(|run| run.state)
                        == Some(RunState::Started)
            }) && matches!(
                &frame.notification.notification.update,
                SessionUpdate::ToolCallUpdate(update) if update.fields == Default::default()
            );
            if self.control.is_some() {
                self.handle_native_notification(
                    frame.notification,
                    frame.local_prompt_signals,
                    frame.replayed_history,
                    renewal,
                )
                .await;
            } else {
                self.handle_adapter_notification(
                    frame.notification.notification,
                    frame.local_prompt_signals,
                    frame.replayed_history,
                    frame.epoch,
                    frame.received_ms,
                    renewal,
                )
                .await;
            }
            if !ends.is_empty() {
                self.emit_lifecycle(ends, scope).await;
            }
        }
        if let Some((reason, finished)) = lost {
            tracing::warn!(
                target: "acp.protocol",
                session = %self.session_label,
                ?reason,
                "agent integration lost; ignoring further frames"
            );
            self.emit_lifecycle(
                finished
                    .into_iter()
                    .chain([Event::IntegrationLost { reason }]),
                self.ingress.captured_notification_scope(),
            )
            .await;
        }
    }

    /// An admitted job hint affects watchdog timing only, never turn or wake authority.
    async fn observe_background_jobs(&self, frame: &Delivered) {
        let update = &frame.notification;
        let notification = &update.notification;
        if !self.profile.reports_background_jobs
            || self.aoe.handled().contains(Primitive::BackgroundTask)
            || !frame.local_prompt_signals
            || frame.replayed_history
            || !matches!(
                notification.update,
                SessionUpdate::ToolCallUpdate(_) | SessionUpdate::UsageUpdate(_)
            )
            || update.child_route.is_some()
            || !self.ingress.is_current_stable(&notification.session_id)
        {
            return;
        }
        let observe = || {
            let age = u64::try_from(now_ms().saturating_sub(frame.received_ms)).unwrap_or(0);
            self.background_jobs
                .observe(&notification.update, Duration::from_millis(age));
        };
        if self.control.is_none() {
            observe();
            return;
        }
        let (Some(scope), Some(source)) = (
            update.current_scope.as_deref(),
            update.evidence.physical_source,
        ) else {
            return;
        };
        if update.original_source != Some(source.witness)
            || scope.origin() != Some(source.witness)
            || scope
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.session_id())
                != Some(notification.session_id.0.as_ref())
        {
            return;
        }
        _ = super::command_loop::current_effect_wait(
            Some(scope),
            true,
            &self.connection_state,
            || {
                // A Fresh result can activate ingress before the reset commits.
                if self.connection_state.ready() {
                    observe();
                }
            },
        )
        .await;
    }

    fn capture_proxy_sign_in(&self, frame: &Delivered, error: &TurnError) {
        let update = &frame.notification;
        if !self.aoe.is_proxied()
            || !frame.local_prompt_signals
            || frame.replayed_history
            || update.child_route.is_some()
            || frame.epoch != self.prompt_epoch.load(Ordering::Acquire)
        {
            return;
        }
        let Some(scope) = &update.current_scope else {
            return;
        };
        let Some(origin) = scope.origin() else {
            return;
        };
        if update.original_source != Some(origin) {
            return;
        }
        let matches_turn = match update.evidence.prompt_observation {
            Some(AcpPromptObservation::NoWrittenPrompt) => self.turns.current().is_none(),
            Some(AcpPromptObservation::Written { window_id }) => self
                .connection_state
                .native_prompt_window
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|window| {
                    window.id == Some(window_id)
                        && window.origin == origin
                        && window.epoch == frame.epoch
                }),
            _ => false,
        };
        if matches_turn {
            *self.proxy_sign_in.lock().unwrap() =
                (error.kind == TurnErrorKind::AuthRequired).then_some((frame.epoch, origin));
        }
    }

    async fn handle_adapter_notification(
        &self,
        mut notification: SessionNotification,
        local_prompt_signals: bool,
        replayed_history: bool,
        epoch: u64,
        received_ms: i64,
        renewal: bool,
    ) {
        // Subagent traffic never feeds the root session's dedup or compaction
        // state; it only proves the parent's turn is still live.
        let from_child = self
            .ingress
            .child_route(&notification.session_id)
            .map(|route| (notification.session_id.clone(), route));
        let suppressing = self.suppress_history_replay.load(Ordering::Relaxed);
        if let SessionUpdate::SubagentUpdate(update) = &notification.update {
            self.ingress
                .mark_delivered(&notification.session_id, update);
        }
        if suppressing
            && (from_child.is_some()
                || matches!(
                    notification.update,
                    SessionUpdate::SubagentUpdate(_)
                        | SessionUpdate::SessionMessage(_)
                        | SessionUpdate::SessionMessageChunk(_)
                ))
        {
            if let SessionUpdate::SubagentUpdate(update) = notification.update {
                if let Some(route) = self.ingress.child_route(&update.session_id) {
                    self.merge_replayed_subagent(
                        &(update.session_id.clone(), route),
                        notification.session_id,
                        update,
                    );
                }
            }
            return;
        }
        match notification.update {
            SessionUpdate::SubagentUpdate(update) => {
                let Some(route) = self
                    .ingress
                    .child_route(&update.session_id)
                    .map(|route| (update.session_id.clone(), route))
                else {
                    return;
                };
                if route.1.parent != notification.session_id {
                    return;
                }
                self.note_child_activity(&route.0, local_prompt_signals, epoch, received_ms)
                    .await;
                return self
                    .handle_subagent_update(&self.event_tx, &route, notification.session_id, update)
                    .await;
            }
            SessionUpdate::SessionMessage(message) => {
                let child = match (&message.sender_session_id, &message.recipient_session_id) {
                    (MaybeUndefined::Value(sender), MaybeUndefined::Value(recipient))
                        if sender == &notification.session_id =>
                    {
                        recipient
                    }
                    (MaybeUndefined::Value(sender), MaybeUndefined::Value(recipient))
                        if recipient == &notification.session_id =>
                    {
                        sender
                    }
                    _ => return,
                };
                let Some(route) = self
                    .ingress
                    .child_route(child)
                    .map(|route| (child.clone(), route))
                else {
                    return;
                };
                if route.1.parent != notification.session_id {
                    return;
                }
                self.note_child_activity(&route.0, local_prompt_signals, epoch, received_ms)
                    .await;
                return self
                    .handle_session_message(
                        &self.event_tx,
                        &route,
                        notification.session_id,
                        message,
                    )
                    .await;
            }
            SessionUpdate::SessionMessageChunk(_) if from_child.is_none() => return,
            update if from_child.is_some() => {
                self.note_child_activity(
                    &notification.session_id,
                    local_prompt_signals,
                    epoch,
                    received_ms,
                )
                .await;
                return self
                    .handle_child_notification(
                        &self.event_tx,
                        from_child.as_ref().expect("matched child route"),
                        notification.session_id,
                        update,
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
            suppressing || replayed_history,
        );
        if lifecycle.is_some() || wakeup.is_some() {
            self.first_event_after_attach.store(true, Ordering::Relaxed);
        }
        let publication = self.state.publication.lock().await;
        let prompt_active = self.prompt_in_flight.load(Ordering::Acquire);
        let failed_main_turn = !prompt_active && self.terminal_claim.failed();
        let adopted = self.adopted_turn_active.load(Ordering::Relaxed);
        if !prompt_active
            && !renewal
            && self.connection_state.loss().is_none()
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
        drop(publication);
        self.capture_rate_limit(&notification.update);
        let mut tool_input = capture_tool_context_input(&notification.update);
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
            local_prompt_signals
                && prompt_active
                && epoch != 0
                && self.connection_state.loss().is_none(),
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
            describe_background_task(&mut event, &self.tool_context_cache);
            if let Event::BackgroundTaskStarted { task_id, .. } = &event {
                if !matches!(self.bg_transcript_source, TranscriptSource::Host) {
                    if !suppressing {
                        _ = self.event_tx.send(unseen_task_end(task_id)).await;
                    }
                    continue;
                }
            }
            if let Event::BackgroundTaskFinished { task_id, .. } = &event {
                if self.bg_tasks.stop(task_id) || suppressing {
                    continue;
                }
            }
            update_tool_context_cache(&self.tool_context_cache, &mut event, &mut tool_input);
            if !suppressing {
                if !user_echo && matches!(event, Event::UserPromptSent { .. }) {
                    let _publication = self.state.publication.lock().await;
                    if self.connection_state.loss().is_none()
                        && self
                            .between_prompt
                            .begin_remote_after_failure(now_ms(), &self.terminal_claim)
                    {
                        self.start_turn(received_ms).await;
                    }
                }
                self.observe_turn_text(&event);
            }
            if self.event_tx.send(event).await.is_err() {
                break;
            }
        }
    }

    /// Retained selectors, not current configuration, choose the resumed source.
    pub(super) async fn resume_task_tailing(
        &self,
        tasks: Vec<BackgroundTaskLaunch>,
        receipt: Option<Arc<NativeEstablishmentReceipt>>,
    ) {
        let Some(receipt) = receipt.as_deref() else {
            return;
        };
        for task in tasks {
            let Some(witness) = task.witness.as_ref() else {
                continue;
            };
            let authority = match NativeResourceAuthority::adopt(Arc::clone(witness), receipt) {
                Ok(authority) => authority,
                Err(error) => {
                    tracing::warn!(target: "acp.resource", task = %task.task_id, %error,
                        "retained tracking allocation was not adopted");
                    continue;
                }
            };
            let NativeResourceSelector::Task {
                session_id,
                claude_home,
                ..
            } = authority.selector()
            else {
                continue;
            };
            let native_session = session_id.clone();
            let home = Some(claude_home.clone());
            spawn_task_tailer(
                task,
                native_session,
                home,
                Arc::clone(&self.bg_tasks),
                Arc::clone(&self.between_prompt.bg_agents),
                self.event_tx.downgrade(),
                TailerStart::Resumed,
                None,
                authority,
            )
            .await;
        }
    }

    /// `started_ms` is the receipt time for a turn opened by an adapter frame.
    pub(super) fn note_window_turn_start(&self, started_ms: i64) {
        self.turns_opened.fetch_add(1, Ordering::Relaxed);
        self.claim_unowned_windows(started_ms);
        if !self.adopted_turn_active.load(Ordering::Relaxed) {
            self.turn_started_ms.store(started_ms, Ordering::Relaxed);
        }
    }

    /// Records a new turn and publishes its start before the turn's first event.
    pub(super) async fn start_turn(&self, started_ms: i64) -> TurnIdentity {
        self.note_window_turn_start(started_ms);
        let identity = self.begin_turn();
        self.emit(Event::TurnStarted {
            generation: identity.generation,
            ordinal: identity.ordinal,
        })
        .await;
        identity
    }

    fn begin_turn(&self) -> TurnIdentity {
        let identity = self.turns.begin();
        // An adopted turn inherits the cancel grace its predecessor armed.
        if self.cancel_deadline.lock().unwrap().is_some() {
            self.turns.begin_cancel(None);
        }
        identity
    }

    fn capture_limits(
        &self,
        envelope: &crate::acp::aoe_meta::Envelope,
        meta: &Option<agent_client_protocol::v1::schema::Meta>,
        turn: Option<u64>,
    ) {
        if let Some(report) = &envelope.rate_limit {
            let retained = self.record_window(report, received_at(meta), now_ms(), turn);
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
        let rejected = report.status == RateLimitStatus::Rejected
            && report.overage != Some(OverageStatus::Allowed);
        let undated = rejected && report.resets_at.is_none();
        if undated
            && (turn.is_some_and(|turn| opened > turn || (opened == turn && !self.turn_open()))
                || received_ms.saturating_add(UNOWNED_WINDOW_MS)
                    < self.turn_started_ms.load(Ordering::Relaxed))
        {
            return false;
        }
        let window = report.window.clone().unwrap_or_default();
        let mut set_at = self
            .window_set_at
            .lock()
            .expect("window times mutex poisoned");
        if let Some(times) = set_at
            .get_mut(&window)
            .filter(|t| received_ms < t.latest_ms)
        {
            let Some(update) = primitive_rate_limit_update(report) else {
                return false;
            };
            let mut captures = self
                .rate_limit_rejections
                .lock()
                .expect("rate-limit capture mutex poisoned");
            return captures.get_mut(&window).is_some_and(|kept| {
                times.revise_reset(kept, received_ms, update.ok().map(|(_, reset)| reset))
            });
        }
        let mut unowned = self
            .unowned_windows
            .lock()
            .expect("unowned windows mutex poisoned");
        let retained =
            record_primitive_rate_limit(&self.rate_limit_rejections, report, received_ms / 1000);
        if !rejected || retained {
            set_at
                .entry(window.clone())
                .or_default()
                .record(received_ms, undated);
            if set_at.len() > MAX_WINDOW_TIMES {
                let oldest = set_at.iter().min_by_key(|(_, times)| times.latest_ms);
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
            if now_ms <= deadline {
                continue;
            }
            if captures.get(&window) == Some(&None) {
                captures.remove(&window);
                set_at.remove(&window);
            } else if let Some(times) = set_at.get_mut(&window) {
                // Only the dated report survives. A delayed recovery may now clear it.
                if let Some(at) = times.reset_report_ms {
                    times.latest_ms = at;
                }
            }
        }
    }

    /// For a new prompt or conversation, which no earlier report concerns.
    pub(super) fn forget_windows(&self) {
        let mut set_at = self
            .window_set_at
            .lock()
            .expect("window times mutex poisoned");
        let mut unowned = self
            .unowned_windows
            .lock()
            .expect("unowned windows mutex poisoned");
        clear_captured_rejections(&self.rate_limit_rejections);
        unowned.clear();
        set_at.clear();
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
                if cancelled || self.prompt_needs_auth(error) {
                    clear_captured_rejections(&self.rate_limit_rejections);
                    return None;
                }
                let limit = self.prompt_error_limit(error, crate::time::Timestamp::now());
                let sent = self
                    .turn_error
                    .lock()
                    .expect("turn error mutex poisoned")
                    .is_some();
                if limit.is_some() || sent || !self.aoe.handles(Primitive::RateLimit) {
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

    /// Whether no `turn_error` means none was sent, so core's own parsing stays off.
    fn turn_errors_claimed(&self) -> bool {
        self.aoe.handles(Primitive::TurnError)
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
    fn capture_rate_limit(&self, update: &SessionUpdate) {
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
        debug!(
            target: "acp.protocol",
            session = %self.session_label,
            observed = %raw,
            retained,
            "observed adapter rate-limit meta"
        );
    }
}

fn describe_background_task(event: &mut Event, cache: &ToolContextCache) {
    if let Event::BackgroundTaskStarted {
        tool_call_id: Some(call),
        description,
        workflow: None,
        ..
    } = event
    {
        if let Some(command) = shell_command(cache, call) {
            *description = Some(command);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::aoe_meta::Handled;
    use agent_client_protocol::v1::schema::{ContentChunk, TextContent};

    /// #8162: terminal repair leaves a turn to an idle tick that can still park
    /// it on a kept window, and otherwise closes the turn and its tracking.
    #[test]
    fn terminal_repair_yields_only_to_an_idle_tick_that_can_park() {
        let now = now_ms();
        let undated = || (String::from("five_hour"), None);
        let expired = || (String::from("five_hour"), Some(now / 1000 - 60));
        // A connection whose agent-initiated turn ended two minutes ago.
        let connection = |signal_at: Option<i64>, window: Option<(String, Option<i64>)>| {
            let (shared, events) = echo_shared(false);
            let owner = shared.turns.begin();
            if let Some(at) = signal_at {
                let usage = LifecycleSignal::TerminalUsage;
                assert!(shared.between_prompt.observe(
                    Some(&usage),
                    None,
                    at,
                    false,
                    &shared.terminal_claim
                ));
            }
            shared.rate_limit_rejections.lock().unwrap().extend(window);
            (shared, events, owner)
        };
        let old = Some(now - 120_000);

        for (case, signal_at, window, repairs) in [
            ("armed with an undated window", old, Some(undated()), false),
            ("armed with an expired window", old, Some(expired()), true),
            ("armed with no window", old, None, true),
            // A reattached connection has no armed watchdog to park the turn.
            (
                "reattached with an undated window",
                None,
                Some(undated()),
                true,
            ),
        ] {
            let (shared, _events, owner) = connection(signal_at, window);
            let mut published = false;
            let repaired = shared.try_repair_turn(Some(owner), || {
                published = true;
                true
            });
            assert_eq!((repaired, published), (repairs, repairs), "{case}");
            assert_eq!(shared.turns.current().is_none(), repairs, "{case}");
            if signal_at.is_some() {
                assert_eq!(shared.between_prompt.is_active(), !repairs, "{case}");
            }
        }

        // A newer turn keeps its tracking.
        let (shared, _events, stale) = connection(old, None);
        let newer = shared.turns.begin();
        assert!(shared.try_repair_turn(Some(stale), || true));
        assert_eq!(shared.turns.current(), Some(newer));
        assert!(shared.between_prompt.is_active());

        // A held lock declines at once instead of waiting, so the event writer
        // this runs on can never join a lock cycle.
        let (shared, _events, owner) = connection(old, None);
        {
            let _captures = shared.rate_limit_rejections.lock().unwrap();
            assert!(!shared.try_repair_turn(Some(owner), || unreachable!()));
        }
        {
            let _publication = shared.state.publication.try_lock().unwrap();
            assert!(!shared.try_repair_turn(Some(owner), || unreachable!()));
        }
        assert!(!shared.try_repair_turn(Some(owner), || false));
        assert_eq!(
            shared.turns.current(),
            Some(owner),
            "a failed publish ends nothing"
        );

        // The repaired turn's text starts over, so a lone limit sentence in
        // the next turn still parks it.
        shared.observe_turn_text(&Event::AgentMessageChunk {
            text: "Here is the summary you asked for.".into(),
            message_id: None,
        });
        assert!(shared.try_repair_turn(Some(owner), || true));
        shared.observe_turn_text(&Event::AgentMessageChunk {
            text: "You've hit your 5-hour limit · resets 10pm (America/New_York) · out of usage credits".into(),
            message_id: None,
        });
        assert!(shared
            .agent_turn_text
            .lock()
            .unwrap()
            .take_rate_limit()
            .is_some());
    }

    fn decoded(notification: SessionNotification) -> IngressUpdate {
        crate::acp::acp_client::session_identity::SessionIngressNotification::decode_update(
            serde_json::to_value(notification).unwrap(),
            false,
        )
        .unwrap()
        .0
    }

    fn echo_shared(
        prompt_in_flight: bool,
    ) -> (Shared, mpsc::Receiver<crate::acp::event_sender::SdkEvent>) {
        shared_for(&crate::acp::agent_profiles::CLAUDE, prompt_in_flight)
    }

    fn shared_for(
        profile: &'static AgentProfile,
        prompt_in_flight: bool,
    ) -> (Shared, mpsc::Receiver<crate::acp::event_sender::SdkEvent>) {
        let (event_tx, event_rx) = mpsc::channel(8);
        let (lifecycle_tx, _lifecycle_rx) = mpsc::channel(8);
        let shared = Shared::new(
            event_tx.into(),
            "s-echo".to_string(),
            profile,
            lifecycle_tx,
            Arc::new(SessionState::default()),
            Arc::new(AtomicBool::new(prompt_in_flight)),
            None,
            Arc::new(SessionIngress::new(Some(SessionId::from("native")))),
            None,
            Arc::default(),
            None,
            Arc::default(),
        );
        (shared, event_rx)
    }

    async fn user_chunk_events(
        shared: Shared,
        mut event_rx: mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
        local_prompt_signals: bool,
    ) -> Vec<Event> {
        let chunk = ContentChunk::new(ContentBlock::Text(TextContent::new("hello")));
        shared
            .ingest_notification(
                crate::acp::acp_client::session_identity::SessionIngressNotification::decode_update(
                    serde_json::to_value(SessionNotification::new("native", SessionUpdate::UserMessageChunk(chunk))).unwrap(),
                    false,
                ).unwrap().0,
                local_prompt_signals,
            )
            .await;
        drop(shared);
        let mut events = Vec::new();
        while let Some(event) = event_rx.recv().await {
            let crate::acp::event_sender::SdkEvent::Data(data) = event else {
                panic!("user echo produced a private SDK barrier");
            };
            events.push(Arc::try_unwrap(data.event).unwrap());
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
        event_rx: &mut mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
        store: &crate::acp::event_store::EventStore,
        updates: impl IntoIterator<Item = serde_json::Value>,
    ) -> Option<bool> {
        for update in updates {
            let update: SessionUpdate = serde_json::from_value(update).unwrap();
            shared
                .handle_notification(decoded(SessionNotification::new("native", update)), true)
                .await;
            while let Ok(event) = event_rx.try_recv() {
                let crate::acp::event_sender::SdkEvent::Data(data) = event else {
                    panic!("unexpected barrier")
                };
                let seq = store.highest_seq("s").unwrap() + 1;
                store.record("s", seq, &data.event, &data.metadata).unwrap();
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
            let update: SessionUpdate = serde_json::from_value(update).unwrap();
            shared.handle_notification(decoded(SessionNotification::new("native", update)), true)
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
            shared
                .handle_notification(decoded(SessionNotification::new("native", update)), true)
                .await;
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
                shared
                    .handle_notification(decoded(notification), true)
                    .await;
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
        shared
            .handle_notification(decoded(notification), true)
            .await;
        assert!(shared.between_prompt.is_active());
        assert!(shared
            .rate_limit_rejections
            .lock()
            .unwrap()
            .contains_key(""));
    }

    #[tokio::test]
    async fn a_delayed_recovery_cannot_revive_an_expired_undated_rejection() {
        use serde_json::json;
        let deadline = 20_000 + UNOWNED_WINDOW_MS;
        for (start, parks) in [(deadline, true), (deadline + 1, false)] {
            let (shared, _event_rx) = echo_shared(false);
            let record = |at, value| {
                let report = serde_json::from_value(value).unwrap();
                shared.record_window(&report, Some(at), start, None);
            };
            record(
                0,
                json!({"status": "rejected", "resets_at": "1970-01-01T00:01:00Z"}),
            );
            record(20_000, json!({"status": "rejected"}));
            shared.note_window_turn_start(start);
            record(10_000, json!({"status": "allowed"}));

            let ok = Ok(PromptResponse::new(StopReason::EndTurn));
            assert_eq!(shared.completion_rate_limit(&ok, false).is_some(), parks);
        }
    }

    /// Reports of one window applied out of order end as receipt order would.
    #[tokio::test]
    async fn an_older_report_applied_late_does_not_undo_a_newer_one() {
        use serde_json::json;
        const FAR: &str = "2100-01-01T00:00:00Z";
        let far = Some(Some(4_102_444_800));
        let dated = json!({"status": "rejected", "resets_at": FAR});
        let revised = json!({"status": "rejected", "resets_at": "2099-01-01T00:00:00Z"});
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
                vec![(&dated, 100_000), (&undated, 200_000), (&revised, 150_000)],
                Some(Some(4_070_908_800)),
            ),
            // Recovery clears the first reset before the undated rejection.
            (
                vec![(&dated, 100_000), (&undated, 200_000), (&allowed, 150_000)],
                Some(None),
            ),
            (
                vec![(&undated, 200_000), (&revised, 150_000), (&dated, 100_000)],
                Some(Some(4_070_908_800)),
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

    /// A clean prompt completion parks on a rejected window even without a reset.
    /// A cancelled prompt clears the same evidence without parking.
    #[tokio::test]
    async fn a_cancelled_turn_ending_normally_does_not_park_on_a_kept_window() {
        for reset in [None, Some(4_070_905_200)] {
            for cancelled in [false, true] {
                let (shared, _event_rx) = echo_shared(false);
                shared
                    .rate_limit_rejections
                    .lock()
                    .unwrap()
                    .insert("seven_day".into(), reset);
                let ok = Ok(PromptResponse::new(StopReason::EndTurn));
                let info = shared.completion_rate_limit(&ok, cancelled);
                assert_eq!(
                    info.as_ref().map(|limit| (
                        limit.kind.as_str(),
                        limit.resets_at.map(|at| at.as_unix_secs()),
                    )),
                    (!cancelled).then_some(("seven_day", reset)),
                );
                assert!(shared.rate_limit_rejections.lock().unwrap().is_empty());
            }
        }
    }

    /// An admitted ephemeral signal can end a live turn, but replay cannot.
    #[tokio::test]
    async fn only_live_ephemeral_turn_error_can_park() {
        for live in [false, true] {
            let (shared, mut events) = echo_shared(true);
            shared.aoe.begin_connection(
                true,
                Handled::from_iter([Primitive::Ephemeral, Primitive::TurnError]),
            );
            let update: SessionUpdate = serde_json::from_value(serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "not a chat message"},
                "_meta": {"aoe": {"v": 4, "key": "k", "ephemeral": true,
                    "turn_error": {"kind": "rate_limit"}}},
            }))
            .unwrap();
            shared
                .handle_notification(decoded(SessionNotification::new("native", update)), live)
                .await;
            let error = agent_client_protocol::Error::internal_error();
            assert_eq!(
                shared.completion_rate_limit(&Err(error), false).is_some(),
                live
            );
            assert!(matches!(
                events.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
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
        shared.connection_state.established();
        super::super::report_connection_error(&error, &shared, &Default::default()).await;
        assert!(matches!(
            event_rx.try_recv().unwrap(),
            crate::acp::event_sender::SdkEvent::Data(data)
                if matches!(
                    data.event.as_ref(),
                    Event::AgentStartupError {
                        cause: Some(crate::acp::state::StartupCause::AuthRequired),
                        ..
                    }
                )
        ));
    }

    #[tokio::test]
    async fn startup_auth_details_override_a_limit() {
        let (shared, _event_rx) = echo_shared(false);
        let mut error = agent_client_protocol::Error::internal_error();
        error.data = Some(serde_json::json!({
            "details": "Authentication required",
            "errorKind": "rate_limit",
        }));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let ready_tx = tokio::sync::Mutex::new(Some(ready_tx));
        super::super::report_connection_error(&error, &shared, &ready_tx).await;
        assert!(matches!(
            ready_rx.await,
            Ok(Err(crate::acp::acp_client::AcpError::AuthRequired(_)))
        ));
    }

    /// A direct proxy's typed sign-in report takes precedence over its SDK exit.
    #[tokio::test]
    async fn a_proxy_exit_after_a_sign_in_report_is_a_sign_in_error() {
        use crate::acp::event_sender::SdkEvent;
        use crate::acp::state::{AcpConnectionCause, AcpConnectionSource, StartupCause};

        for auth_required in [false, true] {
            let (shared, mut events) = echo_shared(false);
            shared
                .aoe
                .begin_connection(true, Handled::from_iter([Primitive::TurnError]));
            if auth_required {
                *shared.turn_error.lock().unwrap() = Some(TurnError {
                    kind: TurnErrorKind::AuthRequired,
                    message: None,
                });
            }
            shared
                .connection_state
                .sdk_closing
                .store(true, Ordering::Release);
            shared
                .connection_state
                .observe(AcpConnectionSource::Sdk, AcpConnectionCause::ProtocolEnded);
            shared.publish_connection_unavailable().await;
            let SdkEvent::Data(data) = events.try_recv().unwrap() else {
                panic!("direct proxy reports a user-facing event");
            };
            assert!(match data.event.as_ref() {
                Event::AgentStartupError {
                    cause: Some(StartupCause::AuthRequired),
                    ..
                } => auth_required,
                Event::IntegrationLost { .. } => !auth_required,
                _ => false,
            });
        }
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
            let store = crate::acp::event_store::EventStore::open(
                &tmp.path().join("acp.db"),
                1000,
                Default::default(),
            )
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
            shared
                .handle_notification(decoded(SessionNotification::new("native", update)), true)
                .await;
        }
        drop(shared);
        let mut ends = Vec::new();
        while let Some(event) = event_rx.recv().await {
            let crate::acp::event_sender::SdkEvent::Data(data) = event else {
                panic!("unexpected barrier")
            };
            if let Event::BackgroundTaskFinished {
                task_id,
                status,
                exit_code,
                ..
            } = data.event.as_ref()
            {
                ends.push((task_id.clone(), *status, *exit_code));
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
                decoded(SessionNotification::new(
                    "native",
                    serde_json::from_value(update).unwrap(),
                ))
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
            let store = crate::acp::event_store::EventStore::open(
                &tmp.path().join("acp.db"),
                1000,
                Default::default(),
            )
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
                    decoded(SessionNotification::new(
                        "native",
                        SessionUpdate::ToolCallUpdate(update),
                    )),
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
        state
            .apply_scoped_event(1, &armed, &EventMetadata::history())
            .unwrap();
        let mut ends = Vec::new();
        let mut seq = 1;
        let mut monitor_started = false;
        while let Some(event) = event_rx.recv().await {
            let crate::acp::event_sender::SdkEvent::Data(data) = event else {
                panic!("unexpected barrier")
            };
            monitor_started |= matches!(data.event.as_ref(), Event::MonitorTaskStarted { .. });
            if let Event::BackgroundTaskFinished {
                task_id, status, ..
            } = data.event.as_ref()
            {
                ends.push((task_id.clone(), *status));
            }
            seq += 1;
            state
                .apply_scoped_event(seq, &data.event, &data.metadata)
                .unwrap();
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

    #[tokio::test]
    async fn a_live_remote_prompt_after_rejection_can_finish_but_echoes_and_replay_cannot() {
        let (shared, mut events) = echo_shared(false);
        assert!(shared.terminal_claim.claim_failed());
        let failed_epoch = shared.terminal_claim.current_turn();
        *shared.last_prompt.lock().unwrap() = ("rejected".into(), now_ms());
        let notify = |update, live| {
            shared.handle_notification(decoded(SessionNotification::new("native", update)), live)
        };
        let chunk = |text| ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
        let mut next = || match events.try_recv() {
            Ok(crate::acp::event_sender::SdkEvent::Data(data)) => {
                Some(Arc::unwrap_or_clone(data.event))
            }
            Err(mpsc::error::TryRecvError::Empty) => None,
            _ => panic!("unexpected local event barrier"),
        };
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
        assert!(matches!(next(), Some(Event::AgentMessageChunk { .. })));
        assert!(next().is_none());

        notify(
            SessionUpdate::UserMessageChunk(chunk("remote request")),
            true,
        )
        .await;
        notify(SessionUpdate::AgentMessageChunk(chunk("new reply")), true).await;
        assert!(matches!(next(), Some(Event::TurnStarted { .. })));
        assert!(
            matches!(next(), Some(Event::UserPromptSent {text,..}) if text == "remote request")
        );
        assert!(matches!(next(), Some(Event::AgentMessageChunk {text,..}) if text == "new reply"));
        assert!(shared
            .between_prompt
            .take_idle_fire(i64::MAX, false, false)
            .is_some());
        assert!(shared.terminal_claim.claim());
    }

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
}
