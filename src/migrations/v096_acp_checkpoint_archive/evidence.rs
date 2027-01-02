//! Corroboration for the private migration archive, not a control-state reader.

use std::collections::HashMap;

use rusqlite::{params, types::ValueRef, Connection};
use serde::Deserialize;

use crate::acp::acp_client::public_diagnostic;
use crate::acp::establishment::{NativeOperationCorrelation, NativeOperationId};
use crate::acp::event_sender::EventMetadata;
use crate::acp::operation_effect::{
    ControlEffect, ControlKind, NativePromptResult, OperationEffects,
};
use crate::acp::protocol::AcpOriginalRequestResult;
use crate::acp::state::{Event, NativeEventOrigin, NativeEventSubject};
use crate::session::OperationErrorEvidence;

use super::layout::MainEvidence;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Historical {
    pub(super) admission_seq: i64,
    pub(super) terminal_seq: i64,
}

#[derive(Clone, Copy)]
struct Admission {
    seq: i64,
    origin: NativeEventOrigin,
    correlation: NativeOperationCorrelation,
}

#[derive(Default)]
struct Occurrence {
    admission_seen: bool,
    terminal_seen: bool,
    repeated: bool,
}

/// The caller binds the store incarnation and supplies the same connection in
/// the checkpoint-copy transaction. We never consult live owners or permissions.
pub(super) fn corroborate(
    conn: &Connection,
    session_id: &str,
    last_seq: i64,
    evidence: &MainEvidence,
) -> anyhow::Result<Result<Historical, &'static str>> {
    let (Some(expected_origin), Some(expected_message)) = (
        evidence.operation_diagnostic_origin.as_ref(),
        evidence.operation_diagnostic.as_deref(),
    ) else {
        return Ok(Err(if evidence.startup_diagnostic.is_some() {
            "startup_diagnostic_not_corroborated"
        } else {
            "missing_native_diagnostic"
        }));
    };
    if last_seq <= 0 {
        return Ok(Err("invalid_history_cutoff"));
    }
    let (Ok(expected_origin), Ok(expected_error)) = (
        NativeEventOrigin::deserialize(expected_origin),
        evidence
            .operation_error
            .as_ref()
            .map(OperationErrorEvidence::deserialize)
            .transpose(),
    ) else {
        return Ok(Err("invalid_native_diagnostic_evidence"));
    };

    let mut statement = conn.prepare(
        "SELECT seq, event_json, scope, qualification_json
         FROM main.acp_events WHERE session_id = ?1 AND seq <= ?2 ORDER BY seq",
    )?;
    let mut rows = statement.query(params![session_id, last_seq])?;
    let mut effects = OperationEffects::default();
    let mut admission: Option<Admission> = None;
    let mut occurrences: HashMap<NativeOperationId, Occurrence> = HashMap::new();
    let mut previous_seq: Option<i64> = None;
    let mut found = None;
    let mut quarantine = None;

    while let Some(row) = rows.next()? {
        let seq: i64 = row.get(0)?;
        let event_json = row.get_ref(1)?.as_str();
        let scope = row.get_ref(2)?.as_i64();
        let qualification_json = match row.get_ref(3)? {
            ValueRef::Null => Ok(None),
            value => value.as_str().map(Some),
        };
        if seq < 0 || previous_seq.is_some_and(|previous| seq <= previous) {
            quarantine.get_or_insert("invalid_history_sequence");
        }
        if previous_seq.is_some_and(|previous| previous.checked_add(1) != Some(seq)) {
            // An admission after a pruned prefix can still establish a fact.
            // Never join across a gap, or disambiguate a match against a tail
            // which could have lost another matching occurrence.
            effects = OperationEffects::default();
            admission = None;
            if found.is_some() {
                quarantine.get_or_insert("history_gap");
            }
        }
        previous_seq = Some(seq);
        if quarantine.is_some() {
            // Still read the remaining rows so a SQLite read failure refuses
            // the migration rather than being hidden by a quarantine outcome.
            continue;
        }

        let (Ok(event_json), Ok(scope), Ok(qualification_json)) =
            (event_json, scope, qualification_json)
        else {
            quarantine.get_or_insert("malformed_history");
            continue;
        };
        let (Ok(event), Ok(metadata)) = (
            serde_json::from_str::<Event>(event_json),
            EventMetadata::decode_private(scope, qualification_json),
        ) else {
            quarantine.get_or_insert("malformed_history");
            continue;
        };
        if metadata.validate_for_event(&event).is_err() {
            quarantine.get_or_insert("malformed_history");
            continue;
        }
        // AcpState handles this display update without applying OperationEffects.
        if matches!(event, Event::SubagentUpdated { .. }) {
            continue;
        }

        let kind = ControlKind::from_event(&event);
        let effect = effects.apply(kind, &metadata);
        if let Some(operation) = metadata.operation {
            let is_admission = kind == ControlKind::Admission && effect == ControlEffect::Current;
            let is_terminal = matches!(kind, ControlKind::Diagnostic | ControlKind::Stopped(_))
                && effect != ControlEffect::Companion;
            if is_admission || is_terminal {
                let occurrence = occurrences
                    .entry(operation.correlation.operation_id)
                    .or_default();
                if is_admission {
                    occurrence.repeated |= occurrence.admission_seen || occurrence.terminal_seen;
                    occurrence.admission_seen = true;
                } else {
                    occurrence.repeated |= occurrence.terminal_seen;
                    occurrence.terminal_seen = true;
                }
            }
            if is_admission {
                // A new applied admission supersedes the prior anchor even if
                // this one is not itself a qualified Native admission.
                admission = qualified_origin(&metadata)
                    .filter(|_| seq > 0 && operation.outcome.is_none())
                    .map(|origin| Admission {
                        seq,
                        origin,
                        correlation: operation.correlation,
                    });
            }
        }

        if let Event::PromptRuntimeError {
            message,
            evidence: error,
            native_subject,
        } = &event
        {
            // Adopted, original completions may be stored as HistoryOnly. For
            // those, only Outcome under OperationEffects links them to a retained
            // current admission, not their scope alone or the embedded subject.
            if let Some(result) = NativePromptResult::from_metadata(&metadata).filter(|result| {
                qualified_origin(&metadata) == Some(result.origin)
                    && result.outcome == AcpOriginalRequestResult::Failed
                    && result.uncertain == evidence.operation_output_uncertain
            }) {
                let matches_checkpoint = result.origin == expected_origin
                    && *error == expected_error
                    && public_diagnostic(message) == expected_message;
                if matches_checkpoint {
                    let subject = NativeEventSubject::channel(
                        result.origin.context,
                        result.origin.owner,
                        &event,
                    );
                    if native_subject.is_some_and(|known| known != subject) {
                        quarantine.get_or_insert("conflicting_native_subject");
                    } else if let Some(anchor) = admission.filter(|anchor| {
                        effect == ControlEffect::Outcome
                            && anchor.correlation == result.correlation
                            && anchor.origin == result.origin
                    }) {
                        if found.is_some() {
                            quarantine.get_or_insert("ambiguous_diagnostic_occurrence");
                        } else {
                            found = Some((
                                result.correlation.operation_id,
                                Historical {
                                    admission_seq: anchor.seq,
                                    terminal_seq: seq,
                                },
                            ));
                        }
                    } else {
                        quarantine.get_or_insert("missing_matching_admission");
                    }
                }
            }
        }
        admission = admission.filter(|anchor| effects.active() == Some(anchor.correlation));
    }

    if let Some(reason) = quarantine {
        return Ok(Err(reason));
    }
    let Some((id, history)) = found else {
        return Ok(Err("missing_matching_terminal"));
    };
    if occurrences
        .get(&id)
        .is_some_and(|occurrence| occurrence.repeated)
    {
        return Ok(Err("ambiguous_operation_occurrence"));
    }
    if previous_seq != Some(last_seq) {
        return Ok(Err("history_gap"));
    }
    Ok(Ok(history))
}

