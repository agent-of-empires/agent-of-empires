//! Transcript grouping state stored on the event rows where it changes, so a
//! page of rows seeds its fold with one indexed lookup.

use anyhow::{Context, Result};
use rusqlite::Connection;

use super::EventStore;
use crate::acp::transcript::TranscriptGrouping;
use crate::events;

#[cfg(test)]
pub(super) const WRITER_LOOKUP_SQL: &str = "SELECT transcript_grouping FROM acp_events
     WHERE session_id = ?1 AND transcript_grouping IS NOT NULL AND seq < ?2
     ORDER BY seq DESC LIMIT 1";

#[cfg(test)]
pub(super) const READER_LOOKUP_SQL: &str = "SELECT transcript_grouping FROM acp_events
     WHERE session_id = ?1 AND transcript_grouping IS NOT NULL AND seq < ?2
     ORDER BY seq DESC LIMIT 1";

pub(super) fn ensure_schema(conn: &Connection, schema: &events::Schema) -> Result<()> {
    let table = schema.events_table();
    let has_column: bool = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = 'transcript_grouping'"
            ),
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);
    if !has_column {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN transcript_grouping TEXT"
        ))
        .context("add transcript grouping column")?;
    }
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_{table}_session_grouping
            ON {table}(session_id, seq) WHERE transcript_grouping IS NOT NULL"
    ))
    .context("create transcript grouping index")?;
    Ok(())
}

impl EventStore {
    pub fn transcript_grouping_before(
        &self,
        _session_id: &str,
        _lowest: u64,
    ) -> Option<TranscriptGrouping> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::approvals::Nonce;
    use crate::acp::elicitations::{Elicitation, ElicitationKind};
    use crate::acp::state::test_support::{prompt, stopped};
    use crate::acp::state::{Event, ToolCall, WorkflowProgress};
    use crate::acp::transcript::{TranscriptModel, TRANSCRIPT_FOLD_VERSION};
    use crate::time::Timestamp;
    use serde_json::json;

