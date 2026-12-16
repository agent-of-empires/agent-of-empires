//! DTOs for the `sessions.create`, `sessions.turn.send`, `sessions.message.send` and
//! `sessions.last_turn.get` RPCs.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionsCreateRequest {
    /// Agent to run, an id from `acp.capabilities.get`.
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_project_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    /// Approval mode id. Omitted means the adapter default (interactive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_turn: Option<InitialTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// The initial prompt of a created session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialTurn {
    pub text: String,
}

/// Response of `sessions.create`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsCreateResponse {
    pub session_id: String,
    /// `false` when an existing session was returned by idempotency.
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnSendRequest {
    pub session_id: String,
    pub text: String,
}

/// Request of `sessions.message.send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageSendRequest {
    pub session_id: String,
    pub message: String,
    /// Plugin-scoped: a repeat with the same key, session and message replays the first result
    /// for 24 hours after a delivery the session took. A refusal, or a daemon stop during the
    /// delivery, keeps no key. See `docs/plugin-api.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// How the host handled a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageDisposition {
    /// Typed into a terminal pane, or started as a new agent turn.
    Sent,
    /// Folded into the agent's running turn.
    Steered,
    /// Parked on the session's queue behind a running turn.
    Queued,
}

/// Response of `sessions.message.send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSendResponse {
    pub disposition: MessageDisposition,
    /// A stopped or dormant session was woken to take the message.
    pub revived: bool,
    /// The result of an earlier call with the same `idempotency_key`; nothing was delivered now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replayed: bool,
}

/// Request of `sessions.last_turn.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LastTurnRequest {
    pub session_id: String,
}

/// Response of `sessions.last_turn.get`: the agent's last cleanly completed turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastTurnResponse {
    /// Opaque, stable id of the turn. A new completed turn has a new id.
    pub turn_id: String,
    /// Agent message text of the turn, messages separated by a blank line. Tool calls,
    /// thinking and the user's prompt are not included.
    pub text: String,
    /// `text` was cut to the size cap or its start was pruned; the end of the turn is kept.
    pub truncated: bool,
    /// RFC 3339 time the turn ended.
    pub at: String,
    /// The session has open work after this turn (a running turn, a working subagent or pending
    /// background follow-up), so a newer turn is likely to follow.
    pub mid_turn: bool,
}

/// Request of `sessions.transcript.append`: one provider-normalized turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptAppendRequest {
    pub session_id: String,
    /// The provider's identity for the turn. It is recorded with the turn itself, so appending
    /// the same id twice adds nothing even for a turn of tools alone, and still adds nothing
    /// after retention drops the turn's own rows.
    pub turn_id: String,
    /// What the agent produced, in the order it happened.
    pub entries: Vec<TranscriptEntry>,
}

/// One thing a provider observed during a turn. A turn is appended once it finished, so every
/// entry describes something that is already over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TranscriptEntry {
    /// The user's prompt that opened the turn. Recorded as the turn's `UserPromptSent`, so the
    /// structured surface pairs the answer with the question that asked for it.
    User { text: String },
    /// Assistant prose. One entry becomes one assistant message of the turn.
    Agent { text: String },
    /// A tool the agent called and finished.
    Tool {
        id: String,
        name: String,
        /// The call's arguments, as the agent sent them.
        #[serde(default)]
        args_preview: String,
        /// The call's result text, at most 64 KiB; a longer one rejects the whole turn.
        #[serde(default)]
        content: String,
        /// The call failed.
        #[serde(default)]
        failed: bool,
    },
}

