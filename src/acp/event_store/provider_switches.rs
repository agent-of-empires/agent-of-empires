//! Provider-switch ledger. All writes use the event writer's connection/transaction.

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use super::EventStore;
use crate::acp::provider_switch::{
    ProviderSwitchAdmission, ProviderSwitchCommand, ProviderSwitchFence, ProviderSwitchInput,
    ProviderSwitchOutcome, ProviderSwitchOutcomeState, ProviderSwitchReason,
    ProviderSwitchRecordV1, ProviderSwitchRunner, ProviderSwitchValidationEvidence,
};
use crate::acp::state::Event;
use crate::time::Timestamp;

pub(super) const TABLE: &str = "acp_provider_switch_outcomes";

#[derive(Debug, thiserror::Error)]
#[error("provider switch id already belongs to different inputs")]
pub struct ProviderSwitchIdConflict;

#[derive(Debug, thiserror::Error)]
#[error("another provider switch is still starting for this session")]
pub struct ProviderSwitchInProgress;

pub(crate) fn ensure_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS acp_provider_switch_outcomes (
            switch_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            state TEXT NOT NULL,
            record_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_acp_provider_switch_outcomes_session
            ON acp_provider_switch_outcomes(session_id);",
    )
    .context("create provider switch outcome table")
}

fn incarnation(conn: &Connection) -> Result<String> {
    Ok(conn.query_row(
        "SELECT incarnation FROM acp_history_store WHERE id = 1",
        [],
        |row| row.get(0),
    )?)
}

fn read(
    conn: &Connection,
    session_id: &str,
    switch_id: &str,
) -> Result<Option<ProviderSwitchRecordV1>> {
    let json: Option<String> = conn.query_row(
        "SELECT record_json FROM acp_provider_switch_outcomes WHERE session_id = ?1 AND switch_id = ?2",
        params![session_id, switch_id],
        |row| row.get(0),
    ).optional()?;
    json.map(|json| decode(conn, &json)).transpose()
}

fn decode(conn: &Connection, json: &str) -> Result<ProviderSwitchRecordV1> {
    let record: ProviderSwitchRecordV1 =
        serde_json::from_str(json).context("decode provider switch outcome")?;
    ensure!(
        record.record_version == 1,
        "unsupported provider switch record version"
    );
    ensure!(
        record.database_incarnation == incarnation(conn)?,
        "provider switch database incarnation mismatch"
    );
    ensure!(
        record.requested_input_fingerprint.session_id == record.session_id
            && record.requested_input_fingerprint.provider == record.target_provider,
        "provider switch inputs mismatch"
    );
    ensure!(record.revision > 0, "invalid provider switch revision");
    if record.state == ProviderSwitchOutcomeState::Validated {
        let evidence = record
            .validation_evidence
            .as_ref()
            .context("validated provider switch lacks evidence")?;
        let candidate = record
            .candidate_prompt
            .as_ref()
            .context("validated provider switch lacks candidate")?;
        ensure!(
            record.committed
                && evidence.raw_stop_reason == "end_turn"
                && evidence.request_id == candidate.request_id
                && Some(evidence.native_session_id.as_str())
                    == record.previous_native_session_id.as_deref()
                && Some(evidence.native_session_id.as_str())
                    == record.assigned_native_session_id.as_deref()
                && candidate.native_session_id == evidence.native_session_id
                && candidate.origin.seq > 0
                && candidate.origin.seq < evidence.event_seq
                && candidate.turn.generation != 0
                && candidate.turn.ordinal != 0
                && evidence.runner_identity.pid != 0
                && evidence.runner_identity.generation != 0
                && record.bound_runner.as_ref() == Some(&evidence.runner_identity),
            "invalid provider switch validation evidence"
        );
    } else {
        ensure!(
            record.validation_evidence.is_none(),
            "unexpected provider switch validation evidence"
        );
    }
    Ok(record)
}

fn write(conn: &Connection, record: &ProviderSwitchRecordV1) -> Result<()> {
    let changed = conn.execute(
        "UPDATE acp_provider_switch_outcomes SET revision = ?3, state = ?4, record_json = ?5
            WHERE session_id = ?1 AND switch_id = ?2",
        params![
            record.session_id,
            record.switch_id,
            i64::try_from(record.revision)?,
            serde_json::to_value(record.state)?
                .as_str()
                .context("state name")?,
            serde_json::to_string(record)?
        ],
    )?;
    ensure!(
        changed == 1,
        "provider switch disappeared during transaction"
    );
    Ok(())
}

fn changed(record: &mut ProviderSwitchRecordV1) -> Result<()> {
    record.revision = record
        .revision
        .checked_add(1)
        .context("provider switch revision overflow")?;
    record.updated_at = Timestamp::now();
    Ok(())
}

fn finish(
    record: &mut ProviderSwitchRecordV1,
    state: ProviderSwitchOutcomeState,
    reason: ProviderSwitchReason,
) {
    record.state = state;
    record.reason = Some(reason);
    record.validation_evidence = None;
    record.candidate_prompt = None;
}

fn matches(record: &ProviderSwitchRecordV1, fence: &ProviderSwitchFence) -> bool {
    record.switch_id == fence.switch_id
        && record.session_id == fence.session_id
        && record.authorized_session_lifecycle_generation == fence.lifecycle_generation
        && record
            .bound_runner
            .as_ref()
            .is_some_and(|runner| runner.matches(fence.runner))
        && record.bound_attachment.as_ref() == Some(&fence.attachment)
}

fn all(conn: &Connection, session_id: Option<&str>) -> Result<Vec<ProviderSwitchRecordV1>> {
    let sql = if session_id.is_some() {
        "SELECT record_json FROM acp_provider_switch_outcomes WHERE session_id = ?1 ORDER BY rowid"
    } else {
        "SELECT record_json FROM acp_provider_switch_outcomes ORDER BY rowid"
    };
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(session_id), |row| {
        row.get::<_, String>(0)
    })?;
    rows.map(|row| decode(conn, &row?)).collect()
}

fn admit(
    conn: &Connection,
    admission: ProviderSwitchAdmission,
) -> Result<Option<ProviderSwitchOutcome>> {
    let prior: Option<(String, String)> = conn
        .query_row(
            "SELECT session_id, record_json FROM acp_provider_switch_outcomes WHERE switch_id = ?1",
            params![admission.switch_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((session_id, json)) = prior {
        let record = decode(conn, &json)?;
        if session_id != admission.session_id || record.target_provider != admission.target_provider
        {
            return Err(ProviderSwitchIdConflict.into());
        }
        // The second caller must read the winner's snapshot, never start a second worker.
        return Ok(None);
    }
    uuid::Uuid::parse_str(&admission.switch_id).context("invalid provider switch id")?;
    let starting: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM acp_provider_switch_outcomes WHERE session_id = ?1 AND state = 'switching')",
        params![admission.session_id], |row| row.get(0),
    )?;
    if starting {
        return Err(ProviderSwitchInProgress.into());
    }
    let now = Timestamp::now();
    let record = ProviderSwitchRecordV1 {
        record_version: 1,
        database_incarnation: incarnation(conn)?,
        switch_id: admission.switch_id,
        session_id: admission.session_id.clone(),
        source_profile: admission.source_profile,
        target_agent: admission.target_agent,
        target_provider: admission.target_provider.clone(),
        requested_input_fingerprint: ProviderSwitchInput {
            session_id: admission.session_id,
            provider: admission.target_provider,
        },
        previous_native_session_id: admission.previous_native_session_id,
        authorized_session_lifecycle_generation: admission.authorized_session_lifecycle_generation,
        bound_runner: None,
        bound_attachment: None,
        assigned_native_session_id: None,
        candidate_prompt: None,
        observed_startup_reset_seq: None,
        committed: false,
        state: ProviderSwitchOutcomeState::Switching,
        revision: 1,
        reason: Some(ProviderSwitchReason::AwaitingStart),
        validation_evidence: None,
        created_at: now,
        updated_at: now,
        successor_switch_id: None,
        cached_legacy_switch_response: None,
    };
    conn.execute(
        "INSERT INTO acp_provider_switch_outcomes(switch_id,session_id,revision,state,record_json) VALUES (?1,?2,?3,?4,?5)",
        params![record.switch_id, record.session_id, 1, "switching", serde_json::to_string(&record)?],
    )?;
    Ok(Some(record.outcome()))
}

