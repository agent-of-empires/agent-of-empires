//! Server-owned prompt dispatch: whether an incoming prompt is sent now,
//! steered into the running turn, or parked on the server queue.

use super::state::AcpState;

/// What the daemon decided to do with a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "disposition")]
pub enum PromptDispatch {
    /// No turn in flight: start one.
    Sent,
    /// A steerable turn is running and will take this mid-turn
    /// (`_session/steering`) rather than refusing it.
    Steered,
    /// Park it on the server-owned queue; the turn-end drain delivers it.
    Queued { reason: QueueReason },
    /// A current, scoped observation forbids native delivery and queue drain.
    Unavailable {
        unavailability: super::state::AcpConnectionUnavailability,
    },
}

pub use aoe_daemon_client::QueueReason;

/// Durable outcome of a submitted ID after it leaves the queue or starts dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptReceipt {
    /// The daemon began the handoff, but has no durable confirmation of its outcome.
    DeliveryUnknown,
    Delivered,
    Cleared,
}

/// Worker-liveness inputs the endpoint already computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerLiveness {
    /// The supervisor holds a live (or mid-respawn) worker for this session.
    pub running: bool,
    /// The session was auto-stopped for inactivity.
    pub idle_dormant: bool,
    /// Any live, unsuperseded rate-limit park, armed or capped. With
    /// `rate_limit_auto_resume` off (the default) the reconciler holds its
    /// respawn indefinitely, so a queued prompt would wait on a worker nothing
    /// starts; sending is the user asking to try again now.
    pub rate_limit_parked: bool,
}

/// Decide what to do with a prompt arriving for `state`.
pub fn decide(state: &AcpState, worker: WorkerLiveness) -> PromptDispatch {
    if let Some(unavailability) = state.connection_unavailable {
        return PromptDispatch::Unavailable { unavailability };
    }
    if !worker.running && !worker.idle_dormant && !worker.rate_limit_parked {
        return PromptDispatch::Queued {
            reason: QueueReason::WorkerDown,
        };
    }
    // Without a worker, a send launches one instead of reaching the one that lost its sign-in.
    if state.integration_lost.is_some() || (worker.running && state.sign_in_required) {
        return PromptDispatch::Queued {
            reason: QueueReason::IntegrationLost,
        };
    }
    if !state.turn_active {
        return PromptDispatch::Sent;
    }
    if state.cancelling {
        return PromptDispatch::Queued {
            reason: QueueReason::Cancelling,
        };
    }
    if state.compacting {
        return PromptDispatch::Queued {
            reason: QueueReason::Compacting,
        };
    }
    if state.steering {
        return PromptDispatch::Steered;
    }
    PromptDispatch::Queued {
        reason: QueueReason::TurnActive,
    }
}

/// A command that must run on its own (`/compact`, `/clear`) would interrupt a
/// running turn if steered into it, so it waits for the turn to end instead.
pub fn hold_solo_command(dispatch: PromptDispatch, solo: bool) -> PromptDispatch {
    match dispatch {
        PromptDispatch::Steered if solo => PromptDispatch::Queued {
            reason: QueueReason::TurnActive,
        },
        other => other,
    }
}

