//! Between-prompt idle detection: ending agent-initiated turns (a Monitor
//! or scheduled wake resuming the agent) that no aoe prompt owns (#2325).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::lifecycle::{LifecycleSignal, OffProtocolWorkKind, TerminalClaim};
use super::watchdog::OFF_PROTOCOL_WORK_GRACE_FLOOR;

/// Grace for an agent-initiated turn after its end-of-turn accounting marker.
pub(super) const BETWEEN_PROMPT_IDLE_GRACE: Duration = Duration::from_secs(3);

/// Grace for a turn that stalled without accounting or a scheduled wake.
const BETWEEN_PROMPT_STALL_GRACE: Duration = Duration::from_secs(120);

pub(super) const BETWEEN_PROMPT_IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// State update for one notification's classified signals; `None` for ambient
/// updates. Every tracked signal refreshes `last_lifecycle_at`, so the fast
/// grace measures from the end-of-turn marker itself.
#[derive(Debug, PartialEq)]
pub(super) struct BetweenPromptUpdate {
    pub(super) cost_seen: bool,
    pub(super) last_lifecycle_at: i64,
    /// Latest pending wake `at` in ms, `0` when none. Stored without the
    /// floor so an expired wake self-heals on the fast grace (#2371).
    pub(super) wake_at: i64,
}

pub(super) fn between_prompt_signal_update(
    lifecycle: Option<&LifecycleSignal>,
    wakeup: Option<&LifecycleSignal>,
    now_ms: i64,
    prev_wake_at: i64,
) -> Option<BetweenPromptUpdate> {
    let tracked = |cost_seen| BetweenPromptUpdate {
        cost_seen,
        last_lifecycle_at: now_ms,
        wake_at: prev_wake_at,
    };
    if let Some(LifecycleSignal::WakeupPending { at }) = wakeup {
        return Some(BetweenPromptUpdate {
            wake_at: at.as_millis().max(prev_wake_at),
            ..tracked(false)
        });
    }
    match lifecycle? {
        LifecycleSignal::TerminalUsage => Some(tracked(true)),
        // The tail of a compaction, which on cancel arrives after the turn's
        // own terminal; arming here would claim a turn that already ended.
        LifecycleSignal::CompactionCompleted | LifecycleSignal::CompactionFailed => None,
        _ => Some(tracked(false)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BetweenPromptWorkState {
    pub(super) tool_calls: bool,
    pub(super) background_agents: bool,
}

impl BetweenPromptWorkState {
    pub(super) fn is_busy(self) -> bool {
        self.tool_calls || self.background_agents
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "The predicate takes timing and work inputs independently of tracker state"
)]
pub(super) fn between_prompt_should_fire(
    active: bool,
    now_ms: i64,
    last_lifecycle_ms: i64,
    wake_at_ms: Option<i64>,
    cost_seen: bool,
    work_in_flight: bool,
    off_protocol_work_seen: bool,
    fast_grace: Duration,
    floor: Duration,
) -> bool {
    if !active || work_in_flight || wake_at_ms.is_some_and(|at| now_ms < at) {
        return false;
    }
    // Untracked off-protocol work has no completion signal and holds the
    // floor. Accounting or an expired wake means the turn is done. Anything
    // else is a stalled stream.
    let grace = if off_protocol_work_seen {
        floor
    } else if cost_seen || wake_at_ms.is_some() {
        fast_grace
    } else {
        BETWEEN_PROMPT_STALL_GRACE
    };
    now_ms - last_lifecycle_ms >= grace.as_millis() as i64
}

/// An adopted turn (#2899) has no owning prompt, so this watchdog emits its
/// terminal: `prompt_complete` after accounting, else `reattach_idle` for
/// recovery. Agent-initiated turns keep `agent_idle`.
pub(super) fn between_prompt_stop_reason(adopted: bool, cost_seen: bool) -> &'static str {
    match (adopted, cost_seen) {
        (false, _) => "agent_idle",
        (true, true) => "prompt_complete",
        (true, false) => "reattach_idle",
    }
}

#[derive(Debug, Default)]
struct TrackerState {
    active: bool,
    cost_seen: bool,
    last_lifecycle_at: i64,
    wake_at: i64,
    /// Latched by a successful untracked background launch until the turn's accounting.
    off_protocol: bool,
    /// Tool id to its `run_in_background` flag.
    tools: HashMap<String, bool>,
}

impl TrackerState {
    fn reset_idle_signals(&mut self) {
        self.active = false;
        self.cost_seen = false;
        self.wake_at = 0;
        self.off_protocol = false;
    }

    fn reset(&mut self) {
        self.reset_idle_signals();
        self.tools.clear();
    }
}

/// Holds the between-prompt state while a terminal repair decides and
/// publishes, so no notification folds into the turn in between.
pub(super) struct RepairHold<'a>(std::sync::MutexGuard<'a, TrackerState>);

impl RepairHold<'_> {
    pub(super) fn active(&self) -> bool {
        self.0.active
    }

    /// Ends the repaired turn's tracking as [`BetweenPromptTracker::reset_for_prompt`]
    /// does: Native keeps its open tools. Background agents keep their entries
    /// until their tailers finish, so reset stays refused meanwhile.
    pub(super) fn reset(mut self, native: bool) {
        if native {
            self.0.reset_idle_signals();
        } else {
            self.0.reset();
        }
    }
}