impl EventStore {
    /// Check globally unique request inputs before mutable switch preconditions.
    pub fn provider_switch_lookup(
        &self,
        session_id: &str,
        switch_id: &str,
        provider: &str,
    ) -> Result<Option<ProviderSwitchRecordV1>> {
        let conn = self.reader();
        let json: Option<String> = conn
            .query_row(
                "SELECT record_json FROM acp_provider_switch_outcomes WHERE switch_id = ?1",
                params![switch_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = json else { return Ok(None) };
        let record = decode(&conn, &json)?;
        if record.session_id != session_id || record.target_provider != provider {
            return Err(ProviderSwitchIdConflict.into());
        }
        Ok(Some(record))
    }

    pub fn provider_switch_record(
        &self,
        session_id: &str,
        switch_id: &str,
    ) -> Result<Option<ProviderSwitchRecordV1>> {
        read(&self.reader(), session_id, switch_id)
    }

    pub fn provider_switch_outcome(
        &self,
        session_id: &str,
        switch_id: &str,
    ) -> Result<Option<ProviderSwitchOutcome>> {
        Ok(self
            .provider_switch_record(session_id, switch_id)?
            .map(|record| record.outcome()))
    }

    pub fn latest_provider_switch_outcome(
        &self,
        session_id: &str,
    ) -> Result<Option<ProviderSwitchOutcome>> {
        let conn = self.reader();
        let json: Option<String> = conn.query_row(
            "SELECT record_json FROM acp_provider_switch_outcomes WHERE session_id = ?1 ORDER BY rowid DESC LIMIT 1",
            params![session_id], |row| row.get(0),
        ).optional()?;
        json.map(|json| decode(&conn, &json).map(|record| record.outcome()))
            .transpose()
    }

    pub fn provider_switch_records(&self) -> Result<Vec<ProviderSwitchRecordV1>> {
        all(&self.reader(), None)
    }

    pub(crate) fn provider_switch_session_records(
        &self,
        session_id: &str,
    ) -> Result<Vec<ProviderSwitchRecordV1>> {
        all(&self.reader(), Some(session_id))
    }

    /// Only admission inserts a row; delayed updates after deletion are inert.
    pub(crate) fn provider_switch_command(
        &self,
        command: ProviderSwitchCommand,
    ) -> Result<Option<ProviderSwitchOutcome>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let outcome = match command {
            ProviderSwitchCommand::Admit(admission) => admit(&tx, admission)?,
            command => apply_command(&tx, command)?,
        };
        tx.commit()?;
        if outcome.is_some() {
            self.bump_revision();
        }
        Ok(outcome)
    }
}

fn apply_command(
    conn: &Connection,
    command: ProviderSwitchCommand,
) -> Result<Option<ProviderSwitchOutcome>> {
    let (session_id, switch_id) = match &command {
        ProviderSwitchCommand::Admit(_) => unreachable!("admission handled separately"),
        ProviderSwitchCommand::Bind { fence }
        | ProviderSwitchCommand::Commit { fence, .. }
        | ProviderSwitchCommand::Candidate { fence, .. }
        | ProviderSwitchCommand::InvalidateCandidate { fence, .. }
        | ProviderSwitchCommand::Interrupt { fence, .. }
        | ProviderSwitchCommand::Supersede { fence, .. }
        | ProviderSwitchCommand::RefusePrompt { fence, .. } => {
            (&fence.session_id, &fence.switch_id)
        }
        ProviderSwitchCommand::Fail {
            session_id,
            switch_id,
        }
        | ProviderSwitchCommand::Refuse {
            session_id,
            switch_id,
        }
        | ProviderSwitchCommand::Recover {
            session_id,
            switch_id,
            ..
        } => (session_id, switch_id),
    };
    let Some(mut record) = read(conn, session_id, switch_id)? else {
        return Ok(None);
    };
    if record.state.is_terminal() {
        return Ok(None);
    }
    match command {
        ProviderSwitchCommand::Admit(_) => unreachable!("admission handled separately"),
        ProviderSwitchCommand::Bind { fence } => {
            if record.state != ProviderSwitchOutcomeState::Switching
                || record.authorized_session_lifecycle_generation != fence.lifecycle_generation
            {
                return Ok(None);
            }
            let runner = ProviderSwitchRunner::from_identity(fence.runner)
                .context("provider switch runner identity unproven")?;
            uuid::Uuid::parse_str(&fence.attachment.daemon_run_id)
                .context("invalid daemon run id")?;
            ensure!(
                fence.attachment.lease_epoch != 0,
                "provider switch lease epoch unproven"
            );
            if record.bound_runner.is_some() {
                return Ok(None);
            }
            // Binding happens only after predecessor retirement and its ordered
            // evidence flush. Preparation failures before this leave it owned.
            for mut previous in all(conn, Some(&record.session_id))? {
                if previous.switch_id != record.switch_id
                    && previous.state == ProviderSwitchOutcomeState::Pending
                {
                    finish(
                        &mut previous,
                        ProviderSwitchOutcomeState::Superseded,
                        ProviderSwitchReason::SupersededBySwitch,
                    );
                    previous.successor_switch_id = Some(record.switch_id.clone());
                    changed(&mut previous)?;
                    write(conn, &previous)?;
                }
            }
            record.bound_runner = Some(runner);
            record.bound_attachment = Some(fence.attachment);
        }
        ProviderSwitchCommand::Commit {
            fence,
            cached_legacy_response,
        } => {
            if !matches(&record, &fence) || record.state != ProviderSwitchOutcomeState::Switching {
                return Ok(None);
            }
            record.committed = true;
            record.cached_legacy_switch_response = Some(cached_legacy_response);
            if record.observed_startup_reset_seq.is_some() {
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Reset,
                    ProviderSwitchReason::LoadRefused,
                );
            } else if record.assigned_native_session_id.is_some()
                && record.previous_native_session_id == record.assigned_native_session_id
            {
                record.state = ProviderSwitchOutcomeState::Pending;
                record.reason = Some(ProviderSwitchReason::AwaitingPrompt);
            } else {
                // Startup can succeed without a previously saved native conversation.
                // Preserve the committed startup response but don't infer context loss.
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Interrupted,
                    ProviderSwitchReason::EvidenceGap,
                );
            }
        }
        ProviderSwitchCommand::Fail { .. } => {
            if record.state != ProviderSwitchOutcomeState::Switching {
                return Ok(None);
            }
            finish(
                &mut record,
                ProviderSwitchOutcomeState::Failed,
                ProviderSwitchReason::SwitchFailed,
            );
        }
        ProviderSwitchCommand::Refuse { .. } => {
            if record.state != ProviderSwitchOutcomeState::Switching {
                return Ok(None);
            }
            finish(
                &mut record,
                ProviderSwitchOutcomeState::Refused,
                ProviderSwitchReason::LoadRefused,
            );
        }
        ProviderSwitchCommand::RefusePrompt { fence, request_id } => {
            if !matches(&record, &fence)
                || record.state != ProviderSwitchOutcomeState::Pending
                || record
                    .candidate_prompt
                    .as_ref()
                    .map(|candidate| candidate.request_id)
                    != Some(request_id)
            {
                return Ok(None);
            }
            finish(
                &mut record,
                ProviderSwitchOutcomeState::Refused,
                ProviderSwitchReason::ResumedSessionRefused,
            );
        }
        ProviderSwitchCommand::Candidate { fence, candidate } => {
            if !matches(&record, &fence)
                || record.state != ProviderSwitchOutcomeState::Pending
                || Some(candidate.native_session_id.as_str())
                    != record.previous_native_session_id.as_deref()
                || Some(candidate.native_session_id.as_str())
                    != record.assigned_native_session_id.as_deref()
                || candidate.origin.seq == 0
                || candidate.turn.ordinal == 0
                || candidate.turn.generation != fence.attachment.lease_epoch
            {
                return Ok(None);
            }
            if record.candidate_prompt.as_ref().is_some_and(|prior| {
                prior.request_id == candidate.request_id || prior.origin.seq >= candidate.origin.seq
            }) {
                return Ok(None);
            }
            record.candidate_prompt = Some(candidate);
            record.reason = Some(ProviderSwitchReason::AwaitingPrompt);
        }
        ProviderSwitchCommand::InvalidateCandidate { fence, request_id } => {
            if !matches(&record, &fence)
                || record.state != ProviderSwitchOutcomeState::Pending
                || record.reason == Some(ProviderSwitchReason::PromptNotValidated)
                || record
                    .candidate_prompt
                    .as_ref()
                    .map(|candidate| candidate.request_id)
                    != Some(request_id)
            {
                return Ok(None);
            }
            record.reason = Some(ProviderSwitchReason::PromptNotValidated);
        }
        ProviderSwitchCommand::Interrupt { fence, reason } => {
            if !matches(&record, &fence) {
                return Ok(None);
            }
            ensure!(
                matches!(
                    reason,
                    ProviderSwitchReason::SessionStopped
                        | ProviderSwitchReason::WorkerReplaced
                        | ProviderSwitchReason::WorkerIdentityUnproven
                        | ProviderSwitchReason::EvidenceGap
                ),
                "invalid provider switch interruption reason"
            );
            finish(&mut record, ProviderSwitchOutcomeState::Interrupted, reason);
        }
        ProviderSwitchCommand::Supersede {
            fence,
            successor_switch_id,
        } => {
            if !matches(&record, &fence) {
                return Ok(None);
            }
            if let Some(successor_switch_id) = &successor_switch_id {
                uuid::Uuid::parse_str(successor_switch_id)
                    .context("invalid successor switch id")?;
            }
            finish(
                &mut record,
                ProviderSwitchOutcomeState::Superseded,
                ProviderSwitchReason::SupersededBySwitch,
            );
            record.successor_switch_id = successor_switch_id;
        }
        ProviderSwitchCommand::Recover {
            runner,
            attachment,
            native_session_id,
            lifecycle_generation,
            evidence_available,
            ..
        } => {
            if record.state == ProviderSwitchOutcomeState::Switching {
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Interrupted,
                    ProviderSwitchReason::DaemonRestartDuringSwitch,
                );
            } else if !runner.is_some_and(|runner| {
                record
                    .bound_runner
                    .as_ref()
                    .is_some_and(|bound| bound.matches(runner))
            }) || native_session_id.is_none()
                || native_session_id != record.assigned_native_session_id
                || native_session_id != record.previous_native_session_id
                || lifecycle_generation != Some(record.authorized_session_lifecycle_generation)
            {
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Interrupted,
                    ProviderSwitchReason::WorkerIdentityUnproven,
                );
            } else if !evidence_available
                || record.candidate_prompt.as_ref().is_some_and(|candidate| {
                    candidate.origin.seq == 0
                        || candidate.turn.generation == 0
                        || candidate.turn.ordinal == 0
                        || Some(&candidate.native_session_id) != native_session_id.as_ref()
                })
            {
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Interrupted,
                    ProviderSwitchReason::EvidenceGap,
                );
            } else {
                uuid::Uuid::parse_str(&attachment.daemon_run_id)
                    .context("invalid daemon run id")?;
                ensure!(
                    attachment.lease_epoch != 0,
                    "provider switch lease epoch unproven"
                );
                if record.bound_attachment.as_ref().is_some_and(|bound| {
                    bound.daemon_run_id == attachment.daemon_run_id
                        && bound.lease_epoch >= attachment.lease_epoch
                }) {
                    return Ok(None);
                }
                record.bound_attachment = Some(attachment);
            }
        }
    }
    changed(&mut record)?;
    write(conn, &record)?;
    Ok(Some(record.outcome()))
}

