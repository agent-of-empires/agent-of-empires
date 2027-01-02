use std::borrow::Cow;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::IgnoredAny, Deserialize};

use super::StartupAppendNotCommitted;
use crate::acp::establishment::NativeOperationCorrelation;
use crate::acp::event_sender::{EventMetadata, EventScope, LegacyIdleQuota};
use crate::acp::operation_effect::{ControlEffect, ControlKind, OperationEffects};
use crate::acp::state::{
    AcpConnectionCause, AcpConnectionPhase, AcpConnectionSource, AcpConnectionUnavailability,
    NativeEventSubject, NativeSubjectEvent,
};

// Only control fields are decoded. Transcript payloads are visited without copying them.
#[derive(Deserialize)]
enum ControlPayload<'a> {
    ThinkingStarted,
    PromptRuntimeError {
        #[serde(rename = "message")]
        _message: IgnoredAny,
    },
    Stopped {
        #[serde(borrow)]
        reason: Cow<'a, str>,
    },
    RateLimit {
        #[serde(rename = "info")]
        _info: IgnoredAny,
    },
    UserPromptSent {
        #[serde(rename = "text")]
        _text: IgnoredAny,
    },
    UserDiffCommentsPrompt {
        #[serde(rename = "assembledMarkdown")]
        _text: IgnoredAny,
    },
    AgentMessageChunk {
        #[serde(rename = "text")]
        _text: IgnoredAny,
    },
    AgentMessageImage {
        #[serde(rename = "mime_type")]
        _mime_type: IgnoredAny,
    },
    AgentThoughtChunk {
        #[serde(rename = "text")]
        _text: IgnoredAny,
    },
    ToolCallStarted {
        #[serde(rename = "tool_call")]
        _tool_call: IgnoredAny,
    },
    TurnStarted {},
    AgentSwitched {},
    SessionCleared,
    SessionContextReset {},
    AcpConnectionUnavailable {
        source: AcpConnectionSource,
        cause: AcpConnectionCause,
        phase: AcpConnectionPhase,
        native_subject: Option<NativeEventSubject>,
    },
    AgentStartupError {
        #[serde(rename = "message")]
        _message: IgnoredAny,
        native_subject: Option<NativeEventSubject>,
    },
    RateLimitAutoResumed {
        #[serde(rename = "resets_at")]
        _resets_at: crate::time::Timestamp,
        #[serde(default)]
        manual: bool,
    },
    SessionNotice {
        #[serde(borrow)]
        key: Option<Cow<'a, str>>,
    },
    AvailableCommandsUpdated {},
    ModesAvailable {},
    CurrentModeChanged {},
    AcpSessionAssigned {},
    PromptCapabilities {},
    AuthStatusUpdated {},
}

impl ControlPayload<'_> {
    fn discriminant(&self) -> &'static str {
        match self {
            Self::ThinkingStarted => "ThinkingStarted",
            Self::PromptRuntimeError { .. } => "PromptRuntimeError",
            Self::Stopped { .. } => "Stopped",
            Self::RateLimit { .. } => "RateLimit",
            Self::UserPromptSent { .. } => "UserPromptSent",
            Self::UserDiffCommentsPrompt { .. } => "UserDiffCommentsPrompt",
            Self::AgentMessageChunk { .. } => "AgentMessageChunk",
            Self::AgentMessageImage { .. } => "AgentMessageImage",
            Self::AgentThoughtChunk { .. } => "AgentThoughtChunk",
            Self::ToolCallStarted { .. } => "ToolCallStarted",
            Self::TurnStarted {} => "TurnStarted",
            Self::AgentSwitched { .. } => "AgentSwitched",
            Self::SessionCleared => "SessionCleared",
            Self::SessionContextReset { .. } => "SessionContextReset",
            Self::AcpConnectionUnavailable { .. } => "AcpConnectionUnavailable",
            Self::AgentStartupError { .. } => "AgentStartupError",
            Self::RateLimitAutoResumed { .. } => "RateLimitAutoResumed",
            Self::SessionNotice { .. } => "SessionNotice",
            Self::AvailableCommandsUpdated { .. } => "AvailableCommandsUpdated",
            Self::ModesAvailable { .. } => "ModesAvailable",
            Self::CurrentModeChanged { .. } => "CurrentModeChanged",
            Self::AcpSessionAssigned { .. } => "AcpSessionAssigned",
            Self::PromptCapabilities { .. } => "PromptCapabilities",
            Self::AuthStatusUpdated { .. } => "AuthStatusUpdated",
        }
    }

    fn unavailable(&self) -> Option<(AcpConnectionUnavailability, Option<NativeEventSubject>)> {
        match self {
            Self::AcpConnectionUnavailable {
                source,
                cause,
                phase,
                native_subject,
            } => Some((
                AcpConnectionUnavailability {
                    source: *source,
                    cause: *cause,
                    phase: *phase,
                },
                *native_subject,
            )),
            _ => None,
        }
    }

    fn kind(&self) -> ControlKind<'_> {
        match self {
            Self::ThinkingStarted => ControlKind::Admission,
            Self::PromptRuntimeError { .. } => ControlKind::Diagnostic,
            Self::Stopped { reason } => ControlKind::Stopped(reason),
            Self::RateLimit { .. } => ControlKind::Quota,
            Self::UserPromptSent { .. } => ControlKind::Prompt,
            Self::UserDiffCommentsPrompt { .. } => ControlKind::DiffPrompt,
            Self::AgentMessageChunk { .. }
            | Self::AgentMessageImage { .. }
            | Self::AgentThoughtChunk { .. }
            | Self::ToolCallStarted { .. } => ControlKind::AgentWork,
            Self::TurnStarted {} => ControlKind::TurnStart,
            Self::AgentSwitched { .. } => ControlKind::Switched,
            Self::SessionCleared => ControlKind::Cleared,
            Self::SessionContextReset { .. } => ControlKind::ContextReset,
            Self::AcpConnectionUnavailable {
                source,
                native_subject,
                ..
            } => ControlKind::Unavailable {
                channel_loss: source.is_channel_loss()
                    && !native_subject.is_some_and(|subject| {
                        matches!(subject.kind, NativeSubjectEvent::AdmissionRefusal(_))
                    }),
            },
            Self::AgentStartupError { .. } => ControlKind::StartupError,
            Self::RateLimitAutoResumed { manual, .. } => ControlKind::Resumed { manual: *manual },
            _ => ControlKind::Other,
        }
    }

    fn startup_channel_loss(&self) -> bool {
        matches!(self, Self::AgentStartupError { native_subject: Some(subject), .. }
            if matches!(subject.kind, NativeSubjectEvent::ChannelUnavailable(known)
                if known.source.is_channel_loss()))
    }
}

