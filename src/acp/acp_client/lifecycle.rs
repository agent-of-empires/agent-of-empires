//! Classifies agent updates into the turn-level facts the watchdogs act on.

use crate::acp::agent_profiles;
use crate::acp::aoe_meta::{Handled, Primitive};
use crate::acp::state::Event;
use agent_client_protocol::v1::schema::{
    CompactionStatus, ContentBlock, SessionUpdate, ToolCallContent, ToolCallStatus,
};
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::trace;

use super::raw_input::wakeup_event_from_raw;
use super::update_events::{is_compact_completion, is_compact_failure, is_compact_start};
use super::watchdog::OFF_PROTOCOL_WORK_GRACE_FLOOR;

#[derive(Debug, Clone)]
pub(crate) enum LifecycleSignal {
    /// Transcript progress that resets the silent-orphan timer.
    Progress,
    /// A tool call started or moved to `InProgress`. `is_background_task`
    /// carries the SDK `run_in_background` flag from `raw_input`.
    ToolStarted {
        id: String,
        is_background_task: bool,
    },
    /// A tool call reached `Completed` or `Failed`. `off_protocol_work` is
    /// only detected on successful completions.
    ToolCompleted {
        id: String,
        succeeded: bool,
        off_protocol_work: Option<OffProtocolWorkKind>,
    },
    /// Cost-populated `UsageUpdate`, the adapter's end-of-turn accounting
    /// marker. Not progress.
    TerminalUsage,
    /// `ScheduleWakeup` registered an absolute wake time.
    WakeupPending {
        at: crate::time::Timestamp,
    },
    /// Validated traffic from a subagent session: liveness only, so it keeps
    /// any end-of-turn accounting already seen.
    SubagentActivity,
    CompactionStarted,
    CompactionCompleted,
    /// The adapter emits this after the turn's own terminal on a cancel, so
    /// it must never read as the start of new work.
    CompactionFailed,
}

