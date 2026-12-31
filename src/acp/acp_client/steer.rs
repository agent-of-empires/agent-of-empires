//! Mid-turn steering: the request wire form and the outcomes an agent can
//! return when it is asked to take new input.

use agent_client_protocol::v1::schema::{ContentBlock, SessionId};
use agent_client_protocol::JsonRpcRequest;
use serde::{Deserialize, Serialize};

/// Apply a follow-up to the turn already running rather than queuing it as a
/// separate `session/prompt` (#2805). Without the
/// `_meta.steering.idleBehavior = "promptRequired"` opt-in, a steer landing
/// after the turn settled starts a detached turn no request owns; with it the
/// adapter leaves the content alone and says so, and AoE resends it as a
/// normal prompt. `agent_compat::supports_steering` guarantees the adapter
/// honors the opt-in, so this always requests it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_session/steering", response = serde_json::Value)]
#[serde(rename_all = "camelCase")]
pub(super) struct SteerRequest {
    session_id: SessionId,
    prompt: Vec<ContentBlock>,
    #[serde(rename = "_meta")]
    meta: serde_json::Value,
}

impl SteerRequest {
    pub(super) fn new(session_id: SessionId, prompt: Vec<ContentBlock>) -> Self {
        Self {
            session_id,
            prompt,
            meta: serde_json::json!({ "steering": { "idleBehavior": "promptRequired" } }),
        }
    }
}

/// Text of the first text block, for the retry pill on a refused prompt.
pub(super) fn first_text_block(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .find_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// What the agent did with a steered message. The adapter, not AoE,
/// adjudicates whether a turn was still running when the steer landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SteerOutcome {
    /// Delivered into the running turn, whose existing `PromptResponse` still
    /// owns the terminal `Stopped`.
    Injected,
    /// The turn settled first and the content was neither queued nor consumed,
    /// so it must be resent as a normal `session/prompt`.
    PromptRequired,
    /// The adapter ignored the opt-in and started a detached turn anyway: a
    /// protocol violation, but the content IS consumed, so never resend it.
    StartedNewTurn,
    /// An outcome this build does not know. Delivery is unproven either way,
    /// so it is treated like `StartedNewTurn` rather than risk a duplicate.
    Unknown,
}

impl SteerOutcome {
    pub(super) fn from_response(value: &serde_json::Value) -> Self {
        match value.get("outcome").and_then(serde_json::Value::as_str) {
            Some("injected") => Self::Injected,
            Some("promptRequired") => Self::PromptRequired,
            Some("startedNewTurn") => Self::StartedNewTurn,
            _ => Self::Unknown,
        }
    }
}

#[cfg(any(test, debug_assertions))]
pub static COMPACTION_FOLD_OBSERVED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<usize, tokio::sync::oneshot::Sender<()>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::TextContent;

    /// The wire contract (#2805): a typo in `sessionId` or the `_meta` opt-in
    /// silently degrades a racing steer to `startedNewTurn`, with no error.
    #[test]
    fn steer_wire_forms() {
        let req = SteerRequest::new(
            SessionId::new("sess-1"),
            vec![ContentBlock::Text(TextContent::new("also check the tests"))],
        );
        let wire = serde_json::to_value(&req).unwrap();
        assert_eq!(wire["sessionId"], "sess-1");
        assert_eq!(wire["_meta"]["steering"]["idleBehavior"], "promptRequired");
        assert_eq!(wire["prompt"][0]["text"], "also check the tests");

        // An outcome this build has never seen must land on `Unknown`, which
        // reads as "consumed, do not resend", never on a success arm.
        {
            for (value, expected) in [
                (
                    serde_json::json!({"outcome": "injected"}),
                    SteerOutcome::Injected,
                ),
                (
                    serde_json::json!({"outcome": "promptRequired", "reason": "noRunningTurn"}),
                    SteerOutcome::PromptRequired,
                ),
                (
                    serde_json::json!({"outcome": "startedNewTurn"}),
                    SteerOutcome::StartedNewTurn,
                ),
                // Forward-compat and malformed shapes both fall to Unknown.
                (
                    serde_json::json!({"outcome": "teleported"}),
                    SteerOutcome::Unknown,
                ),
                (serde_json::json!({"outcome": 7}), SteerOutcome::Unknown),
                (serde_json::json!({}), SteerOutcome::Unknown),
                (serde_json::json!(null), SteerOutcome::Unknown),
            ] {
                assert_eq!(SteerOutcome::from_response(&value), expected, "{value}");
            }
        }
    }
}