/// What a session's server queue is waiting on: the reason its first message would be
/// parked if it were sent now, or None when nothing holds it.
pub fn queue_hold(
    state: &AcpState,
    worker: WorkerLiveness,
    first_is_solo: bool,
) -> Option<QueueReason> {
    match hold_solo_command(decide(state, worker), first_is_solo) {
        PromptDispatch::Queued { reason } => Some(reason),
        PromptDispatch::Sent | PromptDispatch::Steered | PromptDispatch::Unavailable { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(turn_active, steering, cancelling, compacting)`.
    fn state(flags: (bool, bool, bool, bool)) -> AcpState {
        let mut s = AcpState::new(
            crate::acp::state::AcpSessionId("sess-1".into()),
            crate::acp::state::AgentName("claude".into()),
            None,
        );
        (s.turn_active, s.steering, s.cancelling, s.compacting) = flags;
        s
    }

    /// `(running, idle_dormant, rate_limit_parked)`.
    fn worker(flags: (bool, bool, bool)) -> WorkerLiveness {
        WorkerLiveness {
            running: flags.0,
            idle_dormant: flags.1,
            rate_limit_parked: flags.2,
        }
    }

    /// A lost integration discards the agent's output, so a prompt must not
    /// reach it even when the session looks idle.
    #[test]
    fn a_lost_integration_queues_even_an_idle_session() {
        let mut s = state((false, false, false, false));
        s.integration_lost = Some(crate::acp::state::IntegrationLostReason::HoldOverflow);
        assert_eq!(
            decide(&s, worker((true, false, false))),
            PromptDispatch::Queued {
                reason: QueueReason::IntegrationLost
            }
        );
    }

    /// A worker that ended for want of a sign-in counts as running while its replacement backs off,
    /// so neither a prompt nor the queue may reach it before a session is assigned.
    #[test]
    fn a_missing_sign_in_holds_prompts_until_a_session_is_assigned() {
        use crate::acp::event_sender::{EventMetadata, EventScope};
        use crate::acp::state::{
            Event, NativeAvailabilityProjection, NativeEventSubject, NativeSubjectEvent,
            StartupCause,
        };
        let current = EventMetadata {
            scope: EventScope::SessionCurrent,
            ..EventMetadata::history()
        };
        let stopped = |reason: &str| Event::Stopped {
            reason: reason.into(),
            initiator: None,
            prompt_response: None,
        };
        let mut s = state((false, false, false, false));
        let lost = [
            Event::AgentStartupError {
                message: "Authentication required".into(),
                cause: Some(StartupCause::AuthRequired),
                scheduled_wake: false,
                native_subject: None,
            },
            stopped("user_stopped"),
            stopped("prompt_failed"),
        ];
        for (seq, event) in (1..).zip(lost) {
            s.apply_scoped_event(seq, &event, &current).unwrap();
            let held = PromptDispatch::Queued {
                reason: QueueReason::IntegrationLost,
            };
            assert_eq!(decide(&s, worker((true, false, false))), held);
            assert!(!s.accepts_queue_drain());
        }
        let mut projection = NativeAvailabilityProjection::default();
        projection.ready = true;
        s.apply_native_availability(projection);
        assert!(!s.accepts_queue_drain());
        s.apply_native_availability(NativeAvailabilityProjection::default());

        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "native".into(),
            connection_ready: true,
            native_subject: Some(NativeEventSubject {
                context: serde_json::from_value(serde_json::to_value([0_u8; 32]).unwrap()).unwrap(),
                owner: None,
                kind: NativeSubjectEvent::ChannelReady,
            }),
        };
        s.apply_scoped_event(4, &assigned, &current).unwrap();
        assert_eq!(
            decide(&s, worker((true, false, false))),
            PromptDispatch::Sent
        );
        assert!(!s.accepts_queue_drain());

        // The reconciler checks queue drain after projecting live readiness.
        s.apply_native_availability(projection);
        assert!(s.accepts_queue_drain());
    }

    /// The decision table, keyed by the incident each row exists for.
    #[test]
    fn dispatch_table_covers_every_incident_by_name() {
        let queued = |r| PromptDispatch::Queued { reason: r };
        const LIVE: (bool, bool, bool) = (true, false, false);
        const IDLE: (bool, bool, bool) = (false, false, false);
        const DORMANT: (bool, bool, bool) = (false, true, false);
        // Armed or capped: `decide` does not tell them apart.
        const PARKED: (bool, bool, bool) = (false, false, true);
        // (incident, turn flags, worker liveness, decision)
        let cases = [
            (
                "idle turn, live worker: ordinary send",
                (false, false, false, false),
                LIVE,
                PromptDispatch::Sent,
            ),
            (
                "#2805 steerable turn takes a mid-turn prompt instead of queueing after it",
                (true, true, false, false),
                LIVE,
                PromptDispatch::Steered,
            ),
            (
                "#2805 a non-steerable turn still parks",
                (true, false, false, false),
                LIVE,
                queued(QueueReason::TurnActive),
            ),
            (
                "#1727 steerable but cancelling: parking is what keeps a \
                 Stop-then-type from restarting the runner",
                (true, true, true, false),
                LIVE,
                queued(QueueReason::Cancelling),
            ),
            (
                "#1727 cancelling outranks compacting, so the reason names the \
                 gate that would have restarted the worker",
                (true, true, true, true),
                LIVE,
                queued(QueueReason::Cancelling),
            ),
            (
                "#3219 steerable but compacting: the adapter would swallow the \
                 message into a turn that never answers it",
                (true, true, false, true),
                LIVE,
                queued(QueueReason::Compacting),
            ),
            (
                "#1689 idle-dormant worker: the POST is the wake path, so a \
                 fresh prompt sends rather than parking on 'not running'",
                (false, false, false, false),
                DORMANT,
                PromptDispatch::Sent,
            ),
            (
                "#1689 a genuinely cold worker (mid-resume, not dormant) parks",
                (false, false, false, false),
                IDLE,
                queued(QueueReason::WorkerDown),
            ),
            (
                "worker liveness is checked before the turn flags: no worker \
                 means no turn can be steered into",
                (true, true, false, false),
                IDLE,
                queued(QueueReason::WorkerDown),
            ),
            (
                "an idle-dormant session with a stale turn_active latch parks \
                 rather than sending into a turn nothing is running",
                (true, false, false, false),
                DORMANT,
                queued(QueueReason::TurnActive),
            ),
            (
                "a rate-limit park sends, armed or capped: by default its respawn \
                 is held indefinitely, so queueing would strand the prompt",
                (false, false, false, false),
                PARKED,
                PromptDispatch::Sent,
            ),
            (
                "#3688 a park does not override the turn gates either, \
                 so a stale turn_active latch still parks",
                (true, false, false, false),
                PARKED,
                queued(QueueReason::TurnActive),
            ),
        ];
        for (name, flags, liveness, expected) in cases {
            assert_eq!(decide(&state(flags), worker(liveness)), expected, "{name}");
        }
    }

    #[test]
    fn a_solo_command_is_held_instead_of_steered() {
        let held = PromptDispatch::Queued {
            reason: QueueReason::TurnActive,
        };
        let cases = [
            (PromptDispatch::Steered, true, held),
            (PromptDispatch::Steered, false, PromptDispatch::Steered),
            (PromptDispatch::Sent, true, PromptDispatch::Sent),
        ];
        for (dispatch, solo, expected) in cases {
            assert_eq!(hold_solo_command(dispatch, solo), expected);
        }
    }
}