/// `None` for ambient updates (mode, commands, usage without cost) that must
/// not reset the watchdog timer.
pub(super) fn classify_lifecycle_signal(update: &SessionUpdate) -> Option<LifecycleSignal> {
    match update {
        SessionUpdate::UsageUpdate(u) if u.cost.is_some() => Some(LifecycleSignal::TerminalUsage),
        SessionUpdate::AgentMessageChunk(chunk) => {
            // Completion is checked before start so marker drift cannot
            // misroute an end as a fresh start.
            if let ContentBlock::Text(t) = &chunk.content {
                if is_compact_completion(&t.text) {
                    return Some(LifecycleSignal::CompactionCompleted);
                }
                if is_compact_failure(&t.text) {
                    return Some(LifecycleSignal::CompactionFailed);
                }
                if is_compact_start(&t.text) {
                    return Some(LifecycleSignal::CompactionStarted);
                }
            }
            Some(LifecycleSignal::Progress)
        }
        SessionUpdate::CompactionUpdate(u) => Some(match u.status {
            CompactionStatus::InProgress => LifecycleSignal::CompactionStarted,
            CompactionStatus::Completed => LifecycleSignal::CompactionCompleted,
            CompactionStatus::Failed | CompactionStatus::Cancelled => {
                LifecycleSignal::CompactionFailed
            }
            // Custom and future statuses (`paused`) keep the compaction open.
            _ => LifecycleSignal::Progress,
        }),
        SessionUpdate::AgentThoughtChunk(_)
        | SessionUpdate::Plan(_)
        | SessionUpdate::CompactionSummaryChunk(_) => Some(LifecycleSignal::Progress),
        SessionUpdate::ToolCall(tc) => {
            let id = tc.tool_call_id.0.to_string();
            // Replay reports a final status on the initial call (#5206); a
            // `ToolStarted` here would never be closed.
            Some(match tc.status {
                ToolCallStatus::Completed => LifecycleSignal::ToolCompleted {
                    id,
                    succeeded: true,
                    off_protocol_work: detect_off_protocol_work_completed(&tc.content),
                },
                ToolCallStatus::Failed => LifecycleSignal::ToolCompleted {
                    id,
                    succeeded: false,
                    off_protocol_work: None,
                },
                _ => LifecycleSignal::ToolStarted {
                    id,
                    is_background_task: tc
                        .raw_input
                        .as_ref()
                        .and_then(|v| v.get("run_in_background"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                },
            })
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let id = update.tool_call_id.0.to_string();
            Some(match update.fields.status {
                // Failed content can echo a marker, so only completions count.
                Some(ToolCallStatus::Completed) => LifecycleSignal::ToolCompleted {
                    id,
                    succeeded: true,
                    off_protocol_work: detect_off_protocol_work_completed(
                        update.fields.content.as_deref().unwrap_or_default(),
                    ),
                },
                Some(ToolCallStatus::Failed) => LifecycleSignal::ToolCompleted {
                    id,
                    succeeded: false,
                    off_protocol_work: None,
                },
                // `InProgress` never carries `raw_input`; the watchdog ORs
                // the flag with the original `ToolCall`'s.
                Some(ToolCallStatus::InProgress) => LifecycleSignal::ToolStarted {
                    id,
                    is_background_task: false,
                },
                _ => LifecycleSignal::Progress,
            })
        }
        _ => None,
    }
}

/// Work the agent keeps doing after its visible tool call completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OffProtocolWorkKind {
    /// SDK `Agent` tool with `isAsync: true`.
    AsyncAgent,
    /// SDK `Bash` with `run_in_background: true`.
    BackgroundCommand,
    /// SDK `ScheduleWakeup`; survives `TerminalUsage` because a wake outlasts
    /// the turn's accounting frame.
    ScheduledWakeup,
    /// `/compact`; bounded by the turn and dropped on `TerminalUsage`.
    Compaction,
}

/// Ensures exactly one path publishes each turn's terminal event. Epochs allow
/// a later turn to be claimed without letting an older path clear its state.
pub struct TerminalClaim {
    state: std::sync::Mutex<TerminalState>,
}

struct TerminalState {
    epoch: u64,
    claimed: bool,
    failed: bool,
}

impl TerminalClaim {
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(TerminalState {
                epoch: 1,
                claimed: false,
                failed: false,
            }),
        }
    }

    pub fn begin_turn(&self) -> u64 {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        state.epoch += 1;
        state.claimed = false;
        state.failed = false;
        state.epoch
    }

    /// Ambiguous output cannot mint another main terminal for a failed operation.
    pub fn begin_unowned_turn(&self) -> bool {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if state.failed {
            return false;
        }
        state.epoch += 1;
        state.claimed = false;
        true
    }

    pub fn begin_remote_after_failure(&self) -> bool {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if !state.failed {
            return false;
        }
        state.epoch += 1;
        state.claimed = false;
        state.failed = false;
        true
    }

    pub fn clear_failed_outcome(&self) {
        self.state
            .lock()
            .expect("terminal claim mutex poisoned")
            .failed = false;
    }

    pub fn failed(&self) -> bool {
        self.state
            .lock()
            .expect("terminal claim mutex poisoned")
            .failed
    }

    /// `false` when another path already published this turn's terminal.
    pub fn claim(&self) -> bool {
        self.claim_outcome(false)
    }

    pub fn claim_failed(&self) -> bool {
        self.claim_outcome(true)
    }

    fn claim_outcome(&self, failed: bool) -> bool {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if state.claimed {
            return false;
        }
        state.claimed = true;
        state.failed = failed;
        true
    }

    /// Settle only the original local SDK slot, regardless of later row generation changes.
    pub fn claim_epoch(&self, epoch: u64, failed: bool) -> bool {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if state.epoch != epoch || state.claimed {
            return false;
        }
        state.claimed = true;
        state.failed = failed;
        true
    }

    /// The closure must neither await nor reenter this claim.
    pub fn with_current_epoch<T>(&self, epoch: u64, effect: impl FnOnce() -> T) -> Option<T> {
        let state = self.state.lock().expect("terminal claim mutex poisoned");
        (state.epoch == epoch).then(effect)
    }

    pub fn claimed(&self) -> bool {
        self.state
            .lock()
            .expect("terminal claim mutex poisoned")
            .claimed
    }

    pub fn claimed_turn(&self) -> Option<u64> {
        let state = self.state.lock().expect("terminal claim mutex poisoned");
        state.claimed.then_some(state.epoch)
    }

    pub fn current_turn(&self) -> u64 {
        self.state
            .lock()
            .expect("terminal claim mutex poisoned")
            .epoch
    }

    /// Closures only enqueue reserved events; neither closure may await or reenter this claim.
    pub fn claim_and_publish(
        &self,
        epoch: u64,
        eligible: impl FnOnce() -> bool,
        publish: impl FnOnce(),
    ) -> bool {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if state.epoch != epoch || state.claimed || !eligible() {
            return false;
        }
        state.claimed = true;
        publish();
        true
    }

    /// Keep a disconnected turn unclaimed until its terminal is durable.
    /// None means the turn no longer belongs to this path; false is retryable.
    pub(super) fn claim_after_persisting<T>(
        &self,
        epoch: u64,
        authority: impl FnOnce() -> Option<T>,
        persist: impl FnOnce() -> bool,
        settle: impl FnOnce(T),
    ) -> Option<bool> {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if state.epoch != epoch || state.claimed {
            return None;
        }
        let authority = authority()?;
        if !persist() {
            return Some(false);
        }
        state.claimed = true;
        settle(authority);
        Some(true)
    }

    pub fn publish_claimed(&self, epoch: u64, failed: bool, publish: impl FnOnce()) -> bool {
        let mut state = self.state.lock().expect("terminal claim mutex poisoned");
        if state.epoch != epoch || !state.claimed {
            return false;
        }
        state.failed = failed;
        publish();
        true
    }
}