fn qualified_origin(metadata: &EventMetadata) -> Option<NativeEventOrigin> {
    if metadata.host_action || metadata.child_provenance.is_some() {
        return None;
    }
    metadata.native_origin.filter(|origin| {
        origin
            .owner
            .is_some_and(|owner| owner.pid != 0 && owner.birth_fingerprint.is_some())
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::acp::event_sender::EventScope;
    use crate::acp::event_store::EventStore;
    use crate::acp::protocol::{AcpOperationMetadata, AcpPromptObservation, AcpPromptWindowId};

    const SESSION: &str = "session";
    const ADMISSION: i64 = 10;
    const FAILURE: i64 = 11;

    fn operation_correlation(id: u128) -> NativeOperationCorrelation {
        serde_json::from_value(json!({
            "operation_id": uuid::Uuid::from_u128(id),
            "request_nonce": null,
        }))
        .unwrap()
    }

    fn written_window(id: u128) -> AcpPromptWindowId {
        serde_json::from_value(json!(uuid::Uuid::from_u128(id))).unwrap()
    }

    struct Fixture {
        conn: Connection,
        admission: EventMetadata,
        terminal: EventMetadata,
        error: Event,
        evidence: MainEvidence,
    }

    impl Fixture {
        fn new() -> Self {
            let conn = Connection::open_in_memory().unwrap();
            EventStore::create_scoped_event_table(&conn).unwrap();
            let origin = json!({
                "context": vec![8; 32],
                "generation": 3,
                "attempt_id": "00000000-0000-4000-8000-000000000000",
                "producer": "00000000-0000-4000-8000-000000000001",
                "owner": {
                    "pid": 47,
                    "generation": 9,
                    "birth_fingerprint": { "boot": vec![7; 32], "process": vec![6; 32] },
                },
            });
            let native_origin = serde_json::from_value(origin.clone()).unwrap();
            let correlation = operation_correlation(1);
            let admission = EventMetadata {
                scope: EventScope::OperationCurrent,
                native_origin: Some(native_origin),
                operation: Some(AcpOperationMetadata {
                    correlation,
                    outcome: None,
                }),
                ..EventMetadata::history()
            };
            let window_id = written_window(1);
            let terminal = EventMetadata {
                scope: EventScope::HistoryOnly,
                native_prompt_id: Some(12),
                operation: Some(AcpOperationMetadata {
                    correlation,
                    outcome: Some(AcpOriginalRequestResult::Failed),
                }),
                prompt_observation: Some(AcpPromptObservation::Written { window_id }),
                output_uncertainty: Some(window_id),
                ..admission.clone()
            };
            let error_info = json!({
                "source": "runner_completion",
                "operation": "prompt",
                "runtime": "unknown",
                "observed_at_ms": 1234,
            });
            let typed_error = serde_json::from_value(error_info).unwrap();
            let message = "native prompt failed";
            let error = Event::PromptRuntimeError {
                message: message.into(),
                evidence: Some(typed_error),
                native_subject: None,
            };
            let evidence = MainEvidence {
                last_seq: FAILURE,
                operation_diagnostic_origin: Some(origin),
                operation_diagnostic: Some(public_diagnostic(message)),
                operation_error: Some(serde_json::to_value(typed_error).unwrap()),
                operation_output_uncertain: true,
                startup_diagnostic: None,
            };
            Self {
                conn,
                admission,
                terminal,
                error,
                evidence,
            }
        }

        fn append(&self, session: &str, seq: i64, event: &Event, metadata: &EventMetadata) {
            self.conn
                .execute(
                    "INSERT INTO acp_events (session_id, seq, event_json, created_at, scope, qualification_json)
                     VALUES (?1, ?2, ?3, 0, ?4, ?5)",
                    params![
                        session,
                        seq,
                        serde_json::to_string(event).unwrap(),
                        metadata.scope as i64,
                        metadata.encode_private().unwrap()
                    ],
                )
                .unwrap();
        }

        fn delete(&self, seq: i64) {
            assert_eq!(
                self.conn
                    .execute(
                        "DELETE FROM acp_events WHERE session_id = ?1 AND seq = ?2",
                        params![SESSION, seq],
                    )
                    .unwrap(),
                1
            );
        }

        fn append_pair(&self, session: &str, seq: i64) {
            self.append(session, seq, &Event::ThinkingStarted, &self.admission);
            self.append(session, seq + 1, &self.error, &self.terminal);
        }

        fn check(&self, cutoff: i64) -> Result<Historical, &'static str> {
            corroborate(&self.conn, SESSION, cutoff, &self.evidence).unwrap()
        }
    }

    #[test]
    fn original_coordinates_survive_companion_and_qualified_clear() {
        let fixture = Fixture::new();
        let clear = Event::SessionCleared;
        fixture.append(SESSION, 1, &clear, &EventMetadata::host(&clear));
        fixture.append_pair(SESSION, ADMISSION);
        let stopped = Event::Stopped {
            reason: "prompt_failed".into(),
            initiator: None,
        };
        fixture.append(SESSION, FAILURE + 1, &stopped, &fixture.terminal);
        fixture.append(SESSION, FAILURE + 2, &clear, &EventMetadata::host(&clear));
        assert_eq!(
            fixture.check(FAILURE + 2),
            Ok(Historical {
                admission_seq: ADMISSION,
                terminal_seq: FAILURE,
            }),
        );
    }

    #[test]
    fn a_pruned_admission_cannot_be_borrowed_from_another_session_or_store() {
        let fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        fixture.append_pair("neighbor", ADMISSION);
        fixture.delete(ADMISSION);
        assert_eq!(fixture.check(FAILURE), Err("missing_matching_admission"));
        let another = Connection::open_in_memory().unwrap();
        EventStore::create_scoped_event_table(&another).unwrap();
        assert_eq!(
            corroborate(&another, SESSION, FAILURE, &fixture.evidence).unwrap(),
            Err("missing_matching_terminal"),
        );
    }

    #[test]
    fn a_pruned_terminal_or_gap_cannot_use_the_checkpoint_as_an_event() {
        let fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        let clear = Event::SessionCleared;
        fixture.append(SESSION, FAILURE + 2, &clear, &EventMetadata::host(&clear));
        assert_eq!(fixture.check(ADMISSION), Err("missing_matching_terminal"));
        assert_eq!(fixture.check(FAILURE + 1), Err("history_gap"));
        assert_eq!(fixture.check(FAILURE + 2), Err("history_gap"));
        fixture.delete(FAILURE);
        assert_eq!(fixture.check(FAILURE + 2), Err("missing_matching_terminal"));
        fixture.append(SESSION, FAILURE + 1, &fixture.error, &fixture.terminal);
        assert_eq!(
            fixture.check(FAILURE + 2),
            Err("missing_matching_admission")
        );
    }

    #[test]
    fn an_intervening_host_boundary_settles_the_admission() {
        let fixture = Fixture::new();
        fixture.append(
            SESSION,
            ADMISSION,
            &Event::ThinkingStarted,
            &fixture.admission,
        );
        let clear = Event::SessionCleared;
        fixture.append(SESSION, ADMISSION + 1, &clear, &EventMetadata::host(&clear));
        fixture.append(SESSION, ADMISSION + 2, &fixture.error, &fixture.terminal);
        assert_eq!(
            fixture.check(ADMISSION + 2),
            Err("missing_matching_admission")
        );
    }

    #[test]
    fn the_same_text_does_not_replace_typed_evidence_or_uncertainty() {
        let mut fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        fixture.evidence.operation_output_uncertain = false;
        assert!(fixture.check(FAILURE).is_err());
        fixture.evidence.operation_output_uncertain = true;
        fixture.evidence.operation_error.as_mut().unwrap()["observed_at_ms"] = json!(9999);
        assert!(fixture.check(FAILURE).is_err());
    }

    #[test]
    fn a_different_owner_or_correlation_cannot_supply_the_admission() {
        for change_owner in [true, false] {
            let mut fixture = Fixture::new();
            if change_owner {
                let origin = fixture.admission.native_origin.as_mut().unwrap();
                origin.owner.as_mut().unwrap().generation += 1;
            } else {
                fixture.admission.operation.as_mut().unwrap().correlation =
                    operation_correlation(2);
            }
            fixture.append_pair(SESSION, ADMISSION);
            assert_eq!(fixture.check(FAILURE), Err("missing_matching_admission"));
        }
    }

    #[test]
    fn sdk_refused_successful_and_unwitnessed_results_cannot_corroborate() {
        let mut sdk = Fixture::new();
        sdk.terminal.native_origin = None;
        sdk.terminal.native_prompt_id = None;

        let mut refused = Fixture::new();
        refused.terminal.native_prompt_id = None;
        refused.terminal.operation.as_mut().unwrap().outcome = None;

        let mut succeeded = Fixture::new();
        succeeded.terminal.operation.as_mut().unwrap().outcome =
            Some(AcpOriginalRequestResult::Succeeded);

        let mut unwitnessed = Fixture::new();
        unwitnessed.terminal.native_prompt_id = None;

        for fixture in [sdk, refused, succeeded, unwitnessed] {
            fixture.append_pair(SESSION, ADMISSION);
            assert_eq!(fixture.check(FAILURE), Err("missing_matching_terminal"));
        }
    }

    #[test]
    fn startup_diagnostic_is_not_a_native_operation_claim() {
        let mut fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        fixture.evidence.startup_diagnostic = fixture.evidence.operation_diagnostic.take();
        fixture.evidence.operation_diagnostic_origin = None;
        fixture.evidence.operation_error = None;
        fixture.evidence.operation_output_uncertain = false;
        assert_eq!(
            fixture.check(FAILURE),
            Err("startup_diagnostic_not_corroborated"),
        );
    }

    #[test]
    fn uncertainty_requires_the_original_written_window() {
        let mut fixture = Fixture::new();
        fixture.terminal.output_uncertainty = Some(written_window(2));
        fixture.append_pair(SESSION, ADMISSION);
        assert_eq!(fixture.check(FAILURE), Err("malformed_history"));
    }

    #[test]
    fn conflicting_outcomes_for_one_operation_are_ambiguous() {
        let mut fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        fixture.terminal.operation.as_mut().unwrap().outcome =
            Some(AcpOriginalRequestResult::Succeeded);
        let stopped = Event::Stopped {
            reason: "prompt_complete".into(),
            initiator: None,
        };
        fixture.append(SESSION, FAILURE + 1, &stopped, &fixture.terminal);
        assert_eq!(
            fixture.check(FAILURE + 1),
            Err("ambiguous_operation_occurrence"),
        );
    }

    #[test]
    fn exact_repeat_and_reused_operation_are_ambiguous() {
        let mut fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        let correlation = operation_correlation(2);
        fixture.admission.operation.as_mut().unwrap().correlation = correlation;
        fixture.terminal.operation.as_mut().unwrap().correlation = correlation;
        fixture.append_pair(SESSION, FAILURE + 1);
        assert_eq!(
            fixture.check(FAILURE + 2),
            Err("ambiguous_diagnostic_occurrence"),
        );

        let fixture = Fixture::new();
        fixture.append(
            SESSION,
            ADMISSION,
            &Event::ThinkingStarted,
            &fixture.admission,
        );
        fixture.append_pair(SESSION, ADMISSION + 1);
        assert_eq!(
            fixture.check(FAILURE + 1),
            Err("ambiguous_operation_occurrence"),
        );
    }

    #[test]
    fn malformed_history_quarantines_but_sqlite_errors_refuse() {
        let fixture = Fixture::new();
        fixture.append_pair(SESSION, ADMISSION);
        fixture
            .conn
            .execute(
                "UPDATE acp_events SET event_json = '{' WHERE seq = ?1",
                [FAILURE],
            )
            .unwrap();
        assert_eq!(fixture.check(FAILURE), Err("malformed_history"));
        fixture.conn.execute("DROP TABLE acp_events", []).unwrap();
        assert!(corroborate(&fixture.conn, SESSION, FAILURE, &fixture.evidence).is_err());
    }
}