/// Invoked after an actual event INSERT and before that transaction commits.
/// Duplicate seqs and unbound/synthetic ingress cannot mint a witness.
pub(super) fn observe(
    conn: &Connection,
    session_id: &str,
    seq: u64,
    event: &Event,
    fence: &ProviderSwitchFence,
) -> Result<Option<ProviderSwitchOutcome>> {
    if session_id != fence.session_id
        || !matches!(
            event,
            Event::SessionContextReset { .. }
                | Event::AcpSessionAssigned { .. }
                | Event::SessionCleared
                | Event::RateLimit { .. }
                | Event::PromptRuntimeError { .. }
                | Event::CancelRequested { .. }
                | Event::PromptRejected { .. }
                | Event::Stopped { .. }
        )
    {
        return Ok(None);
    }
    let Some(mut record) = read(conn, session_id, &fence.switch_id)? else {
        return Ok(None);
    };
    if record.state.is_terminal() || !matches(&record, fence) {
        return Ok(None);
    }
    match event {
        Event::SessionContextReset { .. } => {
            if record.state == ProviderSwitchOutcomeState::Switching {
                if record.observed_startup_reset_seq.is_some() {
                    return Ok(None);
                }
                record.observed_startup_reset_seq = Some(seq);
            } else {
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Reset,
                    ProviderSwitchReason::ResumedSessionRefused,
                );
            }
        }
        Event::AcpSessionAssigned { acp_session_id, .. } => {
            if record.state == ProviderSwitchOutcomeState::Switching {
                if record.assigned_native_session_id.as_ref() == Some(acp_session_id) {
                    return Ok(None);
                }
                record.assigned_native_session_id = Some(acp_session_id.clone());
            } else if record.assigned_native_session_id.as_ref() != Some(acp_session_id) {
                finish(
                    &mut record,
                    ProviderSwitchOutcomeState::Interrupted,
                    ProviderSwitchReason::WorkerReplaced,
                );
            } else {
                return Ok(None);
            }
        }
        Event::SessionCleared if record.state == ProviderSwitchOutcomeState::Pending => {
            finish(
                &mut record,
                ProviderSwitchOutcomeState::Reset,
                ProviderSwitchReason::SessionCleared,
            );
        }
        Event::RateLimit { .. }
        | Event::PromptRuntimeError { .. }
        | Event::CancelRequested { .. }
        | Event::PromptRejected { .. }
            if record.state == ProviderSwitchOutcomeState::Pending
                && record.candidate_prompt.is_some() =>
        {
            if record.reason == Some(ProviderSwitchReason::PromptNotValidated) {
                return Ok(None);
            }
            record.reason = Some(ProviderSwitchReason::PromptNotValidated);
        }
        Event::Stopped {
            prompt_response, ..
        } if record.state == ProviderSwitchOutcomeState::Pending => {
            if let Some(response) = prompt_response {
                if let Some(candidate) = record.candidate_prompt.as_ref().filter(|candidate| {
                    candidate.request_id == response.request_id
                        && candidate.origin == response.origin
                        && candidate.turn == response.original_turn_identity
                        && candidate.native_session_id == response.native_session_id
                        && record.previous_native_session_id.as_ref()
                            == Some(&response.native_session_id)
                        && record.assigned_native_session_id.as_ref()
                            == Some(&response.native_session_id)
                        && candidate.origin.seq < seq
                        && record.reason != Some(ProviderSwitchReason::PromptNotValidated)
                }) {
                    if response.raw_stop_reason == "end_turn" {
                        record.validation_evidence = Some(ProviderSwitchValidationEvidence {
                            request_id: candidate.request_id,
                            native_session_id: response.native_session_id.clone(),
                            runner_identity: record.bound_runner.clone().context("bound runner")?,
                            raw_stop_reason: response.raw_stop_reason.clone(),
                            event_seq: seq,
                        });
                        record.state = ProviderSwitchOutcomeState::Validated;
                        record.reason = None;
                    } else {
                        record.reason = Some(ProviderSwitchReason::PromptNotValidated);
                    }
                } else {
                    return Ok(None);
                }
            } else if record.candidate_prompt.is_some()
                && record.reason != Some(ProviderSwitchReason::PromptNotValidated)
            {
                record.reason = Some(ProviderSwitchReason::PromptNotValidated);
            } else {
                return Ok(None);
            }
        }
        _ => return Ok(None),
    }
    changed(&mut record)?;
    write(conn, &record)?;
    Ok(Some(record.outcome()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::event_sender::{EventMetadata, EventScope};
    use crate::acp::provider_switch::{
        PromptCandidate, PromptResponseEvidence, PromptValidationKind, PromptValidationOrigin,
        ProviderSwitchAttachment,
    };
    use crate::acp::runner_lifecycle::RunnerIdentity;
    use crate::acp::state::{AcpState, Plan, PlanStep, PlanStepStatus, TurnIdentity};

    const FIRST: &str = "00000000-0000-4000-8000-000000000001";
    const SECOND: &str = "00000000-0000-4000-8000-000000000002";
    const THIRD: &str = "00000000-0000-4000-8000-000000000003";
    const DAEMON: &str = "00000000-0000-4000-8000-000000000004";

    fn runner(seed: u8) -> RunnerIdentity {
        RunnerIdentity {
            pid: 123,
            generation: 7,
            birth_fingerprint: Some(
                serde_json::from_value(serde_json::json!({
                    "boot": vec![1u8; 32], "process": vec![seed; 32],
                }))
                .unwrap(),
            ),
        }
    }

    fn fence(id: &str) -> ProviderSwitchFence {
        ProviderSwitchFence {
            switch_id: id.into(),
            session_id: "s".into(),
            runner: runner(2),
            attachment: ProviderSwitchAttachment {
                daemon_run_id: DAEMON.into(),
                lease_epoch: 9,
            },
            lifecycle_generation: 11,
        }
    }

    fn admission(id: &str) -> ProviderSwitchAdmission {
        ProviderSwitchAdmission {
            switch_id: id.into(),
            session_id: "s".into(),
            source_profile: "default".into(),
            target_agent: "claude".into(),
            target_provider: "vertex".into(),
            previous_native_session_id: Some("loaded".into()),
            authorized_session_lifecycle_generation: 11,
        }
    }

    fn candidate(request_id: i64, seq: u64) -> PromptCandidate {
        PromptCandidate {
            request_id,
            origin: PromptValidationOrigin {
                seq,
                kind: PromptValidationKind::User,
            },
            native_session_id: "loaded".into(),
            turn: TurnIdentity {
                generation: 9,
                ordinal: seq,
            },
        }
    }

    fn response(candidate: &PromptCandidate, stop_reason: &str) -> Event {
        Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
            prompt_response: Some(PromptResponseEvidence {
                request_id: candidate.request_id,
                native_session_id: candidate.native_session_id.clone(),
                original_turn_identity: candidate.turn,
                raw_stop_reason: stop_reason.into(),
                origin: candidate.origin,
            }),
        }
    }

    fn user_prompt() -> Event {
        Event::UserPromptSent {
            text: "a real user message".into(),
            attachments: Vec::new(),
            prompt_id: None,
            merged_prompt_ids: Vec::new(),
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::default(),
        }
    }

    fn command(store: &EventStore, command: ProviderSwitchCommand) -> ProviderSwitchOutcome {
        store.provider_switch_command(command).unwrap().unwrap()
    }

    /// One fenced append; returns the outcome it moved.
    fn fenced(
        store: &EventStore,
        seq: u64,
        event: &Event,
        fence: &ProviderSwitchFence,
    ) -> Result<Option<ProviderSwitchOutcome>> {
        store
            .record_with_provider_context("s", seq, event, &EventMetadata::history(), fence)
            .map(|(_, _, outcome)| outcome)
    }

    fn assigned(id: &str) -> Event {
        Event::AcpSessionAssigned {
            acp_session_id: id.into(),
            connection_ready: true,
            native_subject: None,
        }
    }

    fn start(store: &EventStore) -> ProviderSwitchFence {
        let fence = fence(FIRST);
        command(store, ProviderSwitchCommand::Admit(admission(FIRST)));
        command(
            store,
            ProviderSwitchCommand::Bind {
                fence: fence.clone(),
            },
        );
        fenced(store, 1, &assigned("loaded"), &fence).unwrap();
        let pending = command(
            store,
            ProviderSwitchCommand::Commit {
                fence: fence.clone(),
                cached_legacy_response: serde_json::json!({"provider":"vertex","context_reset":false}),
            },
        );
        assert_eq!(pending.state, ProviderSwitchOutcomeState::Pending);
        assert_eq!(pending.context_reset, None);
        fence
    }

    fn register(store: &EventStore, fence: &ProviderSwitchFence, candidate: &PromptCandidate) {
        store
            .record(
                "s",
                candidate.origin.seq,
                &user_prompt(),
                &EventMetadata::history(),
            )
            .unwrap();
        command(
            store,
            ProviderSwitchCommand::Candidate {
                fence: fence.clone(),
                candidate: candidate.clone(),
            },
        );
    }

    fn outcome(store: &EventStore, id: &str) -> ProviderSwitchOutcome {
        store.provider_switch_outcome("s", id).unwrap().unwrap()
    }

    #[test]
    fn confirmed_outcome_survives_pruning_reopen_and_plan_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        {
            let store = EventStore::open(&path, 1, Default::default()).unwrap();
            let fence = start(&store);
            let candidate = candidate(77, 2);
            register(&store, &fence, &candidate);
            fenced(&store, 3, &response(&candidate, "end_turn"), &fence).unwrap();
            let plan = Plan {
                plan_id: "retained-plan".into(),
                version: 1,
                steps: vec![PlanStep {
                    id: "step".into(),
                    title: "keep prior plan".into(),
                    detail: None,
                    status: PlanStepStatus::Pending,
                }],
            };
            store
                .record(
                    "s",
                    4,
                    &Event::PlanUpdated { plan: plan.clone() },
                    &EventMetadata::history(),
                )
                .unwrap();
            store
                .record(
                    "s",
                    5,
                    &Event::AgentMessageChunk {
                        text: "later".into(),
                        message_id: None,
                    },
                    &EventMetadata::history(),
                )
                .unwrap();
            assert!(!store
                .replay_from("s", 0)
                .unwrap()
                .iter()
                .any(|row| (2..=4).contains(&row.seq)));
            let mut state = AcpState::default();
            let current = EventMetadata {
                scope: EventScope::SessionCurrent,
                ..EventMetadata::history()
            };
            state
                .apply_scoped_event(4, &Event::PlanUpdated { plan }, &current)
                .unwrap();
            assert_eq!(
                store.write_checkpoint(
                    "s",
                    5,
                    crate::session::Status::Idle,
                    &state.to_checkpoint().unwrap()
                ),
                super::super::CheckpointWrite::Written
            );
        }
        let store = EventStore::open(&path, 1, Default::default()).unwrap();
        let validated = outcome(&store, FIRST);
        assert_eq!(validated.state, ProviderSwitchOutcomeState::Validated);
        assert_eq!(validated.context_reset, Some(false));
        assert_eq!(validated.validation.unwrap().evidence_seq, 3);
        let checkpoint = store.load_checkpoint("s").unwrap();
        assert_eq!(checkpoint.fold_version, crate::acp::state::FOLD_VERSION);
        let state = AcpState::from_checkpoint(&checkpoint.state_json).unwrap();
        assert_eq!(
            state.current_plan.unwrap().steps[0].title,
            "keep prior plan"
        );
    }

    #[test]
    fn event_and_outcome_commit_atomically_and_duplicate_evidence_is_inert() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let fence = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &fence, &candidate);
        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_outcome BEFORE UPDATE ON acp_provider_switch_outcomes
            BEGIN SELECT RAISE(ABORT, 'outcome unavailable'); END",
            )
            .unwrap();
        assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &fence).is_err());
        assert_eq!(store.highest_seq("s").unwrap(), 2);
        assert_eq!(
            outcome(&store, FIRST).state,
            ProviderSwitchOutcomeState::Pending
        );
        store
            .conn()
            .execute_batch("DROP TRIGGER reject_outcome")
            .unwrap();
        let updated = fenced(&store, 3, &response(&candidate, "end_turn"), &fence).unwrap();
        let updated = updated.unwrap();
        assert_eq!(updated.state, ProviderSwitchOutcomeState::Validated);
        assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &fence)
            .unwrap()
            .is_none());
        assert!(fenced(&store, 4, &response(&candidate, "end_turn"), &fence)
            .unwrap()
            .is_none());
        assert_eq!(outcome(&store, FIRST).revision, updated.revision);
    }

    #[test]
    fn completion_requires_persisted_candidate_and_every_exact_fence() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let fence = start(&store);
        let candidate = candidate(77, 2);
        assert!(fenced(&store, 2, &response(&candidate, "end_turn"), &fence)
            .unwrap()
            .is_none());
        let candidate = super::tests::candidate(77, 3);
        register(&store, &fence, &candidate);
        let mut wrong_pid = fence.clone();
        wrong_pid.runner.pid += 1;
        let mut wrong_generation = fence.clone();
        wrong_generation.runner.generation += 1;
        let mut missing_birth = fence.clone();
        missing_birth.runner.birth_fingerprint = None;
        let mut wrong_birth = fence.clone();
        wrong_birth.runner = runner(3);
        let mut wildcard_generation = fence.clone();
        wildcard_generation.runner.generation = 0;
        let mut wrong_epoch = fence.clone();
        wrong_epoch.attachment.lease_epoch += 1;
        let mut wrong_daemon = fence.clone();
        wrong_daemon.attachment.daemon_run_id = THIRD.into();
        let mut wrong_lifecycle = fence.clone();
        wrong_lifecycle.lifecycle_generation += 1;
        let mut wrong_switch = fence.clone();
        wrong_switch.switch_id = SECOND.into();
        for (index, foreign) in [
            wrong_pid,
            wrong_generation,
            missing_birth,
            wrong_birth,
            wildcard_generation,
            wrong_epoch,
            wrong_daemon,
            wrong_lifecycle,
            wrong_switch,
        ]
        .iter()
        .enumerate()
        {
            let event = response(&candidate, "end_turn");
            assert!(fenced(&store, index as u64 + 4, &event, foreign)
                .unwrap()
                .is_none());
            assert_eq!(
                outcome(&store, FIRST).state,
                ProviderSwitchOutcomeState::Pending
            );
        }
        let mut wrong_candidate = candidate.clone();
        wrong_candidate.request_id += 1;
        assert!(
            fenced(&store, 13, &response(&wrong_candidate, "end_turn"), &fence)
                .unwrap()
                .is_none()
        );
        wrong_candidate = candidate.clone();
        wrong_candidate.native_session_id = "foreign".into();
        assert!(
            fenced(&store, 14, &response(&wrong_candidate, "end_turn"), &fence)
                .unwrap()
                .is_none()
        );
        wrong_candidate = candidate.clone();
        wrong_candidate.turn.ordinal += 1;
        assert!(
            fenced(&store, 15, &response(&wrong_candidate, "end_turn"), &fence)
                .unwrap()
                .is_none()
        );
        let updated = fenced(&store, 16, &response(&candidate, "end_turn"), &fence).unwrap();
        assert_eq!(
            updated.unwrap().state,
            ProviderSwitchOutcomeState::Validated
        );
    }

    #[test]
    fn non_end_turn_and_synthetic_completions_need_a_new_real_attempt() {
        for stop_reason in [
            None,
            Some(""),
            Some("unknown"),
            Some("cancelled"),
            Some("refusal"),
            Some("max_tokens"),
            Some("max_turn_requests"),
        ] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = start(&store);
            let candidate = candidate(77, 2);
            register(&store, &fence, &candidate);
            let event = stop_reason.map_or(
                Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                    prompt_response: None,
                },
                |reason| response(&candidate, reason),
            );
            fenced(&store, 3, &event, &fence).unwrap();
            let pending = outcome(&store, FIRST);
            assert_eq!(pending.state, ProviderSwitchOutcomeState::Pending);
            assert_eq!(
                pending.reason,
                Some(ProviderSwitchReason::PromptNotValidated)
            );
            assert!(store
                .provider_switch_command(ProviderSwitchCommand::Candidate {
                    fence: fence.clone(),
                    candidate: candidate.clone()
                })
                .unwrap()
                .is_none());
            assert!(fenced(&store, 4, &response(&candidate, "end_turn"), &fence)
                .unwrap()
                .is_none());
            let later = super::tests::candidate(78, 5);
            register(&store, &fence, &later);
            assert_eq!(
                fenced(&store, 6, &response(&later, "end_turn"), &fence)
                    .unwrap()
                    .unwrap()
                    .state,
                ProviderSwitchOutcomeState::Validated
            );
        }
    }

    #[test]
    fn ordered_error_rate_limit_and_cancel_disqualify_the_attempt() {
        for event in [
            Event::PromptRuntimeError {
                message: "failed".into(),
                evidence: None,
                native_subject: None,
            },
            Event::RateLimit {
                info: crate::acp::state::RateLimitInfo::undated(),
            },
            Event::CancelRequested {
                escalates_at: Timestamp::now(),
            },
            Event::PromptRejected {
                reason: "rejected".into(),
                text: "message".into(),
                attachments: Vec::new(),
            },
        ] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = start(&store);
            let candidate = candidate(77, 2);
            register(&store, &fence, &candidate);
            fenced(&store, 3, &event, &fence).unwrap();
            fenced(&store, 4, &response(&candidate, "end_turn"), &fence).unwrap();
            assert_eq!(
                outcome(&store, FIRST).reason,
                Some(ProviderSwitchReason::PromptNotValidated)
            );
            assert_eq!(
                outcome(&store, FIRST).state,
                ProviderSwitchOutcomeState::Pending
            );
        }
    }

    #[test]
    fn ephemeral_rejection_invalidates_only_the_exact_attempt_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        let store = EventStore::open(&path, 0, Default::default()).unwrap();
        let fence = start(&store);
        let first = candidate(77, 2);
        register(&store, &fence, &first);
        let before = outcome(&store, FIRST);
        let mut stale = fence.clone();
        stale.attachment.lease_epoch -= 1;
        for (fence, request_id) in [(stale, 77), (fence.clone(), 76)] {
            assert!(store
                .provider_switch_command(ProviderSwitchCommand::InvalidateCandidate {
                    fence,
                    request_id,
                })
                .unwrap()
                .is_none());
        }
        assert_eq!(outcome(&store, FIRST), before);
        let invalidate = ProviderSwitchCommand::InvalidateCandidate {
            fence: fence.clone(),
            request_id: 77,
        };
        let rejected = command(&store, invalidate.clone());
        assert_eq!(
            rejected.reason,
            Some(ProviderSwitchReason::PromptNotValidated)
        );
        assert!(store
            .provider_switch_command(invalidate.clone())
            .unwrap()
            .is_none());
        assert_eq!(
            store.highest_seq("s").unwrap(),
            2,
            "no public rate-limit event was emitted"
        );
        drop(store);

        let store = EventStore::open(&path, 0, Default::default()).unwrap();
        assert!(fenced(&store, 3, &response(&first, "end_turn"), &fence)
            .unwrap()
            .is_none());
        assert_eq!(outcome(&store, FIRST), rejected);
        let later = candidate(78, 4);
        register(&store, &fence, &later);
        assert!(store.provider_switch_command(invalidate).unwrap().is_none());
        let updated = fenced(&store, 5, &response(&later, "end_turn"), &fence).unwrap();
        assert_eq!(
            updated.unwrap().state,
            ProviderSwitchOutcomeState::Validated
        );
    }

    #[test]
    fn failed_preparation_preserves_prior_outcome_but_bound_successor_fences_it() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let first = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &first, &candidate);
        command(&store, ProviderSwitchCommand::Admit(admission(SECOND)));
        command(
            &store,
            ProviderSwitchCommand::Fail {
                session_id: "s".into(),
                switch_id: SECOND.into(),
            },
        );
        assert_eq!(
            outcome(&store, FIRST).state,
            ProviderSwitchOutcomeState::Pending
        );
        command(&store, ProviderSwitchCommand::Admit(admission(THIRD)));
        let mut third = fence(THIRD);
        third.runner = runner(4);
        third.attachment.lease_epoch = 10;
        command(&store, ProviderSwitchCommand::Bind { fence: third });
        let superseded = outcome(&store, FIRST);
        assert_eq!(superseded.state, ProviderSwitchOutcomeState::Superseded);
        assert_eq!(superseded.successor_switch_id.as_deref(), Some(THIRD));
        fenced(&store, 3, &response(&candidate, "end_turn"), &first).unwrap();
        assert_eq!(outcome(&store, FIRST).revision, superseded.revision);
        assert_eq!(
            outcome(&store, THIRD).state,
            ProviderSwitchOutcomeState::Switching
        );
    }

    #[test]
    fn agent_switch_supersedes_without_inventing_a_provider_operation_id() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let first = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &first, &candidate);
        let superseded = command(
            &store,
            ProviderSwitchCommand::Supersede {
                fence: first.clone(),
                successor_switch_id: None,
            },
        );
        assert_eq!(superseded.state, ProviderSwitchOutcomeState::Superseded);
        assert_eq!(
            superseded.reason,
            Some(ProviderSwitchReason::SupersededBySwitch)
        );
        assert_eq!(superseded.successor_switch_id, None);
        assert_eq!(superseded.context_reset, None);
        assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &first)
            .unwrap()
            .is_none());
        assert_eq!(outcome(&store, FIRST).revision, superseded.revision);
    }

    #[test]
    fn startup_reset_is_reported_only_after_commit_and_retained_reset_beats_interrupt() {
        for commit in [false, true] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = fence(FIRST);
            command(&store, ProviderSwitchCommand::Admit(admission(FIRST)));
            command(
                &store,
                ProviderSwitchCommand::Bind {
                    fence: fence.clone(),
                },
            );
            fenced(
                &store,
                1,
                &Event::SessionContextReset {
                    reason: "load refused".into(),
                },
                &fence,
            )
            .unwrap();
            assert_eq!(outcome(&store, FIRST).context_reset, None);
            fenced(&store, 2, &assigned("fresh"), &fence).unwrap();
            if commit {
                let reset = command(
                    &store,
                    ProviderSwitchCommand::Commit {
                        fence: fence.clone(),
                        cached_legacy_response: serde_json::json!({"context_reset":true}),
                    },
                );
                assert_eq!(reset.state, ProviderSwitchOutcomeState::Reset);
                assert_eq!(reset.reason, Some(ProviderSwitchReason::LoadRefused));
                assert_eq!(reset.context_reset, Some(true));
                assert!(store
                    .provider_switch_command(ProviderSwitchCommand::Interrupt {
                        fence,
                        reason: ProviderSwitchReason::WorkerReplaced
                    })
                    .unwrap()
                    .is_none());
                assert_eq!(outcome(&store, FIRST).revision, reset.revision);
            } else {
                let failed = command(
                    &store,
                    ProviderSwitchCommand::Fail {
                        session_id: "s".into(),
                        switch_id: FIRST.into(),
                    },
                );
                assert_eq!(failed.state, ProviderSwitchOutcomeState::Failed);
                assert_eq!(failed.context_reset, None);
                assert!(!failed.committed);
            }
        }
    }

    #[test]
    fn authoritative_reset_and_clear_beat_retirement_and_later_completion() {
        for (event, reason) in [
            (
                Event::SessionContextReset {
                    reason: "resumed session refused".into(),
                },
                ProviderSwitchReason::ResumedSessionRefused,
            ),
            (Event::SessionCleared, ProviderSwitchReason::SessionCleared),
        ] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = start(&store);
            let candidate = candidate(77, 2);
            register(&store, &fence, &candidate);
            let reset = fenced(&store, 3, &event, &fence).unwrap();
            let reset = reset.unwrap();
            assert_eq!(reset.state, ProviderSwitchOutcomeState::Reset);
            assert_eq!(reset.reason, Some(reason));
            assert_eq!(reset.context_reset, Some(true));
            assert!(store
                .provider_switch_command(ProviderSwitchCommand::Interrupt {
                    fence: fence.clone(),
                    reason: ProviderSwitchReason::WorkerReplaced,
                })
                .unwrap()
                .is_none());
            assert!(fenced(&store, 4, &response(&candidate, "end_turn"), &fence)
                .unwrap()
                .is_none());
            assert_eq!(outcome(&store, FIRST).revision, reset.revision);
        }
    }

    #[test]
    fn session_stop_is_unconfirmed_with_or_without_a_prompt() {
        for has_candidate in [false, true] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = start(&store);
            let candidate = candidate(77, 2);
            if has_candidate {
                register(&store, &fence, &candidate)
            }
            let interrupted = command(
                &store,
                ProviderSwitchCommand::Interrupt {
                    fence: fence.clone(),
                    reason: ProviderSwitchReason::SessionStopped,
                },
            );
            assert_eq!(interrupted.state, ProviderSwitchOutcomeState::Interrupted);
            assert_eq!(
                interrupted.reason,
                Some(ProviderSwitchReason::SessionStopped)
            );
            assert_eq!(interrupted.context_reset, None);
            assert!(interrupted.committed);
            assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &fence)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn startup_without_matching_native_assignment_preserves_legacy_commit_without_claiming_loss() {
        for previous in [None, Some("different".to_owned())] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = fence(FIRST);
            let mut admission = admission(FIRST);
            admission.previous_native_session_id = previous;
            command(&store, ProviderSwitchCommand::Admit(admission));
            command(
                &store,
                ProviderSwitchCommand::Bind {
                    fence: fence.clone(),
                },
            );
            fenced(&store, 1, &assigned("fresh"), &fence).unwrap();
            let legacy = serde_json::json!({"provider":"vertex", "context_reset":false});
            let outcome = command(
                &store,
                ProviderSwitchCommand::Commit {
                    fence,
                    cached_legacy_response: legacy.clone(),
                },
            );
            assert_eq!(outcome.state, ProviderSwitchOutcomeState::Interrupted);
            assert!(outcome.committed);
            assert_eq!(outcome.reason, Some(ProviderSwitchReason::EvidenceGap));
            assert_eq!(outcome.context_reset, None);
            assert_eq!(
                store
                    .provider_switch_record("s", FIRST)
                    .unwrap()
                    .unwrap()
                    .cached_legacy_switch_response,
                Some(legacy)
            );
        }
    }

    #[test]
    fn recovery_interrupts_malformed_candidate_instead_of_rebinding() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let old = start(&store);
        register(&store, &old, &candidate(77, 2));
        store.conn().execute(
            "UPDATE acp_provider_switch_outcomes SET record_json = json_set(record_json, '$.candidate_prompt.user_prompt_seq', 0) WHERE switch_id = ?1",
            params![FIRST],
        ).unwrap();
        let recovered = command(
            &store,
            ProviderSwitchCommand::Recover {
                session_id: "s".into(),
                switch_id: FIRST.into(),
                runner: Some(old.runner),
                attachment: ProviderSwitchAttachment {
                    daemon_run_id: THIRD.into(),
                    lease_epoch: 10,
                },
                native_session_id: Some("loaded".into()),
                lifecycle_generation: Some(old.lifecycle_generation),
                evidence_available: true,
            },
        );
        assert_eq!(recovered.state, ProviderSwitchOutcomeState::Interrupted);
        assert_eq!(recovered.reason, Some(ProviderSwitchReason::EvidenceGap));
    }

    #[test]
    fn same_runner_recovery_preserves_canonical_request_but_rejects_old_attachment() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let old = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &old, &candidate);
        let mut rebound = old.clone();
        rebound.attachment.daemon_run_id = THIRD.into();
        rebound.attachment.lease_epoch = 10;
        command(
            &store,
            ProviderSwitchCommand::Recover {
                session_id: "s".into(),
                switch_id: FIRST.into(),
                runner: Some(old.runner),
                attachment: rebound.attachment.clone(),
                native_session_id: Some("loaded".into()),
                lifecycle_generation: Some(old.lifecycle_generation),
                evidence_available: true,
            },
        );
        let mut stale_rebind = rebound.attachment.clone();
        stale_rebind.lease_epoch -= 1;
        assert!(store
            .provider_switch_command(ProviderSwitchCommand::Recover {
                session_id: "s".into(),
                switch_id: FIRST.into(),
                runner: Some(old.runner),
                attachment: stale_rebind,
                native_session_id: Some("loaded".into()),
                lifecycle_generation: Some(old.lifecycle_generation),
                evidence_available: true,
            })
            .unwrap()
            .is_none());
        assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &old)
            .unwrap()
            .is_none());
        let updated = fenced(&store, 4, &response(&candidate, "end_turn"), &rebound).unwrap();
        assert_eq!(
            updated.unwrap().state,
            ProviderSwitchOutcomeState::Validated
        );
    }

    #[test]
    fn restart_without_commit_identity_or_replay_is_conservatively_interrupted() {
        for mode in 0..6 {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = if mode == 0 {
                command(&store, ProviderSwitchCommand::Admit(admission(FIRST)));
                fence(FIRST)
            } else {
                start(&store)
            };
            let recovered = command(
                &store,
                ProviderSwitchCommand::Recover {
                    session_id: "s".into(),
                    switch_id: FIRST.into(),
                    runner: Some(if mode == 1 { runner(9) } else { fence.runner }),
                    attachment: fence.attachment,
                    native_session_id: Some(if mode == 2 { "different" } else { "loaded" }.into()),
                    lifecycle_generation: match mode {
                        4 => None,
                        5 => Some(12),
                        _ => Some(11),
                    },
                    evidence_available: mode != 3,
                },
            );
            assert_eq!(recovered.state, ProviderSwitchOutcomeState::Interrupted);
            assert_eq!(recovered.context_reset, None);
            assert_eq!(recovered.committed, mode != 0);
            assert_eq!(
                recovered.reason,
                Some(match mode {
                    0 => ProviderSwitchReason::DaemonRestartDuringSwitch,
                    3 => ProviderSwitchReason::EvidenceGap,
                    _ => ProviderSwitchReason::WorkerIdentityUnproven,
                })
            );
        }
    }

    #[test]
    fn idempotency_checks_global_inputs_without_superseding_or_revising() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let first = command(&store, ProviderSwitchCommand::Admit(admission(FIRST)));
        let duplicate = store
            .provider_switch_command(ProviderSwitchCommand::Admit(admission(FIRST)))
            .unwrap();
        assert!(
            duplicate.is_none(),
            "the retry does not acquire launch authority"
        );
        assert_eq!(outcome(&store, FIRST), first);
        assert!(store
            .provider_switch_lookup("s", FIRST, "vertex")
            .unwrap()
            .is_some());
        assert!(store
            .provider_switch_lookup("other", FIRST, "vertex")
            .unwrap_err()
            .is::<ProviderSwitchIdConflict>());
        assert!(store
            .provider_switch_lookup("s", FIRST, "other")
            .unwrap_err()
            .is::<ProviderSwitchIdConflict>());
        let mut different = admission(FIRST);
        different.target_provider = "other".into();
        assert!(store
            .provider_switch_command(ProviderSwitchCommand::Admit(different))
            .unwrap_err()
            .is::<ProviderSwitchIdConflict>());
        assert_eq!(
            store.latest_provider_switch_outcome("s").unwrap().unwrap(),
            first
        );
        assert!(store
            .provider_switch_command(ProviderSwitchCommand::Admit(admission(SECOND)))
            .unwrap_err()
            .is::<ProviderSwitchInProgress>());
        assert_eq!(
            store.latest_provider_switch_outcome("s").unwrap().unwrap(),
            first
        );
    }

    #[test]
    fn all_session_deletions_remove_ledger_without_recreation_from_delayed_updates() {
        for checked in [false, true] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let fence = start(&store);
            let candidate = candidate(77, 2);
            register(&store, &fence, &candidate);
            let mut other = admission(SECOND);
            other.session_id = "other".into();
            command(&store, ProviderSwitchCommand::Admit(other));
            if checked {
                store.delete_session_checked("s").unwrap()
            } else {
                store.delete_session("s")
            }
            assert!(store.provider_switch_outcome("s", FIRST).unwrap().is_none());
            assert!(store.latest_provider_switch_outcome("s").unwrap().is_none());
            assert!(store
                .provider_switch_command(ProviderSwitchCommand::Candidate {
                    fence: fence.clone(),
                    candidate: candidate.clone()
                })
                .unwrap()
                .is_none());
            assert!(store
                .provider_switch_command(ProviderSwitchCommand::Commit {
                    fence: fence.clone(),
                    cached_legacy_response: serde_json::Value::Null
                })
                .unwrap()
                .is_none());
            assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &fence)
                .unwrap()
                .is_none());
            assert!(store.provider_switch_outcome("s", FIRST).unwrap().is_none());
            assert!(store
                .provider_switch_outcome("other", SECOND)
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn deletion_failure_rolls_back_both_log_and_outcome() {
        for checked in [false, true] {
            for table in ["acp_events", TABLE] {
                let store = EventStore::temporary_for_test(0).unwrap();
                start(&store);
                store
                    .conn()
                    .execute_batch(&format!(
                        "CREATE TRIGGER reject_delete BEFORE DELETE ON {table}
                     BEGIN SELECT RAISE(ABORT, 'delete unavailable'); END",
                    ))
                    .unwrap();
                if checked {
                    assert!(store.delete_session_checked("s").is_err());
                } else {
                    store.delete_session("s");
                }
                assert_eq!(store.highest_seq("s").unwrap(), 1);
                assert_eq!(
                    outcome(&store, FIRST).state,
                    ProviderSwitchOutcomeState::Pending
                );
            }
        }
    }

    #[test]
    fn duplicate_event_seq_cannot_add_completion_evidence() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let fence = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &fence, &candidate);
        store
            .record("s", 3, &Event::ThinkingStarted, &EventMetadata::history())
            .unwrap();
        // The journal rejects a conflicting seq, so its evidence never lands.
        assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &fence).is_err());
        assert_eq!(
            outcome(&store, FIRST).state,
            ProviderSwitchOutcomeState::Pending
        );
        assert_eq!(
            fenced(&store, 4, &response(&candidate, "end_turn"), &fence)
                .unwrap()
                .unwrap()
                .state,
            ProviderSwitchOutcomeState::Validated
        );
    }

    #[test]
    fn a_load_refusal_ends_an_uncommitted_switch_as_refused() {
        let store = EventStore::temporary_for_test(0).unwrap();
        command(&store, ProviderSwitchCommand::Admit(admission(FIRST)));
        let refused = command(
            &store,
            ProviderSwitchCommand::Refuse {
                session_id: "s".into(),
                switch_id: FIRST.into(),
            },
        );
        assert_eq!(refused.state, ProviderSwitchOutcomeState::Refused);
        assert_eq!(refused.reason, Some(ProviderSwitchReason::LoadRefused));
        assert!(!refused.committed);
        assert_eq!(refused.context_reset, None);
    }

    #[test]
    fn a_first_prompt_refusal_ends_only_the_exact_pending_attempt() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let fence = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &fence, &candidate);
        let load_only = ProviderSwitchCommand::Refuse {
            session_id: "s".into(),
            switch_id: FIRST.into(),
        };
        let other_request = ProviderSwitchCommand::RefusePrompt {
            fence: fence.clone(),
            request_id: 76,
        };
        for inert in [load_only, other_request] {
            assert!(store.provider_switch_command(inert).unwrap().is_none());
        }
        let refused = command(
            &store,
            ProviderSwitchCommand::RefusePrompt {
                fence: fence.clone(),
                request_id: 77,
            },
        );
        assert_eq!(refused.state, ProviderSwitchOutcomeState::Refused);
        assert_eq!(
            refused.reason,
            Some(ProviderSwitchReason::ResumedSessionRefused)
        );
        assert!(refused.committed);
        assert_eq!(refused.context_reset, None);
        assert!(fenced(&store, 3, &response(&candidate, "end_turn"), &fence)
            .unwrap()
            .is_none());
    }

    #[test]
    fn unattested_replacement_cannot_bind_or_supersede_the_prior_outcome() {
        let store = EventStore::temporary_for_test(0).unwrap();
        start(&store);
        command(&store, ProviderSwitchCommand::Admit(admission(SECOND)));
        let mut second = fence(SECOND);
        second.runner.birth_fingerprint = None;
        assert!(store
            .provider_switch_command(ProviderSwitchCommand::Bind {
                fence: second.clone()
            })
            .is_err());
        assert_eq!(
            outcome(&store, FIRST).state,
            ProviderSwitchOutcomeState::Pending
        );
        second.runner = runner(2);
        second.runner.generation = 0;
        assert!(store
            .provider_switch_command(ProviderSwitchCommand::Bind { fence: second })
            .is_err());
        assert_eq!(
            outcome(&store, FIRST).state,
            ProviderSwitchOutcomeState::Pending
        );
    }

    #[test]
    fn ledger_serialization_preserves_large_identity_integers_and_fixed_public_shape() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let fence = start(&store);
        let candidate = candidate(i64::MAX, 2);
        register(&store, &fence, &candidate);
        let event = response(&candidate, "end_turn");
        let encoded = serde_json::to_value(&event).unwrap();
        assert_eq!(
            encoded["Stopped"]["prompt_response"]["source"],
            "agent_response"
        );
        assert_eq!(
            encoded["Stopped"]["prompt_response"]["request_id"],
            i64::MAX.to_string()
        );
        fenced(&store, 3, &event, &fence).unwrap();
        let public = serde_json::to_value(outcome(&store, FIRST)).unwrap();
        assert_eq!(public["version"], 1);
        assert_eq!(public["validation"]["request_id"], i64::MAX.to_string());
        assert_eq!(public["validation"]["kind"], "agent_prompt_completed");
        assert_eq!(public["context_reset"], false);
        assert!(public.get("bound_runner").is_none());
        let record = store.provider_switch_record("s", FIRST).unwrap().unwrap();
        let mut persisted = serde_json::to_value(record).unwrap();
        persisted["authorized_session_lifecycle_generation"] = u64::MAX.to_string().into();
        persisted["bound_runner"]["generation"] = u64::MAX.to_string().into();
        let decoded: ProviderSwitchRecordV1 = serde_json::from_value(persisted).unwrap();
        assert_eq!(decoded.authorized_session_lifecycle_generation, u64::MAX);
        assert_eq!(decoded.bound_runner.unwrap().generation, u64::MAX);
    }

    #[test]
    fn malformed_confirmed_evidence_never_projects_success() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let fence = start(&store);
        let candidate = candidate(77, 2);
        register(&store, &fence, &candidate);
        fenced(&store, 3, &response(&candidate, "end_turn"), &fence).unwrap();
        store.conn().execute(
            "UPDATE acp_provider_switch_outcomes SET record_json = json_remove(record_json, '$.validation_evidence') WHERE switch_id = ?1",
            params![FIRST],
        ).unwrap();
        assert!(store.provider_switch_outcome("s", FIRST).is_err());
    }
}