/// Response of `sessions.transcript.append`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptAppendResponse {
    /// False when the turn was already in the log, in which case nothing was written.
    pub appended: bool,
    /// The seq the turn ends on, or 0 when nothing was written.
    pub last_seq: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_request_wire_fixture_is_stable() {
        let request = SessionsCreateRequest {
            agent_id: "claude".into(),
            project_path: Some("/home/user/project".into()),
            extra_project_paths: Vec::new(),
            sandbox: false,
            model_id: Some("sonnet".into()),
            mode_id: Some("plan".into()),
            title: Some("nightly maintenance".into()),
            group: None,
            initial_turn: Some(InitialTurn {
                text: "Run the nightly task".into(),
            }),
            idempotency_key: Some("job-1:2026-07-16T03:00:00Z".into()),
        };
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "agent_id": "claude",
                "project_path": "/home/user/project",
                "model_id": "sonnet",
                "mode_id": "plan",
                "title": "nightly maintenance",
                "initial_turn": {"text": "Run the nightly task"},
                "idempotency_key": "job-1:2026-07-16T03:00:00Z"
            })
        );
        let round: SessionsCreateRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(round, request);
    }

    #[test]
    fn create_request_rejects_bypass_flags() {
        let err = serde_json::from_value::<SessionsCreateRequest>(serde_json::json!({
            "agent_id": "claude",
            "project_path": "/p",
            "allow_untrusted": true
        }))
        .expect_err("unknown fields must be rejected");
        assert!(err.to_string().contains("allow_untrusted"));
    }

    #[test]
    fn message_send_wire_shapes_are_stable() {
        let mut response = MessageSendResponse {
            disposition: MessageDisposition::Steered,
            revived: true,
            replayed: false,
        };
        assert_eq!(
            serde_json::to_value(&response).expect("serialize"),
            serde_json::json!({"disposition": "steered", "revived": true})
        );
        response.replayed = true;
        assert_eq!(
            serde_json::to_value(&response).expect("serialize"),
            serde_json::json!({"disposition": "steered", "revived": true, "replayed": true})
        );
        let request: MessageSendRequest = serde_json::from_value(serde_json::json!({
            "session_id": "s",
            "message": "hi",
            "idempotency_key": "job@1"
        }))
        .expect("the key is optional");
        assert_eq!(request.idempotency_key.as_deref(), Some("job@1"));
        let err = serde_json::from_value::<MessageSendRequest>(serde_json::json!({
            "session_id": "s",
            "message": "hi",
            "text": "x"
        }))
        .expect_err("unknown fields must be rejected");
        assert!(err.to_string().contains("text"));
    }

    #[test]
    fn last_turn_wire_shapes_are_stable() {
        let response = LastTurnResponse {
            turn_id: "42".into(),
            text: "Done. Want me to push?".into(),
            truncated: false,
            at: "2026-11-15T10:00:00+00:00".into(),
            mid_turn: false,
        };
        assert_eq!(
            serde_json::to_value(&response).expect("serialize"),
            serde_json::json!({
                "turn_id": "42",
                "text": "Done. Want me to push?",
                "truncated": false,
                "at": "2026-11-15T10:00:00+00:00",
                "mid_turn": false
            })
        );
        serde_json::from_value::<LastTurnRequest>(serde_json::json!({
            "session_id": "s",
            "limit": 1
        }))
        .expect_err("unknown fields must be rejected");
    }

    #[test]
    fn scratch_request_omits_project_path() {
        let request = SessionsCreateRequest {
            agent_id: "claude".into(),
            project_path: None,
            extra_project_paths: Vec::new(),
            sandbox: false,
            model_id: None,
            mode_id: None,
            title: None,
            group: None,
            initial_turn: None,
            idempotency_key: None,
        };
        let json = serde_json::to_value(&request).expect("serialize");
        assert!(json.get("project_path").is_none());
        assert!(json.get("extra_project_paths").is_none());
        let round: SessionsCreateRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(round, request);
    }

    #[test]
    fn sandbox_flag_serializes_only_when_set() {
        let mut request = SessionsCreateRequest {
            agent_id: "claude".into(),
            project_path: Some("/p".into()),
            extra_project_paths: Vec::new(),
            sandbox: false,
            model_id: None,
            mode_id: None,
            title: None,
            group: None,
            initial_turn: None,
            idempotency_key: None,
        };
        assert!(serde_json::to_value(&request)
            .expect("serialize")
            .get("sandbox")
            .is_none());
        request.sandbox = true;
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(json["sandbox"], serde_json::json!(true));
        let round: SessionsCreateRequest = serde_json::from_value(json).expect("deserialize");
        assert!(round.sandbox);
    }

    #[test]
    fn multi_repo_request_carries_extra_paths() {
        let request = SessionsCreateRequest {
            agent_id: "claude".into(),
            project_path: Some("/repos/app".into()),
            extra_project_paths: vec!["/repos/lib".into(), "/repos/proto".into()],
            sandbox: false,
            model_id: None,
            mode_id: None,
            title: None,
            group: None,
            initial_turn: None,
            idempotency_key: None,
        };
        let json = serde_json::to_value(&request).expect("serialize");
        assert_eq!(
            json["extra_project_paths"],
            serde_json::json!(["/repos/lib", "/repos/proto"])
        );
        let round: SessionsCreateRequest = serde_json::from_value(json).expect("deserialize");
        assert_eq!(round, request);
    }
}