    const SESSION: &str = "s-1";

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_unix_secs(secs).expect("valid ts")
    }

    fn message(text: &str, id: Option<&str>) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        }
    }

    fn thought(text: &str, id: Option<&str>) -> Event {
        Event::AgentThoughtChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        }
    }

    fn tool_started(id: &str) -> Event {
        Event::ToolCallStarted {
            tool_call: ToolCall {
                prompt: None,
                id: id.into(),
                name: "Bash".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                started_at: at(100),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: Vec::new(),
            },
        }
    }

    fn tool_completed(id: &str) -> Event {
        Event::ToolCallCompleted {
            tool_call_id: id.into(),
            is_error: false,
            content: "ok".into(),
            output: Vec::new(),
            completed_at: at(200),
            async_subagent: false,
        }
    }

    fn elicitation(tool_call_id: &str) -> Event {
        Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce("e-1".into()),
                message: "Pick one".into(),
                title: None,
                description: None,
                tool_call_id: Some(tool_call_id.into()),
                kind: ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: at(50),
                resolved: None,
            },
        }
    }

    fn switched() -> Event {
        Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "rate_limit".into(),
        }
    }

    fn progress(run: &str, completed: u64) -> Event {
        Event::WorkflowRunProgress {
            run_id: run.into(),
            progress: WorkflowProgress {
                label: None,
                completed: Some(completed),
                total: None,
            },
        }
    }

    fn is_prompt(event: &Event) -> bool {
        matches!(event, Event::UserPromptSent { .. })
    }

    fn record_log(store: &EventStore, log: &[Event]) {
        for (seq, event) in (1..).zip(log) {
            store.record(SESSION, seq, event).unwrap();
        }
    }

    fn grouping_after(log: &[(u64, Event)], lowest: u64) -> TranscriptGrouping {
        let mut model = TranscriptModel::new();
        for (seq, event) in log.iter().filter(|(seq, _)| *seq < lowest) {
            model.observe_prior(*seq, event);
        }
        model.grouping()
    }

    fn numbered(log: &[Event]) -> Vec<(u64, Event)> {
        (1..).zip(log.iter().cloned()).collect()
    }

    fn stored_values(store: &EventStore) -> Vec<(u64, String)> {
        let conn = store.hold_writer();
        let mut statement = conn
            .prepare(
                "SELECT seq, transcript_grouping FROM acp_events
                 WHERE session_id = ?1 AND transcript_grouping IS NOT NULL ORDER BY seq",
            )
            .unwrap();
        let rows = statement
            .query_map([SESSION], |row| {
                Ok((row.get::<_, i64>(0)? as u64, row.get(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows
    }

    fn stored_seqs(store: &EventStore) -> Vec<u64> {
        stored_values(store)
            .into_iter()
            .map(|(seq, _)| seq)
            .collect()
    }

    fn set_stored(store: &EventStore, seq: u64, value: &str) {
        store
            .hold_writer()
            .execute(
                "UPDATE acp_events SET transcript_grouping = ?1 WHERE session_id = ?2 AND seq = ?3",
                rusqlite::params![value, SESSION, seq as i64],
            )
            .unwrap();
    }

    fn stored_json(grouping: &TranscriptGrouping) -> serde_json::Value {
        json!({ "v": TRANSCRIPT_FOLD_VERSION, "g": serde_json::to_value(grouping).unwrap() })
    }

    #[test]
    fn a_row_stores_the_grouping_state_only_where_it_changes_or_a_prompt_arrives() {
        let log = vec![
            tool_started("t-0"),
            tool_completed("t-0"),
            prompt("one"),
            message("a", Some("m-1")),
            message("b", Some("m-1")),
            message("c", Some("m-2")),
            thought("t", None),
            thought("u", None),
            thought("v", Some("th-1")),
            thought(" ", Some("th-2")),
            thought("w", Some("th-2")),
            thought("x", Some("th-3")),
            tool_started("t-1"),
            message("p", None),
            elicitation("t-1"),
            message("q", None),
            switched(),
            message("r", None),
            stopped("end_turn"),
            prompt("two"),
            tool_started("t-2"),
            tool_completed("t-2"),
            stopped("end_turn"),
            prompt("three"),
            message("z", None),
        ];
        let store = EventStore::temporary_for_test(0).unwrap();
        record_log(&store, &log);
        let numbered = numbered(&log);

        let mut expected = Vec::new();
        let mut previous = TranscriptModel::new().grouping();
        for (seq, event) in &numbered {
            let state = grouping_after(&numbered, seq + 1);
            if *seq == 1 || is_prompt(event) || state != previous {
                expected.push((*seq, stored_json(&state)));
            }
            previous = state;
        }
        let stored: Vec<(u64, serde_json::Value)> = stored_values(&store)
            .into_iter()
            .map(|(seq, value)| (seq, serde_json::from_str(&value).unwrap()))
            .collect();
        assert_eq!(stored, expected);

        for lowest in 2..=log.len() as u64 + 1 {
            assert_eq!(
                store.transcript_grouping_before(SESSION, lowest),
                Some(grouping_after(&numbered, lowest)),
                "lowest {lowest}"
            );
        }
        assert_eq!(store.transcript_grouping_before(SESSION, 1), None);
    }

    #[test]
    fn a_long_message_run_without_ids_stores_one_state_row() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let mut log = vec![prompt("go")];
        log.extend((0..5000).map(|i| message(&format!("m{i}"), None)));
        record_log(&store, &log);
        assert_eq!(stored_seqs(&store), [1, 2]);
        assert_eq!(
            store.transcript_grouping_before(SESSION, 5002),
            Some(grouping_after(&numbered(&log), 5002))
        );
    }

    #[test]
    fn a_missing_unknown_foreign_or_corrupt_state_reads_as_none() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let log = [prompt("go"), message("a", Some("m-1")), message("b", None)];
        record_log(&store, &log);
        let numbered = numbered(&log);
        let after_prompt = grouping_after(&numbered, 2);
        let after_message = grouping_after(&numbered, 3);
        assert_eq!(stored_seqs(&store), [1, 2]);
        assert_eq!(
            store.transcript_grouping_before(SESSION, 2),
            Some(after_prompt.clone())
        );
        assert_eq!(
            store.transcript_grouping_before(SESSION, 4),
            Some(after_message.clone())
        );

        let unknown = json!({ "v": TRANSCRIPT_FOLD_VERSION, "g": null });
        let other_version = json!({ "v": TRANSCRIPT_FOLD_VERSION + 1, "g": serde_json::to_value(&after_message).unwrap() });
        let undecodable = json!({ "v": TRANSCRIPT_FOLD_VERSION, "g": { "unexpected": 1 } });
        let cases = [
            ("unknown", unknown.to_string()),
            ("another version", other_version.to_string()),
            ("not json", "{".to_string()),
            ("undecodable", undecodable.to_string()),
        ];
        for (case, raw) in cases {
            set_stored(&store, 2, &raw);
            assert_eq!(store.transcript_grouping_before(SESSION, 4), None, "{case}");
            assert_eq!(
                store.transcript_grouping_before(SESSION, 2),
                Some(after_prompt.clone()),
                "{case}: the row below is untouched"
            );
        }
    }

    #[test]
    fn the_lookups_use_the_partial_grouping_index() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let conn = store.hold_writer();
        let index_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'idx_acp_events_session_grouping'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            index_sql.contains("transcript_grouping IS NOT NULL"),
            "{index_sql}"
        );
        for (case, sql) in [("writer", WRITER_LOOKUP_SQL), ("reader", READER_LOOKUP_SQL)] {
            let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan: Vec<String> = statement
                .query_map(rusqlite::params![SESSION, 10_i64], |row| row.get(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert!(
                plan.iter()
                    .any(|step| step.contains("idx_acp_events_session_grouping")),
                "{case}: {plan:?}"
            );
        }
    }

    #[test]
    fn retention_writes_no_state_and_opening_the_store_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = [prompt("go"), message("a", Some("m-1"))];

        let full = EventStore::open(&dir.path().join("full.db"), 0).unwrap();
        record_log(&full, &log);
        assert_eq!(stored_seqs(&full), [1, 2]);

        let capped = EventStore::open(&dir.path().join("capped.db"), 100).unwrap();
        record_log(&capped, &log);
        assert_eq!(stored_seqs(&capped), Vec::<u64>::new());
        assert_eq!(capped.transcript_grouping_before(SESSION, 3), None);

        drop(full);
        let reopened = EventStore::open(&dir.path().join("full.db"), 100).unwrap();
        assert_eq!(stored_seqs(&reopened), Vec::<u64>::new());
        assert_eq!(reopened.transcript_grouping_before(SESSION, 3), None);
    }

    #[test]
    fn a_failed_state_write_leaves_the_event_stored() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store.record(SESSION, 1, &prompt("go")).unwrap();
        let after_prompt = grouping_after(&numbered(&[prompt("go")]), 2);
        assert_eq!(
            store.transcript_grouping_before(SESSION, 2),
            Some(after_prompt.clone())
        );

        store
            .hold_writer()
            .execute_batch(
                "CREATE TRIGGER fail_grouping_write BEFORE UPDATE OF transcript_grouping ON acp_events
                 BEGIN SELECT RAISE(ABORT, 'x'); END",
            )
            .unwrap();
        store
            .record(SESSION, 2, &message("a", Some("m-1")))
            .unwrap();

        let stored: Vec<u64> = store
            .replay_from(SESSION, 0)
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(stored, [1, 2]);
        assert_eq!(stored_seqs(&store), [1]);
        assert_eq!(
            store.transcript_grouping_before(SESSION, 3),
            Some(after_prompt)
        );
    }

    struct DeleteCase {
        name: &'static str,
        log: Vec<Event>,
        unknown_lowest: Vec<u64>,
    }

    fn around_a_deleted_progress(
        name: &'static str,
        below: Vec<Event>,
        above: Option<Event>,
        same_kind: bool,
    ) -> DeleteCase {
        let mut log = vec![prompt("go")];
        log.extend(below);
        log.push(progress("r", 1));
        let above_row = log.len() as u64 + 1;
        log.extend(above);
        log.push(progress("r", 2));
        log.push(message("tail", None));
        log.push(prompt("two"));
        let next_prompt = log.len() as u64;
        log.push(message("after", None));
        DeleteCase {
            name,
            log,
            unknown_lowest: if same_kind {
                (above_row + 1..=next_prompt).collect()
            } else {
                Vec::new()
            },
        }
    }

    fn every_page_exact(name: &'static str, log: Vec<Event>) -> DeleteCase {
        DeleteCase {
            name,
            log,
            unknown_lowest: Vec::new(),
        }
    }

    #[test]
    fn replacing_a_progress_row_marks_pages_unknown_only_between_same_kind_chunks() {
        let cases = [
            around_a_deleted_progress(
                "message above message",
                vec![message("x", None)],
                Some(message("y", None)),
                true,
            ),
            around_a_deleted_progress(
                "thought above thought",
                vec![thought("x", None)],
                Some(thought("y", None)),
                true,
            ),
            around_a_deleted_progress(
                "blank thought above thought",
                vec![thought("x", None), thought(" ", None)],
                Some(thought("y", None)),
                true,
            ),
            around_a_deleted_progress(
                "thought above blank thought",
                vec![thought("x", None)],
                Some(thought(" ", None)),
                true,
            ),
            around_a_deleted_progress(
                "thought above message",
                vec![thought("x", None)],
                Some(message("y", None)),
                false,
            ),
            around_a_deleted_progress(
                "message above thought",
                vec![message("x", None)],
                Some(thought("y", None)),
                false,
            ),
            around_a_deleted_progress(
                "tool start above message",
                vec![tool_started("t-1")],
                Some(message("y", None)),
                false,
            ),
            around_a_deleted_progress(
                "message above tool start",
                vec![message("x", None)],
                Some(tool_started("t-1")),
                false,
            ),
            around_a_deleted_progress(
                "message above the new progress",
                vec![message("x", None)],
                None,
                false,
            ),
            around_a_deleted_progress(
                "message above a prompt",
                vec![message("x", None)],
                Some(prompt("again")),
                false,
            ),
            every_page_exact(
                "two replaced rows in one turn",
                vec![
                    prompt("go"),
                    message("x", None),
                    progress("r-1", 1),
                    tool_started("t-1"),
                    message("y", None),
                    progress("r-2", 1),
                    tool_started("t-2"),
                    progress("r-1", 2),
                    progress("r-2", 2),
                    message("tail", None),
                ],
            ),
            every_page_exact(
                "two replaced rows in different turns",
                vec![
                    prompt("go"),
                    message("x", None),
                    progress("r-1", 1),
                    tool_started("t-1"),
                    prompt("two"),
                    message("y", None),
                    progress("r-2", 1),
                    tool_started("t-2"),
                    progress("r-1", 2),
                    progress("r-2", 2),
                    message("tail", None),
                ],
            ),
        ];
        for case in cases {
            let store = EventStore::temporary_for_test(0).unwrap();
            record_log(&store, &case.log);
            let retained = store.replay_from(SESSION, 0);
            let runs: std::collections::HashSet<_> = case
                .log
                .iter()
                .filter_map(|event| match event {
                    Event::WorkflowRunProgress { run_id, .. } => Some(run_id.clone()),
                    _ => None,
                })
                .collect();
            let progress_rows = retained
                .iter()
                .filter(|(_, event)| matches!(event, Event::WorkflowRunProgress { .. }))
                .count();
            assert_eq!(progress_rows, runs.len(), "{}: replaced rows", case.name);
            for lowest in 2..=case.log.len() as u64 + 1 {
                let expected = (!case.unknown_lowest.contains(&lowest))
                    .then(|| grouping_after(&retained, lowest));
                assert_eq!(
                    store.transcript_grouping_before(SESSION, lowest),
                    expected,
                    "{}: lowest {lowest}",
                    case.name
                );
            }
        }
    }
}