pub(super) struct ControlRow<'a> {
    pub seq: u64,
    pub created_at_ms: i64,
    pub kind: ControlKind<'a>,
    pub owner_before: Option<NativeOperationCorrelation>,
    pub effect: ControlEffect,
    pub startup_channel_loss: bool,
    pub skipped_legacy_replay: bool,
}

fn scan_controls(
    conn: &Connection,
    session_id: &str,
    from: u64,
    effects: &mut OperationEffects,
    mut consume: impl FnMut(ControlRow<'_>, &EventMetadata) -> Result<()>,
) -> Result<()> {
    let from = i64::try_from(from).context("control bound exceeds SQLite sequence range")?;
    let mut statement = conn.prepare_cached(
        "SELECT seq, created_at, discriminant, scope, qualification_json, event_json
         FROM acp_events WHERE session_id = ?1 AND seq >= ?2
           AND (discriminant IN (
               'ThinkingStarted', 'TurnStarted', 'PromptRuntimeError', 'Stopped', 'RateLimit',
               'UserPromptSent', 'UserDiffCommentsPrompt', 'AgentMessageChunk', 'AgentMessageImage',
               'AgentThoughtChunk', 'ToolCallStarted',
               'AgentSwitched', 'SessionCleared', 'SessionContextReset',
               'AcpConnectionUnavailable', 'AgentStartupError', 'RateLimitAutoResumed',
               'AvailableCommandsUpdated', 'ModesAvailable', 'CurrentModeChanged',
               'AcpSessionAssigned', 'PromptCapabilities', 'AuthStatusUpdated')
           OR (discriminant = 'SessionNotice'
               AND CASE WHEN json_valid(event_json)
                        THEN json_extract(event_json, '$.SessionNotice.key') END = ?3))
         ORDER BY seq ASC",
    )?;
    let mut rows = statement.query(params![
        session_id,
        from,
        super::rate_limit::LEGACY_REPLAY_SKIPPED_NOTICE,
    ])?;
    while let Some(row) = rows.next()? {
        let seq = u64::try_from(row.get::<_, i64>(0)?).context("negative ACP control sequence")?;
        let json = row.get_ref(5)?.as_str()?;
        let payload: ControlPayload<'_> = serde_json::from_str(json)
            .with_context(|| format!("invalid ACP control payload at {session_id}@{seq}"))?;
        anyhow::ensure!(
            payload.discriminant() == row.get_ref(2)?.as_str()?,
            "ACP control discriminant differs at {session_id}@{seq}"
        );
        if matches!(
            payload,
            ControlPayload::ThinkingStarted | ControlPayload::SessionCleared
        ) {
            anyhow::ensure!(
                json.trim_start().starts_with('"'),
                "ACP unit control has an object payload at {session_id}@{seq}"
            );
        }
        let metadata =
            EventMetadata::decode_private(row.get(3)?, row.get_ref(4)?.as_str_or_null()?)
                .with_context(|| {
                    format!("invalid ACP control qualification at {session_id}@{seq}")
                })?;
        let kind = payload.kind();
        metadata
            .validate_control(kind, payload.unavailable())
            .with_context(|| format!("invalid ACP control metadata at {session_id}@{seq}"))?;
        let owner_before = effects.active();
        let effect = effects.apply(kind, &metadata);
        consume(
            ControlRow {
                seq,
                created_at_ms: row.get(1)?,
                kind,
                owner_before,
                effect,
                startup_channel_loss: payload.startup_channel_loss(),
                skipped_legacy_replay: matches!(&payload,
                    ControlPayload::SessionNotice { key: Some(key) }
                        if key == super::rate_limit::LEGACY_REPLAY_SKIPPED_NOTICE),
            },
            &metadata,
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKnowledge<T> {
    Known(T),
    Indeterminate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Budget {
    pub spent: i64,
    pub armed: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct QuotaAnchor {
    pub seq: u64,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ParkAnchor {
    pub seq: u64,
    pub quota: Option<QuotaAnchor>,
    pub recorded_at_ms: i64,
    pub repaired_idle: bool,
    pub legacy_unqualified: bool,
    pub cap_reached: bool,
    pub last_resume_attempt_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum BudgetStep {
    Arm,
    Spend,
    Disarm,
    Reset,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ControlProjection {
    pub park: ControlKnowledge<Option<ParkAnchor>>,
    pub last_quota: Option<QuotaAnchor>,
    pub interrupted_prompt: ControlKnowledge<Option<u64>>,
    pub interrupted_agent: ControlKnowledge<bool>,
    pub main_open: ControlKnowledge<bool>,
    pub agent_open: ControlKnowledge<bool>,
    pub autonomous_open: ControlKnowledge<bool>,
    pub stopped_through: ControlKnowledge<u64>,
    pub unsuccessful_main: ControlKnowledge<bool>,
    pub budget: ControlKnowledge<Budget>,
    latest_prompt: ControlKnowledge<Option<u64>>,
    operation_prompt: ControlKnowledge<Option<u64>>,
    agent_work: bool,
}

impl ControlProjection {
    fn new(empty: bool) -> Self {
        use ControlKnowledge::{Indeterminate, Known};
        Self {
            park: if empty { Known(None) } else { Indeterminate },
            last_quota: None,
            interrupted_prompt: if empty { Known(None) } else { Indeterminate },
            interrupted_agent: if empty { Known(false) } else { Indeterminate },
            main_open: if empty { Known(false) } else { Indeterminate },
            agent_open: if empty { Known(false) } else { Indeterminate },
            autonomous_open: Known(false),
            stopped_through: if empty { Known(0) } else { Indeterminate },
            unsuccessful_main: if empty { Known(false) } else { Indeterminate },
            budget: Indeterminate,
            latest_prompt: if empty { Known(None) } else { Indeterminate },
            operation_prompt: if empty { Known(None) } else { Indeterminate },
            agent_work: false,
        }
    }

    fn advance_budget(&mut self, step: BudgetStep) -> Result<()> {
        use ControlKnowledge::{Indeterminate, Known};
        self.budget = match (step, self.budget) {
            (BudgetStep::Reset, _) => Known(Budget {
                spent: 0,
                armed: false,
            }),
            (_, Indeterminate) => Indeterminate,
            (BudgetStep::Arm, Known(mut budget)) => {
                budget.armed = true;
                Known(budget)
            }
            (BudgetStep::Spend, Known(mut budget)) => {
                if budget.armed {
                    budget.spent = budget
                        .spent
                        .checked_add(1)
                        .context("rate-limit budget overflow")?;
                }
                budget.armed = false;
                Known(budget)
            }
            (BudgetStep::Disarm, Known(mut budget)) => {
                budget.armed = false;
                Known(budget)
            }
        };
        Ok(())
    }

    fn unknown_budget(&mut self) {
        self.budget = ControlKnowledge::Indeterminate;
    }

    fn autonomous_limit_parked(&self) -> bool {
        self.autonomous_open == ControlKnowledge::Known(true)
            && self.main_open == ControlKnowledge::Known(false)
            && self.interrupted_agent == ControlKnowledge::Known(true)
            && matches!(self.park, ControlKnowledge::Known(Some(_)))
    }

    fn consume_legacy_quota(&mut self, row: ControlRow<'_>) {
        use crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON;
        use ControlKnowledge::Known;

        // Preserve the parked state, not the authority to replay historical work.
        let anchor = || ParkAnchor {
            seq: row.seq,
            quota: None,
            recorded_at_ms: row.created_at_ms,
            repaired_idle: false,
            legacy_unqualified: true,
            cap_reached: false,
            last_resume_attempt_ms: None,
        };
        match row.kind {
            ControlKind::Quota => {
                let mut park = anchor();
                park.quota = Some(QuotaAnchor {
                    seq: row.seq,
                    created_at_ms: row.created_at_ms,
                });
                self.park = Known(Some(park));
                self.interrupted_prompt = ControlKnowledge::Indeterminate;
                self.interrupted_agent = ControlKnowledge::Indeterminate;
            }
            ControlKind::Stopped(reason)
                if reason == "rate_limited" || reason == RATE_LIMIT_EXHAUSTED_RETRIES_REASON =>
            {
                let mut park = match self.park {
                    Known(Some(park)) => park,
                    _ => anchor(),
                };
                if reason == RATE_LIMIT_EXHAUSTED_RETRIES_REASON {
                    park.seq = row.seq;
                    park.cap_reached = true;
                }
                self.park = Known(Some(park));
                if park.legacy_unqualified {
                    self.interrupted_prompt = ControlKnowledge::Indeterminate;
                    self.interrupted_agent = ControlKnowledge::Indeterminate;
                }
            }
            ControlKind::Resumed { .. } => {
                if let Known(Some(mut park)) = self.park {
                    park.last_resume_attempt_ms = Some(row.created_at_ms);
                    self.park = Known(Some(park));
                }
            }
            ControlKind::Prompt
            | ControlKind::DiffPrompt
            | ControlKind::Switched
            | ControlKind::Cleared
            | ControlKind::ContextReset
            | ControlKind::Stopped(_) => self.park = Known(None),
            _ => {}
        }
    }

    fn consume(&mut self, row: ControlRow<'_>, metadata: &EventMetadata) -> Result<()> {
        use crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON;
        use ControlKnowledge::{Indeterminate, Known};

        if row.skipped_legacy_replay
            && metadata.host_action
            && matches!(self.park, Known(Some(park)) if park.legacy_unqualified)
        {
            self.park = Known(None);
            self.interrupted_prompt = Known(None);
            self.interrupted_agent = Known(false);
            self.advance_budget(BudgetStep::Reset)?;
            return Ok(());
        }

        if metadata.native_autonomous.is_some() {
            match row.effect {
                ControlEffect::AutonomousStarted => self.autonomous_open = Known(true),
                ControlEffect::AutonomousEnded => {
                    if self.autonomous_limit_parked() {
                        self.park = Known(None);
                        self.interrupted_agent = Known(false);
                    }
                    self.autonomous_open = Known(false);
                }
                ControlEffect::Indeterminate => self.autonomous_open = Indeterminate,
                _ => {}
            }
            return Ok(());
        }
        if row.effect == ControlEffect::Indeterminate {
            match row.kind {
                ControlKind::Quota => {
                    self.park = Indeterminate;
                    self.interrupted_agent = Indeterminate;
                }
                ControlKind::Diagnostic | ControlKind::Stopped(_) => {
                    self.park = Indeterminate;
                    self.main_open = Indeterminate;
                    self.agent_open = Indeterminate;
                    self.stopped_through = Indeterminate;
                    self.unsuccessful_main = Indeterminate;
                    self.interrupted_prompt = Indeterminate;
                    self.interrupted_agent = Indeterminate;
                    if !matches!(row.kind, ControlKind::Stopped("rate_limited")) {
                        self.unknown_budget();
                    }
                }
                ControlKind::StartupError => {
                    self.unknown_budget();
                    if row.startup_channel_loss {
                        self.main_open = Indeterminate;
                        self.agent_open = Indeterminate;
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        if row.effect == ControlEffect::Historical {
            if metadata.scope == EventScope::LegacyUnqualified {
                self.consume_legacy_quota(row);
            }
            return Ok(());
        }
        match row.kind {
            ControlKind::Prompt | ControlKind::DiffPrompt => {
                if !metadata.host_action {
                    return Ok(());
                }
                self.latest_prompt = Known(Some(row.seq));
                self.park = Known(None);
                self.unsuccessful_main = Known(false);
                if matches!(row.kind, ControlKind::Prompt) {
                    self.advance_budget(BudgetStep::Spend)?;
                }
            }
            ControlKind::Admission => {
                self.agent_open = Known(true);
                if metadata.operation.is_none() {
                    return Ok(());
                }
                self.operation_prompt = self.latest_prompt;
                self.main_open = Known(true);
                self.unsuccessful_main = Known(false);
                self.park = Known(None);
                self.agent_work = false;
            }
            ControlKind::TurnStart if metadata.observes_native_idle_boundary() => {
                self.agent_open = Known(true);
            }
            ControlKind::AgentWork => {
                self.agent_open = Known(true);
                if row.owner_before.is_some()
                    && metadata.operation.map(|operation| operation.correlation) == row.owner_before
                {
                    self.agent_work = true;
                }
            }
            ControlKind::Quota => {
                let quota = QuotaAnchor {
                    seq: row.seq,
                    created_at_ms: row.created_at_ms,
                };
                self.last_quota = Some(quota);
                let repaired_idle = metadata.legacy_idle_quota == Some(LegacyIdleQuota::HostPark)
                    || metadata.autonomous_rate_limit.is_some();
                self.park = Known(Some(ParkAnchor {
                    seq: row.seq,
                    quota: Some(quota),
                    recorded_at_ms: row.created_at_ms,
                    repaired_idle,
                    legacy_unqualified: false,
                    cap_reached: false,
                    last_resume_attempt_ms: None,
                }));
                // A host repair records an agent continuation, never a user prompt replay.
                if repaired_idle || metadata.observes_native_idle_boundary() {
                    self.interrupted_prompt = Known(None);
                    self.interrupted_agent = Known(true);
                    return Ok(());
                }
                // A qualified quota may be the last durable frame before a crash.
                // It describes the work that was interrupted, not a completed stop.
                self.interrupted_agent = match (self.main_open, self.operation_prompt) {
                    (Known(true), Known(None)) => Known(self.agent_work),
                    (Known(false), _) | (_, Known(Some(_))) => Known(false),
                    _ => Indeterminate,
                };
            }
            ControlKind::Diagnostic => {
                if row.effect == ControlEffect::Refusal
                    && row.owner_before.is_some()
                    && metadata.operation.map(|operation| operation.correlation) == row.owner_before
                {
                    self.main_open = Known(false);
                }
                if matches!(row.effect, ControlEffect::Outcome) {
                    self.main_open = Known(false);
                    self.unsuccessful_main = Known(true);
                    self.park = Known(None);
                    self.advance_budget(BudgetStep::Reset)?;
                }
            }
            ControlKind::Stopped(reason) => {
                if reason == "rate_limited"
                    && metadata.host_action
                    && self.autonomous_limit_parked()
                {
                    self.autonomous_open = Known(false);
                    self.stopped_through = Known(row.seq);
                    return Ok(());
                }
                if row.effect == ControlEffect::Refusal {
                    return Ok(());
                }
                let cap = reason == RATE_LIMIT_EXHAUSTED_RETRIES_REASON;
                let keeps_legacy_park = reason == super::rate_limit::LEGACY_QUOTA_RESTART_STOP
                    && metadata.host_action
                    && matches!(self.park, Known(Some(park)) if park.legacy_unqualified);
                if reason == "rate_limited" || cap || keeps_legacy_park {
                    let mut park = match self.park {
                        Known(Some(park)) => park,
                        _ => ParkAnchor {
                            seq: row.seq,
                            quota: None,
                            recorded_at_ms: row.created_at_ms,
                            repaired_idle: false,
                            legacy_unqualified: false,
                            cap_reached: false,
                            last_resume_attempt_ms: None,
                        },
                    };
                    if cap {
                        park.seq = row.seq;
                        park.cap_reached = true;
                    }
                    self.park = Known(Some(park));
                    if park.repaired_idle || metadata.observes_native_idle_boundary() {
                        self.interrupted_prompt = Known(None);
                        self.interrupted_agent = Known(true);
                    } else {
                        self.interrupted_prompt = self.operation_prompt;
                        self.interrupted_agent = match self.operation_prompt {
                            Known(None) => Known(self.agent_work),
                            Known(Some(_)) => Known(false),
                            Indeterminate => Indeterminate,
                        };
                    }
                } else {
                    self.park = Known(None);
                    self.interrupted_prompt = Known(None);
                    self.interrupted_agent = Known(false);
                    if self.latest_prompt == self.operation_prompt {
                        self.latest_prompt = Known(None);
                    }
                }
                self.main_open = Known(false);
                self.agent_open = Known(false);
                if metadata.host_action
                    && matches!(reason, "orphaned_at_restart" | "runner_protocol_upgraded")
                {
                    self.autonomous_open = Known(false);
                }
                if self.autonomous_open == Known(false) {
                    self.stopped_through = Known(row.seq);
                }
                self.unsuccessful_main = Known(
                    matches!(reason, "prompt_failed" | "prompt_rejected" | "rate_limited") || cap,
                );
                if reason != "rate_limited" && row.effect != ControlEffect::Companion {
                    self.advance_budget(BudgetStep::Reset)?;
                }
            }
            ControlKind::Switched | ControlKind::Cleared | ControlKind::ContextReset => {
                self.latest_prompt = Known(None);
                self.operation_prompt = Known(None);
                self.agent_work = false;
                self.park = Known(None);
                self.interrupted_prompt = Known(None);
                self.interrupted_agent = Known(false);
                self.main_open = Known(false);
                self.agent_open = Known(false);
                self.autonomous_open = Known(false);
                self.stopped_through = Known(row.seq);
                self.unsuccessful_main = Known(false);
                if matches!(row.kind, ControlKind::Switched) {
                    self.advance_budget(BudgetStep::Reset)?;
                }
            }
            ControlKind::Unavailable { channel_loss: true } => {
                self.advance_budget(BudgetStep::Disarm)?;
                self.main_open = Known(false);
                self.agent_open = Indeterminate;
            }
            ControlKind::StartupError => {
                self.advance_budget(BudgetStep::Disarm)?;
                if row.startup_channel_loss {
                    self.main_open = Known(false);
                    self.agent_open = Indeterminate;
                }
            }
            ControlKind::Resumed { manual } => match self.park {
                Known(Some(mut park)) => {
                    park.last_resume_attempt_ms = Some(row.created_at_ms);
                    self.park = Known(Some(park));
                    self.advance_budget(if manual || park.legacy_unqualified {
                        BudgetStep::Disarm
                    } else {
                        BudgetStep::Arm
                    })?;
                }
                Known(None) => {}
                Indeterminate => self.unknown_budget(),
            },
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ControlCursor {
    pub(super) seq: u64,
    pub(super) projection: ControlProjection,
    effects: OperationEffects,
    empty_without_budget: bool,
}

impl ControlCursor {
    pub(super) fn load(
        conn: &Connection,
        schema: &crate::events::Schema,
        session_id: &str,
    ) -> Result<Self> {
        use rusqlite::OptionalExtension;
        use ControlKnowledge::Known;

        let highest: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM acp_events WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?;
        let seq = u64::try_from(highest.unwrap_or(0)).context("negative ACP journal frontier")?;
        let durable: Option<(i64, i64, i64)> = conn
            .query_row(
                &format!(
                    "SELECT spent, armed, known FROM {} WHERE session_id = ?1",
                    schema.rate_limit_budgets_table()
                ),
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((spent, armed, known)) = durable {
            anyhow::ensure!(
                spent >= 0 && matches!(armed, 0 | 1) && matches!(known, 0 | 1),
                "invalid durable rate-limit budget"
            );
        }
        let mut from = seq;
        {
            let mut expected = highest.unwrap_or(0);
            let mut statement = conn.prepare_cached(
                "SELECT seq FROM acp_events WHERE session_id = ?1 ORDER BY seq DESC",
            )?;
            let mut rows = statement.query([session_id])?;
            while let Some(row) = rows.next()? {
                let retained: i64 = row.get(0)?;
                if retained != expected {
                    break;
                }
                from = u64::try_from(retained).context("negative ACP retained sequence")?;
                expected -= 1;
            }
        }
        let (retained_frontier, autonomous) =
            super::EventStore::retained_publication_state(conn, session_id)?;
        let empty = highest.is_none() && durable.is_none() && retained_frontier == 0;
        let mut cursor = Self {
            seq,
            projection: ControlProjection::new(empty),
            effects: OperationEffects::default(),
            empty_without_budget: empty,
        };
        // Complete history can establish the initial absence of a park, but
        // never turn an ambiguous historical quota observation into clearance.
        let mut clear_from_start = from == 1 && retained_frontier <= seq;
        if let Some(fact) = autonomous.as_ref().filter(|fact| fact.started < from) {
            cursor.projection.autonomous_open = fact.activity_before(from);
            cursor.effects.restore_autonomous(
                &fact.identity,
                cursor.projection.autonomous_open != Known(false),
            );
        }
        let projection = &mut cursor.projection;
        scan_controls(
            conn,
            session_id,
            from,
            &mut cursor.effects,
            |row, metadata| {
                use crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON;
                clear_from_start &= !matches!(
                    row.kind,
                    ControlKind::Quota
                        | ControlKind::Resumed { .. }
                        | ControlKind::Stopped(
                            "rate_limited" | RATE_LIMIT_EXHAUSTED_RETRIES_REASON
                        )
                ) && !(row.effect == ControlEffect::Indeterminate
                    && matches!(row.kind, ControlKind::Diagnostic | ControlKind::Stopped(_)));
                projection.consume(row, metadata)
            },
        )?;
        if clear_from_start && matches!(projection.park, ControlKnowledge::Indeterminate) {
            projection.park = Known(None);
        }
        if let Some(fact) = autonomous {
            cursor.projection.autonomous_open = fact.activity();
            cursor
                .effects
                .restore_autonomous(&fact.identity, fact.activity() != Known(false));
            cursor.seq = cursor.seq.max(fact.frontier());
        }
        cursor.seq = cursor.seq.max(retained_frontier);
        cursor.projection.budget = match durable {
            Some((spent, armed, 1)) => Known(Budget {
                spent,
                armed: armed == 1,
            }),
            _ => ControlKnowledge::Indeterminate,
        };
        Ok(cursor)
    }

    pub(super) fn initialize_first_append_budget(&mut self, seq: u64) {
        if self.empty_without_budget && seq == 1 {
            self.projection.budget = ControlKnowledge::Known(Budget {
                spent: 0,
                armed: false,
            });
        }
    }

    pub(super) fn apply(
        &mut self,
        seq: u64,
        created_at_ms: i64,
        event: &crate::acp::state::Event,
        metadata: &EventMetadata,
    ) -> Result<()> {
        anyhow::ensure!(
            seq > self.seq,
            "ACP control append is not beyond its journal frontier"
        );
        if seq != self.seq + 1 {
            self.projection = ControlProjection {
                budget: self.projection.budget,
                ..ControlProjection::new(false)
            };
            self.effects = OperationEffects::default();
        }
        let kind = ControlKind::from_event(event);
        let owner_before = self.effects.active();
        let effect = self.effects.apply(kind, metadata);
        let startup_channel_loss = matches!(event,
            crate::acp::state::Event::AgentStartupError { native_subject: Some(subject), .. }
                if matches!(subject.kind, NativeSubjectEvent::ChannelUnavailable(known)
                    if known.source.is_channel_loss()));
        self.projection.consume(
            ControlRow {
                seq,
                created_at_ms,
                kind,
                owner_before,
                effect,
                startup_channel_loss,
                skipped_legacy_replay: matches!(event,
                    crate::acp::state::Event::SessionNotice { key: Some(key), .. }
                        if key == super::rate_limit::LEGACY_REPLAY_SKIPPED_NOTICE),
            },
            metadata,
        )?;
        self.seq = seq;
        self.empty_without_budget = false;
        Ok(())
    }
}

impl super::EventStore {
    pub fn validate_budget_knowledge(conn: &Connection) -> Result<()> {
        use rusqlite::OptionalExtension;
        let column: Option<(String, i64)> = conn
            .query_row(
                "SELECT type, \"notnull\" FROM pragma_table_info('acp_rate_limit_budgets')
             WHERE name = 'known'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        anyhow::ensure!(
            column.is_some_and(
                |(kind, required)| kind.eq_ignore_ascii_case("INTEGER") && required == 1
            ),
            "ACP budget knowledge schema is missing"
        );
        let invalid: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM acp_rate_limit_budgets
             WHERE typeof(spent) != 'integer' OR spent < 0
                OR typeof(armed) != 'integer' OR armed NOT IN (0,1)
                OR typeof(known) != 'integer' OR known NOT IN (0,1))",
            [],
            |row| row.get(0),
        )?;
        anyhow::ensure!(!invalid, "invalid durable rate-limit budget");
        Ok(())
    }

    pub(super) fn with_control_snapshot<T>(
        &self,
        session_id: &str,
        read: impl FnOnce(&Connection, &ControlCursor) -> Result<T>,
    ) -> Result<T> {
        self.control_cache.with_control(session_id, |cached| {
            let conn = self.reader();
            let tx = conn.unchecked_transaction()?;
            let cursor = match *cached {
                Some(cursor) => {
                    let latest = super::EventStore::highest_seq_in_snapshot(&tx, session_id)?;
                    if latest == cursor.seq {
                        cursor
                    } else {
                        ControlCursor::load(&tx, &self.schema, session_id)?
                    }
                }
                None => ControlCursor::load(&tx, &self.schema, session_id)?,
            };
            let result = read(&tx, &cursor)?;
            *cached = Some(cursor);
            Ok(result)
        })
    }

    pub(super) fn append_controlled(
        &self,
        session_id: &str,
        seq: u64,
        event: &crate::acp::state::Event,
        metadata: &EventMetadata,
        created_at_ms: i64,
        insert: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<super::RecordDisposition>,
    ) -> Result<(super::RecordDisposition, crate::time::Timestamp)> {
        self.append_controlled_with_commit(
            session_id,
            seq,
            event,
            metadata,
            created_at_ms,
            (insert, None::<fn(rusqlite::Transaction<'_>) -> Result<()>>),
        )
    }

    pub(super) fn append_controlled_with_commit(
        &self,
        session_id: &str,
        seq: u64,
        event: &crate::acp::state::Event,
        metadata: &EventMetadata,
        created_at_ms: i64,
        (insert, startup_commit): (
            impl FnOnce(&rusqlite::Transaction<'_>) -> Result<super::RecordDisposition>,
            Option<impl FnOnce(rusqlite::Transaction<'_>) -> Result<()>>,
        ),
    ) -> Result<(super::RecordDisposition, crate::time::Timestamp)> {
        self.control_cache.with_control(session_id, |cached| {
            let mut conn = self.conn();
            let claimed = startup_commit.is_some();
            let pre_insert_failure = |error: anyhow::Error| {
                if claimed {
                    error.context(StartupAppendNotCommitted)
                } else {
                    error
                }
            };
            // BEGIN and the preparatory reads cannot have written the proposed event.
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| pre_insert_failure(error.into()))?;
            if claimed {
                let durable = Self::highest_seq_in_snapshot(&tx, session_id)
                    .map_err(pre_insert_failure)?;
                if durable.checked_add(1) != Some(seq) {
                    return Err(super::RetryFrontierMismatch(durable).into());
                }
            }
            let mut next = match *cached {
                Some(cursor) => cursor,
                None => ControlCursor::load(&tx, &self.schema, session_id)
                    .map_err(pre_insert_failure)?,
            };
            let before = next.projection.budget;
            if metadata.legacy_idle_quota == Some(LegacyIdleQuota::HostPark) {
                use ControlKnowledge::Known;
                anyhow::ensure!(
                    next.seq.checked_add(1) == Some(seq)
                        && next.effects.active().is_none()
                        && next.projection.main_open == Known(false)
                        && next.projection.autonomous_open == Known(false)
                        && matches!(next.projection.park, Known(None)),
                    "legacy idle quota no longer belongs to a closed Native prompt window"
                );
            }
            if let Some(identity) = metadata.autonomous_rate_limit.as_deref() {
                use ControlKnowledge::Known;
                anyhow::ensure!(
                    next.seq.checked_add(1) == Some(seq)
                        && next.projection.main_open == Known(false)
                        && next.projection.autonomous_open == Known(true)
                        && Self::autonomous_commit(&tx, session_id)
                            .map_err(pre_insert_failure)?
                            .is_some_and(|run| {
                                run.identity.as_ref() == identity && run.activity() == Known(true)
                            }),
                    "autonomous quota no longer belongs to the active Native run"
                );
            }
            let insertion = match insert(&tx) {
                Ok(super::RecordDisposition::Existing { .. }) if claimed => {
                    anyhow::bail!("claimed startup slot was not inserted");
                }
                result => result,
            };
            let prepared = insertion.and_then(|recorded| {
                if recorded == super::RecordDisposition::Inserted {
                    next.initialize_first_append_budget(seq);
                    super::wakeups::track_waits(&tx, session_id, seq, event, created_at_ms)?;
                    if let crate::acp::state::Event::WorkflowRunProgress { run_id, .. } = event {
                        super::replace_run_progress(&tx, &self.schema, session_id, run_id)?;
                    }
                    if self.max_events_per_session == 0 {
                        super::transcript_grouping::record(&tx, session_id, seq, event, metadata)?;
                    }
                    let retires_limited_run =
                        matches!(event, crate::acp::state::Event::Stopped { reason, .. } if reason == "rate_limited")
                            && metadata.host_action
                            && next.projection.autonomous_limit_parked();
                    Self::record_autonomous_boundary(
                        &tx,
                        session_id,
                        seq,
                        event,
                        metadata,
                        retires_limited_run,
                    )?;
                    if next.seq.checked_add(1) == Some(seq) {
                        next.apply(seq, created_at_ms, event, metadata)?;
                    } else {
                        next = ControlCursor::load(&tx, &self.schema, session_id)?;
                    }
                    if before != next.projection.budget {
                        Self::write_control_budget(&tx, session_id, next.projection.budget)?;
                    }
                }
                let stored_ms = match recorded {
                    super::RecordDisposition::Inserted => created_at_ms,
                    super::RecordDisposition::Existing { seq } => tx
                        .query_row(
                            "SELECT created_at FROM acp_events WHERE session_id=?1 AND seq=?2",
                            params![session_id, i64::try_from(seq)?],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?
                        .unwrap_or(created_at_ms),
                };
                let recorded_at = crate::time::Timestamp::from_millis(stored_ms)
                    .context("invalid event recording time")?;
                Ok((recorded, recorded_at))
            });
            let (recorded, recorded_at) = match prepared {
                Err(error) if claimed => {
                    // COMMIT has not been attempted. Autocommit here means SQLite
                    // already rolled back, e.g. after a trigger's RAISE(ROLLBACK).
                    if !tx.is_autocommit() {
                        tx.rollback().with_context(|| {
                            format!("rolling back failed startup append: {error:#}")
                        })?;
                    }
                    return Err(error.context(StartupAppendNotCommitted));
                }
                result => result?,
            };
            if let Some(commit) = startup_commit {
                // The callback checks ownership and attempts COMMIT. Neither a
                // refusal nor an unacknowledged commit proves a retryable append failure.
                commit(tx)?;
            } else {
                tx.commit()?;
            }
            *cached = Some(next);
            if recorded == super::RecordDisposition::Inserted {
        let pruned = crate::events::prune_retention(
            &conn,
            &self.schema,
            session_id,
            self.max_events_per_session,
            super::RETENTION_PINNED_EVENT_DISCRIMINANTS,
        );
        // A rung summarizes events a prune may have removed.
        if pruned > 0 {
            if let Err(e) = super::transcript_checkpoint::delete(&conn, session_id) {
                tracing::warn!(target: "acp.event_store", session = %session_id, "delete transcript checkpoints: {e}");
            }
        }
        if self.max_events_per_session != 0 && seq.is_multiple_of(super::COMPLETED_WORK_SWEEP_INTERVAL) {
            if let Some(cutoff) = crate::events::retention_cutoff(
                &conn,
                &self.schema,
                session_id,
                self.max_events_per_session,
            ) {
                if let Err(e) = super::prune_completed_pairs(&conn, &self.schema, session_id, cutoff) {
                    tracing::warn!(target: "acp.event_store", "prune completed work {session_id}: {e:#}");
                }
                if let Err(e) = super::prune_superseded_turn_starts(&conn, &self.schema, session_id, cutoff) {
                    tracing::warn!(target: "acp.event_store", "prune superseded turn starts {session_id}: {e}");
                }
            }
        }
self.bump_revision();
            }
            Ok((recorded, recorded_at))
        })
    }

    fn write_control_budget(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
        budget: ControlKnowledge<Budget>,
    ) -> Result<()> {
        match budget {
            ControlKnowledge::Known(budget) => {
                tx.execute(
                    "INSERT INTO acp_rate_limit_budgets (session_id,spent,armed,known)
                     VALUES (?1,?2,?3,1) ON CONFLICT(session_id) DO UPDATE SET
                         spent=excluded.spent, armed=excluded.armed, known=1",
                    params![session_id, budget.spent, i64::from(budget.armed)],
                )?;
            }
            ControlKnowledge::Indeterminate => {
                tx.execute(
                    "UPDATE acp_rate_limit_budgets SET known=0 WHERE session_id=?1",
                    [session_id],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::event_store::{test_support::open_store, EventStore};
    use crate::acp::state::Event;
    use ControlKnowledge::{Indeterminate, Known};

    fn budget(store: &EventStore) -> Option<(i64, i64, i64)> {
        use rusqlite::OptionalExtension;
        store
            .conn()
            .query_row(
                "SELECT spent,armed,known FROM acp_rate_limit_budgets WHERE session_id='s'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .unwrap()
    }

    #[test]
    fn local_refusal_settles_only_its_admission_without_changing_budget() {
        use crate::acp::event_sender::EventScope;
        use crate::acp::protocol::AcpOperationMetadata;

        for known in [0, 1] {
            for case in ["matching", "foreign", "stale", "uncorrelated", "legacy"] {
                let (tmp, store) = open_store(0);
                let origin = crate::acp::state::NativeEventOrigin {
                    context: serde_json::from_value(serde_json::to_value([31u8; 32]).unwrap())
                        .unwrap(),
                    generation: 1,
                    attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4()))
                        .unwrap(),
                    producer: uuid::Uuid::new_v4(),
                    owner: None,
                };
                let first = NativeOperationCorrelation::new(None);
                let second = NativeOperationCorrelation::new(None);
                let qualified = |correlation| EventMetadata {
                    scope: EventScope::OperationCurrent,
                    native_origin: Some(origin),
                    operation: Some(AcpOperationMetadata {
                        correlation,
                        outcome: None,
                    }),
                    ..EventMetadata::history()
                };
                let diagnostic = Event::PromptRuntimeError {
                    message: "local admission denied".into(),
                    evidence: None,
                    native_subject: None,
                };
                let stopped = Event::Stopped {
                    reason: "prompt_failed".into(),
                    initiator: None,
                };
                store
                    .record("s", 1, &Event::ThinkingStarted, &qualified(first))
                    .unwrap();
                store.conn().execute(
                    "UPDATE acp_rate_limit_budgets SET spent=4,armed=1,known=?1 WHERE session_id='s'",
                    [known],
                ).unwrap();
                store.control_cache.forget("s");
                assert_eq!(store.has_in_flight_main_turn("s").unwrap(), Known(true));

                let mut seq = 2;
                if case == "stale" {
                    store
                        .record("s", seq, &diagnostic, &qualified(first))
                        .unwrap();
                    seq += 1;
                    store.record("s", seq, &stopped, &qualified(first)).unwrap();
                    seq += 1;
                    store
                        .record("s", seq, &Event::ThinkingStarted, &qualified(second))
                        .unwrap();
                    seq += 1;
                }
                let metadata = match case {
                    "foreign" => qualified(second),
                    "uncorrelated" => EventMetadata {
                        operation: None,
                        ..qualified(first)
                    },
                    "legacy" => EventMetadata::history(),
                    _ => qualified(first),
                };
                metadata.validate_for_event(&diagnostic).unwrap();
                metadata.validate_for_event(&stopped).unwrap();
                let expected = Known(case != "matching");
                let preserved_park = store.rate_limit_park_snapshot("s").unwrap().1;
                let preserved = store
                    .with_control_snapshot("s", |_, cursor| {
                        Ok((
                            cursor.projection.interrupted_prompt,
                            cursor.projection.interrupted_agent,
                            cursor.projection.unsuccessful_main,
                        ))
                    })
                    .unwrap();
                let assert_state = |store: &EventStore| {
                    assert_eq!(
                        store.has_in_flight_main_turn("s").unwrap(),
                        expected,
                        "{case}, known={known}"
                    );
                    assert_eq!(store.has_in_flight_turn("s").unwrap(), expected);
                    assert_eq!(
                        store.rate_limit_park_snapshot("s").unwrap().1,
                        preserved_park
                    );
                    assert_eq!(budget(store), Some((4, 1, known)));
                    assert_eq!(
                        store.rate_limit_redelivery_streak("s").unwrap(),
                        if known == 1 { Known(4) } else { Indeterminate }
                    );
                    store
                        .with_control_snapshot("s", |_, cursor| {
                            assert_eq!(
                                (
                                    cursor.projection.interrupted_prompt,
                                    cursor.projection.interrupted_agent,
                                    cursor.projection.unsuccessful_main,
                                ),
                                preserved
                            );
                            Ok(())
                        })
                        .unwrap();
                };
                store.record("s", seq, &diagnostic, &metadata).unwrap();
                assert_state(&store);
                store.record("s", seq + 1, &stopped, &metadata).unwrap();
                assert_state(&store);
                drop(store);
                let cold =
                    EventStore::open(&tmp.path().join("acp.db"), 0, Default::default()).unwrap();
                assert_state(&cold);
            }
        }
    }

    #[test]
    fn cold_startup_metadata_is_clear_only_with_complete_history() {
        for removed in [None, Some(1), Some(2), Some(0)] {
            let (tmp, store) = open_store(0);
            let metadata = Event::AvailableCommandsUpdated { commands: vec![] };
            for seq in 1..=3 {
                store
                    .record("s", seq, &metadata, &EventMetadata::history())
                    .unwrap();
            }
            if let Some(seq) = removed {
                store
                    .conn()
                    .execute(
                        "DELETE FROM acp_events WHERE session_id='s' AND (seq=?1 OR ?1=0)",
                        [seq],
                    )
                    .unwrap();
            }
            drop(store);
            let cold = EventStore::open(&tmp.path().join("acp.db"), 0, Default::default()).unwrap();
            let knowledge = cold.rate_limit_park("s").unwrap();
            assert!(
                match removed {
                    None => matches!(knowledge, Known(None)),
                    Some(_) => matches!(knowledge, Indeterminate),
                },
                "removed={removed:?}: {knowledge:?}"
            );
        }
    }

    #[test]
    fn missing_retained_rows_revoke_older_absence_not_durable_budget() {
        for (removed, new_input, append_gap, known_absence) in [
            (None, false, false, true),
            (Some(2), false, false, false),
            (Some(1), false, false, false),
            (Some(2), true, false, true),
            (None, false, true, false),
        ] {
            let (tmp, store) = open_store(0);
            let prompt = crate::acp::event_store::test_support::user_prompt("older input");
            store
                .record("s", 1, &prompt, &EventMetadata::host(&prompt))
                .unwrap();
            let metadata = Event::AvailableCommandsUpdated { commands: vec![] };
            store
                .record("s", 2, &metadata, &EventMetadata::history())
                .unwrap();
            store
                .record("s", 3, &metadata, &EventMetadata::history())
                .unwrap();
            {
                let conn = store.conn();
                conn.execute("UPDATE acp_rate_limit_budgets SET spent=4,armed=1,known=0 WHERE session_id='s'", []).unwrap();
                if let Some(seq) = removed {
                    conn.execute(
                        "DELETE FROM acp_events WHERE session_id='s' AND seq=?1",
                        [seq],
                    )
                    .unwrap();
                }
            }
            store.control_cache.forget("s");
            if new_input {
                store
                    .record("s", 4, &prompt, &EventMetadata::host(&prompt))
                    .unwrap();
            }
            if append_gap {
                store
                    .record("s", 5, &metadata, &EventMetadata::history())
                    .unwrap();
                assert!(matches!(store.rate_limit_park("s").unwrap(), Indeterminate));
            }
            drop(store);
            let cold = EventStore::open(&tmp.path().join("acp.db"), 0, Default::default()).unwrap();
            match (known_absence, cold.rate_limit_park("s").unwrap()) {
                (true, Known(None)) | (false, Indeterminate) => {}
                (_, actual) => panic!("removed={removed:?}, new_input={new_input}: {actual:?}"),
            }
            assert_eq!(
                cold.rate_limit_redelivery_streak("s").unwrap(),
                Indeterminate
            );
            assert_eq!(budget(&cold), Some((4, 1, 0)));
        }
    }

    #[test]
    fn first_insert_initializes_only_a_truly_empty_history_without_budget() {
        for (prior, retained, expected) in [
            (None, false, Some((0, 0, 1))),
            (Some((7, 1, 1)), false, Some((7, 1, 1))),
            (Some((4, 1, 0)), false, Some((4, 1, 0))),
            (None, true, None),
        ] {
            let (_tmp, store) = open_store(0);
            {
                let conn = store.conn();
                if let Some((spent, armed, known)) = prior {
                    conn.execute(
                        "INSERT INTO acp_rate_limit_budgets VALUES('s',?1,?2,?3)",
                        params![spent, armed, known],
                    )
                    .unwrap();
                }
                if retained {
                    conn.execute(
                        "INSERT INTO acp_events (session_id,seq,event_json,created_at,discriminant,scope,qualification_json) VALUES('s',1,'{\"AvailableCommandsUpdated\":{\"commands\":[]}}',0,'AvailableCommandsUpdated',0,NULL)", [],
                    ).unwrap();
                }
            }
            let event = Event::AvailableCommandsUpdated { commands: vec![] };
            store
                .record(
                    "s",
                    if retained { 2 } else { 1 },
                    &event,
                    &EventMetadata::history(),
                )
                .unwrap();
            assert_eq!(budget(&store), expected);
            assert_eq!(
                store.rate_limit_redelivery_streak("s").unwrap(),
                match expected {
                    Some((spent, _, 1)) => Known(spent),
                    _ => Indeterminate,
                }
            );
        }
    }

    #[test]
    fn duplicate_and_rollback_cannot_restore_unknown_budget_knowledge() {
        let (_tmp, store) = open_store(0);
        let event = Event::AvailableCommandsUpdated { commands: vec![] };
        store
            .record("s", 1, &event, &EventMetadata::history())
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE acp_rate_limit_budgets SET spent=4,armed=1,known=0 WHERE session_id='s'",
                [],
            )
            .unwrap();
        store.control_cache.forget("s");
        assert_eq!(
            store
                .record("s", 1, &event, &EventMetadata::history())
                .unwrap(),
            crate::acp::event_store::RecordDisposition::Existing { seq: 1 }
        );
        assert_eq!(budget(&store), Some((4, 1, 0)));
        store.conn().execute_batch(
            "CREATE TEMP TRIGGER reject_budget BEFORE UPDATE ON acp_rate_limit_budgets BEGIN SELECT RAISE(ABORT,'budget fault'); END;",
        ).unwrap();
        let stop = Event::Stopped {
            reason: "explicit_stop".into(),
            initiator: None,
        };
        assert!(store
            .record("s", 2, &stop, &EventMetadata::host(&stop))
            .is_err());
        assert!(store.replay_from("s", 1).unwrap().is_empty());
        assert_eq!(budget(&store), Some((4, 1, 0)));
        assert_eq!(
            store.rate_limit_redelivery_streak("s").unwrap(),
            Indeterminate
        );
        store
            .conn()
            .execute_batch("DROP TRIGGER reject_budget")
            .unwrap();
        store
            .record("s", 2, &stop, &EventMetadata::host(&stop))
            .unwrap();
        assert_eq!(budget(&store), Some((0, 0, 1)));
        assert_eq!(store.rate_limit_redelivery_streak("s").unwrap(), Known(0));
    }
}