/// A signal tagged with the prompt epoch current when its notification
/// arrived, so the prompt loop can discard signals from an earlier prompt.
#[derive(Debug, Clone)]
pub(crate) struct LifecycleEnvelope {
    pub epoch: u64,
    pub signal: LifecycleSignal,
}

/// Forward signals only while their prompt-loop consumer is active. Between
/// prompts nothing drains the channel, so an awaited send would block every
/// later notification.
pub(super) async fn forward_lifecycle_signals(
    prompt_active: bool,
    tx: &mpsc::Sender<LifecycleEnvelope>,
    epoch: u64,
    lifecycle: Option<LifecycleSignal>,
    wakeup: Option<LifecycleSignal>,
    session_label: &str,
) {
    if !prompt_active {
        return;
    }
    for signal in [lifecycle, wakeup].into_iter().flatten() {
        // Signals are never dropped for backpressure; `send` only fails once
        // the prompt loop is gone.
        if tx.send(LifecycleEnvelope { epoch, signal }).await.is_err() {
            trace!(
                target: "acp.protocol",
                session = session_label,
                "lifecycle channel closed; dropping signal"
            );
        }
    }
}

/// The SDK's acknowledgement of a background `Agent` launch.
pub(super) const ASYNC_AGENT_LAUNCHED: &str = "Async agent launched successfully";

/// Matches SDK markers only at line starts so echoed output does not extend
/// watchdog grace.
pub(super) fn detect_off_protocol_work_completed(
    content: &[ToolCallContent],
) -> Option<OffProtocolWorkKind> {
    content
        .iter()
        .filter_map(|block| match block {
            ToolCallContent::Content(c) => match &c.content {
                ContentBlock::Text(t) => Some(t.text.as_str()),
                _ => None,
            },
            _ => None,
        })
        .flat_map(str::lines)
        .find_map(|line| {
            let line = line.trim_start();
            if line.starts_with(ASYNC_AGENT_LAUNCHED) {
                Some(OffProtocolWorkKind::AsyncAgent)
            } else if line.starts_with("Command running in background with ID: ") {
                Some(OffProtocolWorkKind::BackgroundCommand)
            } else {
                None
            }
        })
}

/// Tool calls whose background job has no reported end, for an agent that [reports background
/// jobs](agent_profiles::AgentProfile::reports_background_jobs). Kept for the connection, not
/// the turn: a job outlives a cancelled turn, and the agent holds the next one open for it
/// without announcing it again. Keyed by tool call, since a call that spawns several jobs
/// reports one state under a changing `jobId`.
#[derive(Debug, Default)]
pub(super) struct BackgroundJobs(Mutex<HashMap<String, Instant>>);

impl BackgroundJobs {
    /// `age` is how long ago the runner received the update: one queued while the daemon
    /// was away does not start a fresh hold.
    pub(super) fn observe(&self, update: &SessionUpdate, age: std::time::Duration) {
        match update {
            // omp sends usage only once a run has ended, which a running job forbids, and a
            // job's end that fell between turns was never sent. A free model reports no cost.
            SessionUpdate::UsageUpdate(_) => self.clear(),
            SessionUpdate::ToolCallUpdate(u) => {
                let Some(state) = u
                    .fields
                    .raw_output
                    .as_ref()
                    .and_then(|raw| raw.pointer("/details/async/state"))
                else {
                    return;
                };
                let mut jobs = self.0.lock().expect("background jobs mutex poisoned");
                if state == "running" {
                    let deadline =
                        Instant::now() + OFF_PROTOCOL_WORK_GRACE_FLOOR.saturating_sub(age);
                    if let Some(expires_at) = jobs.get_mut(&*u.tool_call_id.0) {
                        *expires_at = deadline;
                    } else {
                        jobs.insert(u.tool_call_id.0.to_string(), deadline);
                    }
                } else {
                    jobs.remove(&*u.tool_call_id.0);
                }
            }
            _ => {}
        }
    }

    pub(super) fn running(&self) -> bool {
        let mut jobs = self.0.lock().expect("background jobs mutex poisoned");
        let now = Instant::now();
        // A job can finish with no update between prompts; a new turn must not renew it.
        jobs.retain(|_, expires_at| now < *expires_at);
        !jobs.is_empty()
    }

    pub(super) fn clear(&self) {
        self.0
            .lock()
            .expect("background jobs mutex poisoned")
            .clear();
    }
}

