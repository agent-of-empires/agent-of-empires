//! Replays `tests/fixtures/acp-events.jsonl`, the stored `Event` rows the web types are also
//! checked against (`web/src/lib/__tests__/acpEventCorpus.test.ts`).

use crate::acp::state::Event;
use serde_json::Value;
use std::collections::BTreeSet;

const CORPUS: &str = include_str!("../../../tests/fixtures/acp-events.jsonl");

// One name per `Event` variant. The match has no wildcard, so a new variant fails to compile
// here until it is listed, and the corpus test then demands a row for it.
macro_rules! variant_names {
    ($($name:ident),* $(,)?) => {
        const ALL: &[&str] = &[$(stringify!($name)),*];

        fn variant_name(event: &Event) -> &'static str {
            match event {
                $(Event::$name { .. } => stringify!($name),)*
                Event::ProviderPromptStarted { .. }
                | Event::ProviderPromptCompleted { .. }
                | Event::ProviderPromptRefused { .. }
                | Event::ProviderPromptInvalidated { .. } => unreachable!("worker-only observation cannot be deserialized"),
            }
        }
    };
}

variant_names!(
    PlanUpdated,
    PlanRemoved,
    TodoListUpdated,
    SessionTitleSuggested,
    ToolCallStarted,
    ToolCallCompleted,
    ToolCallContent,
    ToolCallUpdated,
    ApprovalRequested,
    ApprovalResolved,
    ElicitationRequested,
    ElicitationResolved,
    DiffEmitted,
    ThinkingStarted,
    ThinkingEnded,
    RateLimit,
    SessionNotice,
    RateLimitAutoResumed,
    UsageUpdated,
    ModeChanged,
    ModesAvailable,
    CurrentModeChanged,
    ModeSwitchFailed,
    AvailableCommandsUpdated,
    ConfigOptionsUpdated,
    ConfigOptionSwitchFailed,
    AuthStatusUpdated,
    RawAgentUpdate,
    BackgroundAgentLaunched,
    BackgroundAgentProgress,
    BackgroundAgentCompleted,
    SubagentUpdated,
    BackgroundTaskStarted,
    BackgroundTaskFinished,
    PromptRuntimeError,
    AgentMessageChunk,
    AgentThoughtChunk,
    CancelRequested,
    Stopped,
    AgentStartupError,
    IncompatibleAgent,
    IntegrationLost,
    UserPromptSent,
    PromptCapabilities,
    UserDiffCommentsPrompt,
    PromptRejected,
    PromptHandoffFailed,
    AcpSessionAssigned,
    AcpConnectionUnavailable,
    SessionContextReset,
    WakeupScheduled,
    MonitorArmed,
    MonitorTaskStarted,
    SessionCleared,
    ConversationCompactionStarted,
    ConversationCompacted,
    ConversationCompactionFailed,
    ConversationCompactionSummary,
    AgentSwitched,
    ConversationSummary,
    WorkflowRunStarted,
    WorkflowRunProgress,
    WorkflowRunFinished,
    TurnStarted,
);

fn rows() -> Vec<Value> {
    CORPUS
        .lines()
        .map(|line| serde_json::from_str(line).expect("corpus line is JSON"))
        .collect()
}

#[test]
fn stored_event_rows_decode_and_re_encode() {
    let mut canonical = Vec::new();
    for row in rows() {
        let variant = row["variant"].as_str().unwrap();
        let event: Event = serde_json::from_value(row["event"].clone())
            .unwrap_or_else(|error| panic!("{variant} no longer decodes: {error}"));
        assert_eq!(variant_name(&event), variant, "row names the wrong variant");
        let encoded = serde_json::to_value(&event).unwrap();
        match row["kind"].as_str().unwrap() {
            "canonical" => {
                assert_eq!(encoded, row["event"], "{variant} re-encodes differently");
                canonical.push(variant.to_owned());
            }
            "legacy" => assert_eq!(
                encoded, row["normalizes_to"],
                "{variant} legacy row normalizes differently"
            ),
            other => panic!("unknown row kind {other}"),
        }
    }

    let distinct: BTreeSet<&str> = canonical.iter().map(String::as_str).collect();
    assert_eq!(distinct.len(), canonical.len(), "duplicate canonical rows");
    assert_eq!(
        distinct,
        ALL.iter().copied().collect::<BTreeSet<_>>(),
        "every Event variant needs exactly one canonical row"
    );
}
