//! Durable provider-switch outcomes, independent of bounded ACP history.

use serde::{Deserialize, Serialize};

use super::runner_lifecycle::RunnerIdentity;
use super::state::TurnIdentity;
use crate::process::ProcessBirthFingerprint;
use crate::time::Timestamp;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSwitchOutcomeState {
    Switching,
    Pending,
    Validated,
    Reset,
    Interrupted,
    Failed,
    Superseded,
    /// The new provider refused the conversation.
    Refused,
}

impl ProviderSwitchOutcomeState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Switching | Self::Pending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSwitchReason {
    AwaitingStart,
    AwaitingPrompt,
    PromptNotValidated,
    LoadRefused,
    ResumedSessionRefused,
    SessionCleared,
    SessionStopped,
    WorkerReplaced,
    WorkerIdentityUnproven,
    EvidenceGap,
    DaemonRestartDuringSwitch,
    SwitchFailed,
    SupersededBySwitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSwitchValidationKind {
    AgentPromptCompleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchValidation {
    pub kind: ProviderSwitchValidationKind,
    #[serde(with = "decimal_i64")]
    pub request_id: i64,
    pub stop_reason: String,
    pub evidence_seq: u64,
}

/// A complete authoritative projection. Its revision is not an ACP event seq.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchOutcome {
    pub version: u32,
    pub switch_id: String,
    pub session_id: String,
    pub provider: String,
    pub revision: u64,
    pub state: ProviderSwitchOutcomeState,
    pub committed: bool,
    pub context_reset: Option<bool>,
    pub reason: Option<ProviderSwitchReason>,
    pub validation: Option<ProviderSwitchValidation>,
    pub successor_switch_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptValidationKind {
    User,
    DiffComments,
}

/// Admission of a real user prompt, not inferred from transcript chronology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptValidationOrigin {
    #[serde(rename = "user_prompt_seq")]
    pub seq: u64,
    pub kind: PromptValidationKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptCandidate {
    #[serde(with = "decimal_i64")]
    pub request_id: i64,
    #[serde(flatten)]
    pub origin: PromptValidationOrigin,
    pub native_session_id: String,
    #[serde(with = "turn_identity", rename = "original_turn_identity")]
    pub turn: TurnIdentity,
}

/// Constructed only from a genuine runner response, before stop normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename = "agent_response")]
pub struct PromptResponseEvidence {
    #[serde(with = "decimal_i64")]
    pub request_id: i64,
    pub native_session_id: String,
    #[serde(with = "turn_identity")]
    pub original_turn_identity: TurnIdentity,
    pub raw_stop_reason: String,
    pub origin: PromptValidationOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchAttachment {
    pub daemon_run_id: String,
    #[serde(with = "decimal_u64")]
    pub lease_epoch: u64,
}

/// Every live write carries both process identity and the current attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSwitchFence {
    pub switch_id: String,
    pub session_id: String,
    pub runner: RunnerIdentity,
    pub attachment: ProviderSwitchAttachment,
    pub lifecycle_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchRunner {
    pub pid: u32,
    #[serde(with = "decimal_u64")]
    pub generation: u64,
    pub birth_fingerprint: ProcessBirthFingerprint,
}

impl ProviderSwitchRunner {
    pub fn from_identity(runner: RunnerIdentity) -> Option<Self> {
        if runner.pid == 0 || runner.generation == 0 {
            return None;
        }
        Some(Self {
            pid: runner.pid,
            generation: runner.generation,
            birth_fingerprint: runner.birth_fingerprint?,
        })
    }

    pub fn matches(&self, runner: RunnerIdentity) -> bool {
        Self::from_identity(runner).as_ref() == Some(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchInput {
    pub session_id: String,
    pub provider: String,
}

#[derive(Debug, Clone)]
pub struct ProviderSwitchAdmission {
    pub switch_id: String,
    pub session_id: String,
    pub source_profile: String,
    pub target_agent: String,
    pub target_provider: String,
    pub previous_native_session_id: Option<String>,
    pub authorized_session_lifecycle_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchValidationEvidence {
    #[serde(with = "decimal_i64")]
    pub request_id: i64,
    pub native_session_id: String,
    pub runner_identity: ProviderSwitchRunner,
    pub raw_stop_reason: String,
    pub event_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSwitchRecordV1 {
    pub record_version: u32,
    pub database_incarnation: String,
    pub switch_id: String,
    pub session_id: String,
    pub source_profile: String,
    pub target_agent: String,
    pub target_provider: String,
    pub requested_input_fingerprint: ProviderSwitchInput,
    pub previous_native_session_id: Option<String>,
    #[serde(with = "decimal_u64")]
    pub authorized_session_lifecycle_generation: u64,
    pub bound_runner: Option<ProviderSwitchRunner>,
    pub bound_attachment: Option<ProviderSwitchAttachment>,
    pub assigned_native_session_id: Option<String>,
    pub candidate_prompt: Option<PromptCandidate>,
    pub observed_startup_reset_seq: Option<u64>,
    pub committed: bool,
    pub state: ProviderSwitchOutcomeState,
    pub revision: u64,
    pub reason: Option<ProviderSwitchReason>,
    pub validation_evidence: Option<ProviderSwitchValidationEvidence>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub successor_switch_id: Option<String>,
    pub cached_legacy_switch_response: Option<serde_json::Value>,
}

impl ProviderSwitchRecordV1 {
    pub fn outcome(&self) -> ProviderSwitchOutcome {
        ProviderSwitchOutcome {
            version: 1,
            switch_id: self.switch_id.clone(),
            session_id: self.session_id.clone(),
            provider: self.target_provider.clone(),
            revision: self.revision,
            state: self.state,
            committed: self.committed,
            context_reset: match self.state {
                ProviderSwitchOutcomeState::Validated => Some(false),
                ProviderSwitchOutcomeState::Reset => Some(true),
                _ => None,
            },
            reason: self.reason,
            validation: self.validation_evidence.as_ref().map(|evidence| {
                ProviderSwitchValidation {
                    kind: ProviderSwitchValidationKind::AgentPromptCompleted,
                    request_id: evidence.request_id,
                    stop_reason: evidence.raw_stop_reason.clone(),
                    evidence_seq: evidence.event_seq,
                }
            }),
            successor_switch_id: self.successor_switch_id.clone(),
        }
    }
}

/// Serialized by ChannelSink alongside ordinary event writes. Only Admit inserts.
#[derive(Debug, Clone)]
pub enum ProviderSwitchCommand {
    Admit(ProviderSwitchAdmission),
    Bind {
        fence: ProviderSwitchFence,
    },
    Commit {
        fence: ProviderSwitchFence,
        cached_legacy_response: serde_json::Value,
    },
    Fail {
        session_id: String,
        switch_id: String,
    },
    /// The new provider definitely refused to load the conversation.
    Refuse {
        session_id: String,
        switch_id: String,
    },
    /// It refused at the first prompt instead, after the switch answered.
    RefusePrompt {
        fence: ProviderSwitchFence,
        request_id: i64,
    },
    Candidate {
        fence: ProviderSwitchFence,
        candidate: PromptCandidate,
    },
    /// A turn-local rejection that need not have its own transcript event.
    InvalidateCandidate {
        fence: ProviderSwitchFence,
        request_id: i64,
    },
    Interrupt {
        fence: ProviderSwitchFence,
        reason: ProviderSwitchReason,
    },
    Supersede {
        fence: ProviderSwitchFence,
        successor_switch_id: Option<String>,
    },
    /// Call before attaching a recovered worker. `evidence_available` means its
    /// canonical request correlation/replay is complete, not merely a live PID.
    Recover {
        session_id: String,
        switch_id: String,
        runner: Option<RunnerIdentity>,
        attachment: ProviderSwitchAttachment,
        native_session_id: Option<String>,
        lifecycle_generation: Option<u64>,
        evidence_available: bool,
    },
}

mod decimal_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

mod decimal_i64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

mod turn_identity {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{decimal_u64, TurnIdentity};

    #[derive(Serialize, Deserialize)]
    struct StoredTurn {
        #[serde(with = "decimal_u64")]
        generation: u64,
        #[serde(with = "decimal_u64")]
        ordinal: u64,
    }

    pub fn serialize<S: Serializer>(
        value: &TurnIdentity,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        StoredTurn {
            generation: value.generation,
            ordinal: value.ordinal,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<TurnIdentity, D::Error> {
        let value = StoredTurn::deserialize(deserializer)?;
        Ok(TurnIdentity {
            generation: value.generation,
            ordinal: value.ordinal,
        })
    }
}