/// Wake signal from a non-failed `ScheduleWakeup` tool update. The initial
/// `ToolCall` is excluded because the tool may still fail; `InProgress` is
/// accepted because the adapter strips `raw_input` from `Completed`.
/// `restored_title` names an update that arrived without a title. A proxy that
/// handles `wakeup` covers the pending window with a lease instead.
pub(super) fn wakeup_lifecycle_signal_from_update(
    update: &SessionUpdate,
    restored_title: Option<&str>,
    profile: &agent_profiles::AgentProfile,
    handled: Handled,
) -> Option<LifecycleSignal> {
    if !profile.supports_wakeup_tools || handled.contains(Primitive::Wakeup) {
        return None;
    }
    let SessionUpdate::ToolCallUpdate(u) = update else {
        return None;
    };
    if matches!(u.fields.status, Some(ToolCallStatus::Failed))
        || u.fields.title.as_deref().or(restored_title) != Some("ScheduleWakeup")
    {
        return None;
    }
    match wakeup_event_from_raw(u.fields.raw_input.as_ref()?)? {
        Event::WakeupScheduled { at, .. } => Some(LifecycleSignal::WakeupPending { at }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lifecycle_forwarding_only_while_prompt_active() {
        // #2888: between prompts a full channel must not block the handler.
        let (tx, _rx) = mpsc::channel::<LifecycleEnvelope>(1);
        tx.try_send(LifecycleEnvelope {
            epoch: 0,
            signal: LifecycleSignal::Progress,
        })
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for _ in 0..200 {
                forward_lifecycle_signals(
                    false,
                    &tx,
                    0,
                    Some(LifecycleSignal::Progress),
                    None,
                    "test",
                )
                .await;
            }
        })
        .await
        .expect("between-prompt signals must not block on a full lifecycle channel");

        let (tx, mut rx) = mpsc::channel::<LifecycleEnvelope>(8);
        let wake = LifecycleSignal::WakeupPending {
            at: crate::time::Timestamp::now(),
        };
        forward_lifecycle_signals(
            true,
            &tx,
            7,
            Some(LifecycleSignal::Progress),
            Some(wake),
            "t",
        )
        .await;
        let first = rx.try_recv().unwrap();
        assert_eq!(first.epoch, 7);
        assert!(matches!(first.signal, LifecycleSignal::Progress));
        let second = rx.try_recv().unwrap();
        assert!(matches!(
            second.signal,
            LifecycleSignal::WakeupPending { .. }
        ));
        assert!(rx.try_recv().is_err());
    }

    /// #3190: a per-connection claim left a second turn with no terminal.
    #[test]
    fn terminal_claim_is_per_turn_not_per_connection() {
        let claim = TerminalClaim::new();
        assert!(!claim.claimed());
        assert!(claim.claim());
        assert!(claim.claimed());
        assert!(!claim.claim());
        claim.begin_turn();
        assert!(!claim.claimed());
        assert!(claim.claim());
        assert!(!claim.claim());
        claim.begin_turn();
        assert!(claim.claim());
    }

    #[test]
    fn deferred_force_cannot_append_or_retire_after_a_new_turn() {
        let terminal = TerminalClaim::new();
        let original = terminal.current_turn();
        assert_eq!(
            terminal.claim_after_persisting(
                original,
                || Some(()),
                || false,
                |_| { panic!("failed append must not retire the runner") }
            ),
            Some(false)
        );
        assert!(!terminal.claimed());

        terminal.begin_turn();
        assert_eq!(
            terminal.claim_after_persisting(
                original,
                || Some(()),
                || panic!("stale Force must not append"),
                |_| panic!("stale Force must not retire the runner"),
            ),
            None
        );
        assert!(!terminal.claimed());
    }

    #[test]
    fn stale_idle_fallback_cannot_claim_or_publish_into_a_new_local_turn() {
        let terminal = TerminalClaim::new();
        let adopted = terminal.current_turn();
        let (events, mut received) = mpsc::channel(2);
        let old_permit = events.try_reserve().unwrap();
        terminal.begin_turn();
        assert!(!terminal.claim_and_publish(
            adopted,
            || true,
            || {
                old_permit.send(Event::Stopped {
                    initiator: None,
                    reason: "reattach_idle".into(),
                });
            }
        ));
        assert!(!terminal.claimed());
        let current = terminal.current_turn();
        let permit = events.try_reserve().unwrap();
        assert!(terminal.claim_and_publish(
            current,
            || true,
            || {
                permit.send(Event::Stopped {
                    initiator: None,
                    reason: "prompt_failed".into(),
                });
            }
        ));
        assert!(
            matches!(received.try_recv(), Ok(Event::Stopped { reason, .. }) if reason == "prompt_failed")
        );
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
}