/// Between-prompt turn state, shared by the notification handler and the
/// command loop's idle tick.
#[derive(Debug, Default)]
pub(super) struct BetweenPromptTracker {
    state: Mutex<TrackerState>,
    /// Async background agents with a live tailer, which removes its id on
    /// completion. Tracked precisely, so they never latch the floor.
    pub(super) bg_agents: Arc<crate::acp::background_agent::ActiveAgents>,
}

impl BetweenPromptTracker {
    fn state(&self) -> std::sync::MutexGuard<'_, TrackerState> {
        self.state
            .lock()
            .expect("between-prompt state mutex poisoned")
    }

    /// Fold one notification's signals while no aoe prompt is in flight.
    /// Returns true when this arms a new agent-initiated turn.
    pub(super) fn observe(
        &self,
        lifecycle: Option<&LifecycleSignal>,
        wakeup: Option<&LifecycleSignal>,
        now_ms: i64,
        adopted_turn_active: bool,
        terminal_claim: &TerminalClaim,
    ) -> bool {
        let mut state = self.state();
        let mut armed = false;
        if let Some(u) = between_prompt_signal_update(lifecycle, wakeup, now_ms, state.wake_at) {
            if !state.active && terminal_claim.begin_unowned_turn() {
                state.active = true;
                armed = true;
            }
            // Child traffic proves liveness, not that accounting is stale.
            let keeps_cost = matches!(lifecycle, Some(LifecycleSignal::SubagentActivity));
            state.cost_seen = u.cost_seen || (keeps_cost && state.cost_seen);
            state.last_lifecycle_at = u.last_lifecycle_at;
            state.wake_at = u.wake_at;
        }
        match lifecycle {
            Some(LifecycleSignal::ToolStarted {
                id,
                is_background_task,
            }) => *state.tools.entry(id.clone()).or_default() |= *is_background_task,
            Some(LifecycleSignal::ToolCompleted {
                id,
                succeeded,
                off_protocol_work,
            }) => {
                let was_background = state.tools.remove(id).unwrap_or(false);
                let tracked_async = *off_protocol_work == Some(OffProtocolWorkKind::AsyncAgent);
                if *succeeded && !tracked_async && (off_protocol_work.is_some() || was_background) {
                    state.off_protocol = true;
                }
            }
            Some(LifecycleSignal::TerminalUsage) => {
                state.off_protocol = false;
                // A tool open across a reattach never reports its terminal
                // frame here (#2899).
                if adopted_turn_active {
                    state.tools.clear();
                }
            }
            _ => {}
        }
        armed
    }

    pub(super) fn begin_remote_after_failure(&self, now_ms: i64, claim: &TerminalClaim) -> bool {
        let mut state = self.state();
        if !claim.begin_remote_after_failure() {
            return false;
        }
        state.active = true;
        state.cost_seen = false;
        state.wake_at = 0;
        state.last_lifecycle_at = now_ms;
        true
    }

    /// Native tool activity blocks Fresh without arming idle recovery.
    pub(super) fn record_native_tool(&self, id: &str, in_flight: bool) {
        let mut state = self.state();
        if in_flight {
            if !state.tools.contains_key(id) {
                state.tools.insert(id.to_owned(), false);
            }
        } else {
            state.tools.remove(id);
        }
    }

    pub(super) fn work_state(&self) -> BetweenPromptWorkState {
        BetweenPromptWorkState {
            tool_calls: !self.state().tools.is_empty(),
            background_agents: !self.bg_agents.is_empty(),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        self.state().active
    }

    pub(super) fn deactivate(&self) {
        self.state().active = false;
    }

    pub(super) fn deactivate_unsuccessful_turn(&self, terminal: &TerminalClaim, turn: u64) {
        let mut state = self.state();
        if terminal.failed() && terminal.claimed_turn() == Some(turn) {
            state.active = false;
        }
    }

    /// A new prompt supersedes inferred signals, not Native custody of open tools.
    pub(super) fn reset_for_prompt(&self, native: bool) {
        let mut state = self.state();
        if native {
            state.reset_idle_signals();
        } else {
            state.reset();
        }
    }

    /// The state lock for a terminal repair, only tried so the event writer
    /// never waits. `None` while contended.
    pub(super) fn try_hold_for_repair(&self) -> Option<RepairHold<'_>> {
        self.state.try_lock().ok().map(RepairHold)
    }

    /// When the idle watchdog should fire, clear all tracking (so a stale wake
    /// or latch cannot skew the next turn) and return whether accounting was
    /// seen. A running subagent holds the floor, like off-protocol work.
    pub(super) fn take_idle_fire(
        &self,
        now_ms: i64,
        leased: bool,
        subagents_active: bool,
    ) -> Option<bool> {
        let mut state = self.state();
        let busy = !state.tools.is_empty() || !self.bg_agents.is_empty() || leased;
        let fire = between_prompt_should_fire(
            state.active,
            now_ms,
            state.last_lifecycle_at,
            (state.wake_at != 0).then_some(state.wake_at),
            state.cost_seen,
            busy,
            state.off_protocol || subagents_active,
            BETWEEN_PROMPT_IDLE_GRACE,
            OFF_PROTOCOL_WORK_GRACE_FLOOR,
        );
        if !fire {
            return None;
        }
        let cost_seen = state.cost_seen;
        state.reset();
        drop(state);
        self.bg_agents.clear();
        Some(cost_seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::lifecycle::classify_lifecycle_signal;
    use agent_client_protocol::v1::schema::{SessionUpdate, ToolCall, ToolCallStatus};

    fn replayed_call(id: &'static str, status: ToolCallStatus) -> ToolCall {
        let mut tc = ToolCall::new(id, "Read");
        tc.status = status;
        tc
    }

    const FAST: Duration = BETWEEN_PROMPT_IDLE_GRACE;
    const FLOOR: Duration = OFF_PROTOCOL_WORK_GRACE_FLOOR;
    const STALL: Duration = BETWEEN_PROMPT_STALL_GRACE;

    fn ms(d: Duration) -> i64 {
        d.as_millis() as i64
    }

    #[test]
    fn tracker_replayed_terminal_tool_calls_leave_no_open_tool() {
        // #5206: replay's terminal initial calls must not latch the floor.
        let tracker = BetweenPromptTracker::default();
        let claim = TerminalClaim::new();
        for update in [
            SessionUpdate::ToolCall(replayed_call("t1", ToolCallStatus::Completed)),
            SessionUpdate::ToolCall(replayed_call("t2", ToolCallStatus::Failed)),
        ] {
            let signal = classify_lifecycle_signal(&update);
            tracker.observe(signal.as_ref(), None, 1_000, false, &claim);
        }
        assert!(!tracker.work_state().is_busy());
        assert_eq!(
            tracker.take_idle_fire(1_000 + ms(STALL), false, false),
            Some(false)
        );

        let tracker = BetweenPromptTracker::default();
        let signal = classify_lifecycle_signal(&SessionUpdate::ToolCall(replayed_call(
            "t3",
            ToolCallStatus::InProgress,
        )));
        tracker.observe(signal.as_ref(), None, 1_000, false, &claim);
        assert!(tracker.work_state().is_busy());
        assert_eq!(
            tracker.take_idle_fire(1_000 + ms(STALL), false, false),
            None
        );
    }

    #[test]
    fn a_running_subagent_holds_the_floor_between_prompts() {
        let tracker = BetweenPromptTracker::default();
        let claim = TerminalClaim::new();
        let activity = LifecycleSignal::SubagentActivity;
        let usage = LifecycleSignal::TerminalUsage;
        assert!(tracker.observe(Some(&usage), None, 500, false, &claim));
        assert!(!tracker.observe(Some(&activity), None, 1_000, false, &claim));
        // The child's frame keeps the accounting: fast grace once it is done.
        assert_eq!(
            tracker.take_idle_fire(1_000 + ms(FAST), false, false),
            Some(true)
        );

        assert!(tracker.observe(Some(&activity), None, 1_000, false, &claim));
        assert_eq!(tracker.take_idle_fire(1_000 + ms(STALL), false, true), None);
        assert_eq!(
            tracker.take_idle_fire(1_000 + ms(FLOOR), false, true),
            Some(false)
        );
    }

    #[test]
    fn tracker_adopted_turn_accounting_clears_stuck_tool() {
        // #2899: a tool open across the reattach boundary pins the watchdog
        // until the adopted turn's accounting marker drops it.
        let tracker = BetweenPromptTracker::default();
        let claim = TerminalClaim::new();
        let started = LifecycleSignal::ToolStarted {
            id: "t".into(),
            is_background_task: false,
        };
        assert!(tracker.observe(Some(&started), None, 1_000, true, &claim));
        assert!(tracker.work_state().is_busy());
        let usage = LifecycleSignal::TerminalUsage;
        assert!(!tracker.observe(Some(&usage), None, 2_000, true, &claim));
        assert!(!tracker.work_state().is_busy());
        assert_eq!(
            tracker.take_idle_fire(2_000 + ms(FAST) - 1, false, false),
            None
        );
        assert_eq!(
            tracker.take_idle_fire(2_000 + ms(FAST), false, false),
            Some(true)
        );
        assert_eq!(tracker.take_idle_fire(10_000_000, false, false), None);

        {
            assert_eq!(between_prompt_stop_reason(false, false), "agent_idle");
            assert_eq!(between_prompt_stop_reason(false, true), "agent_idle");
            assert_eq!(between_prompt_stop_reason(true, true), "prompt_complete");
            assert_eq!(between_prompt_stop_reason(true, false), "reattach_idle");
        }
    }
    #[test]
    fn accounting_ends_an_agent_started_turn_that_launched_a_background_command() {
        let tracker = BetweenPromptTracker::default();
        let claim = TerminalClaim::new();
        let started = |id: &str, is_background_task| LifecycleSignal::ToolStarted {
            id: id.into(),
            is_background_task,
        };
        let completed = |id: &str| LifecycleSignal::ToolCompleted {
            id: id.into(),
            succeeded: true,
            off_protocol_work: None,
        };
        for signal in [
            started("launch", true),
            completed("launch"),
            started("open", false),
            LifecycleSignal::TerminalUsage,
        ] {
            tracker.observe(Some(&signal), None, 1_000, false, &claim);
        }
        assert_eq!(tracker.take_idle_fire(1_000 + ms(FAST), false, false), None);

        for signal in [completed("open"), LifecycleSignal::TerminalUsage] {
            tracker.observe(Some(&signal), None, 2_000, false, &claim);
        }
        assert_eq!(
            tracker.take_idle_fire(2_000 + ms(FAST), false, false),
            Some(true)
        );
    }

    #[test]
    fn failed_main_outcome_fences_ambiguous_progress_but_keeps_background_bookkeeping() {
        for explicit_prompt in [true, false] {
            let tracker = BetweenPromptTracker::default();
            let claim = TerminalClaim::new();
            assert!(claim.claim_failed());
            let failed_turn = claim.current_turn();
            let tool = LifecycleSignal::ToolStarted {
                id: "still-owned-background-tool".into(),
                is_background_task: true,
            };
            assert!(!tracker.observe(Some(&tool), None, 1_000, false, &claim));
            assert!(
                tracker.work_state().tool_calls,
                "native background work still flows"
            );
            assert!(!tracker.observe(Some(&LifecycleSignal::Progress), None, 2_000, false, &claim));
            assert!(!tracker.observe(
                Some(&LifecycleSignal::TerminalUsage),
                None,
                3_000,
                false,
                &claim
            ));
            assert_eq!(
                tracker.take_idle_fire(10_000_000, false, false),
                None,
                "an already-failed operation cannot gain another synthetic terminal"
            );
            assert_eq!(claim.current_turn(), failed_turn);
            if explicit_prompt {
                claim.begin_turn();
                tracker.reset_for_prompt(false);
            } else {
                claim.clear_failed_outcome();
            }
            assert!(!claim.failed());
            assert!(tracker.observe(Some(&LifecycleSignal::Progress), None, 4_000, false, &claim));
            assert!(claim.current_turn() > failed_turn);
        }
    }
}
