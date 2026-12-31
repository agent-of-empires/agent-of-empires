//! Transcript grouping state stored on the event rows where it changes, so a
//! page of rows seeds its fold with one indexed lookup.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::EventStore;
use crate::acp::event_sender::EventMetadata;
use crate::acp::state::Event;
use crate::acp::transcript::{TranscriptGrouping, TranscriptModel, TRANSCRIPT_FOLD_VERSION};

const LOOKUP_SQL: &str = "SELECT seq, transcript_grouping FROM acp_events
     WHERE session_id = ?1 AND transcript_grouping IS NOT NULL AND seq < ?2
     ORDER BY seq DESC LIMIT 1";

// Every prompt and turn end after an indexed state carries its own state. A
// boundary without one is a gap from a writer that did not maintain grouping.
const GAP_SQL: &str = "SELECT EXISTS(
     SELECT 1 FROM acp_events
     WHERE session_id = ?1 AND seq > ?2 AND seq < ?3
       AND transcript_grouping IS NULL
       AND discriminant IN ('Stopped', 'UserPromptSent', 'UserDiffCommentsPrompt'))";

const NEWEST_SEQ_SQL: &str = "SELECT MAX(seq) FROM acp_events
     WHERE session_id = ?1 AND discriminant = ?2 AND seq < ?3";

const UNPROMPTED_TURN_BOUNDARIES: [&str; 3] =
    ["Stopped", "UserPromptSent", "UserDiffCommentsPrompt"];

const IMPORT_BOUNDARIES: [&str; 3] = [
    "UserPromptSent",
    "UserDiffCommentsPrompt",
    "AcpSessionAssigned",
];

const EVENT_AT_SQL: &str = "SELECT event_json FROM acp_events WHERE session_id = ?1 AND seq = ?2";

const NEWEST_CAPABILITIES_SQL: &str = "SELECT event_json FROM acp_events
     WHERE session_id = ?1 AND discriminant = 'PromptCapabilities' AND seq < ?2
     ORDER BY seq DESC LIMIT 1";

const TURN_BOUNDARIES: [(&str, bool); 6] = [
    ("UserPromptSent", true),
    ("UserDiffCommentsPrompt", true),
    ("ThinkingStarted", true),
    ("Stopped", false),
    ("IncompatibleAgent", false),
    ("AgentStartupError", false),
];

const MARK_UNKNOWN_SQL: &str = "UPDATE acp_events
     SET transcript_grouping = CASE WHEN seq = ?2 THEN ?3 END
     WHERE session_id = ?1 AND seq >= ?2 AND seq < ?4
       AND (seq = ?2 OR transcript_grouping IS NOT NULL)";

#[derive(Serialize)]
struct StoredRef<'a> {
    v: u32,
    g: Option<&'a TranscriptGrouping>,
}

#[derive(Deserialize)]
struct Stored {
    v: u32,
    g: Option<serde_json::Value>,
}

pub fn ensure_schema(conn: &Connection) -> Result<()> {
    let has_column: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('acp_events') WHERE name = 'transcript_grouping'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);
    if !has_column {
        conn.execute_batch("ALTER TABLE acp_events ADD COLUMN transcript_grouping TEXT")
            .context("add transcript grouping column")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_acp_events_session_grouping
            ON acp_events(session_id, seq) WHERE transcript_grouping IS NOT NULL",
    )
    .context("create transcript grouping index")?;
    Ok(())
}

pub(super) fn clear(conn: &Connection) -> Result<()> {
    conn.execute(
        "UPDATE acp_events SET transcript_grouping = NULL WHERE transcript_grouping IS NOT NULL",
        [],
    )
    .context("clear transcript grouping")?;
    Ok(())
}

/// `None` encodes the unknown state.
fn encode(grouping: Option<&TranscriptGrouping>) -> String {
    serde_json::to_string(&StoredRef {
        v: TRANSCRIPT_FOLD_VERSION,
        g: grouping,
    })
    .expect("a grouping serializes")
}

fn decode(raw: &str) -> Option<TranscriptGrouping> {
    let stored = serde_json::from_str::<Stored>(raw).and_then(|stored| {
        match stored.g.filter(|_| stored.v == TRANSCRIPT_FOLD_VERSION) {
            Some(value) => serde_json::from_value(value).map(Some),
            None => Ok(None),
        }
    });
    stored.unwrap_or_else(|e| {
        warn!(target: "acp.event_store", "transcript grouping does not decode: {e}");
        None
    })
}

/// The newest stored state below `before`, with its row's seq. `None` for the
/// state itself means it is unknown or undecodable.
fn newest_before(
    conn: &Connection,
    session_id: &str,
    before: u64,
) -> rusqlite::Result<Option<(i64, Option<TranscriptGrouping>)>> {
    let row: Option<(i64, String)> = conn
        .query_row(
            LOOKUP_SQL,
            params![session_id, i64::try_from(before).unwrap_or(i64::MAX)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(seq, raw)| (seq, decode(&raw))))
}

fn has_gap_above(
    conn: &Connection,
    session_id: &str,
    seq: i64,
    below: i64,
) -> rusqlite::Result<bool> {
    conn.query_row(GAP_SQL, params![session_id, seq, below], |row| row.get(0))
}

/// The state below `before` when no unindexed gap sits after it and below
/// `gap_below`. A write checks only rows already stored, since its own row is
/// not indexed yet.
fn trusted_before(
    conn: &Connection,
    session_id: &str,
    before: u64,
    gap_below: i64,
) -> rusqlite::Result<Option<TranscriptGrouping>> {
    let Some((seq, state)) = newest_before(conn, session_id, before)? else {
        return Ok(None);
    };
    if state.is_none() || has_gap_above(conn, session_id, seq, gap_below)? {
        return Ok(None);
    }
    Ok(state)
}

fn is_prompt(event: &Event) -> bool {
    matches!(
        event,
        Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }
    )
}

fn newest_seq(
    conn: &Connection,
    session_id: &str,
    discriminant: &str,
    before: u64,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        NEWEST_SEQ_SQL,
        params![
            session_id,
            discriminant,
            i64::try_from(before).unwrap_or(i64::MAX)
        ],
        |row| row.get(0),
    )
}

/// The newest event below `before` of one of `discriminants`.
fn newest_of(
    conn: &Connection,
    session_id: &str,
    discriminants: [&'static str; 3],
    before: u64,
) -> rusqlite::Result<Option<(i64, &'static str)>> {
    let mut newest: Option<(i64, &str)> = None;
    for discriminant in discriminants {
        if let Some(seq) = newest_seq(conn, session_id, discriminant, before)? {
            if newest.is_none_or(|(newest_seq, _)| seq > newest_seq) {
                newest = Some((seq, discriminant));
            }
        }
    }
    Ok(newest)
}

fn turn_running_before(conn: &Connection, session_id: &str, before: u64) -> Result<bool> {
    let mut newest: Option<(i64, bool)> = None;
    for (discriminant, running) in TURN_BOUNDARIES {
        if let Some(seq) = newest_seq(conn, session_id, discriminant, before)? {
            if newest.is_none_or(|(newest_seq, _)| seq > newest_seq) {
                newest = Some((seq, running));
            }
        }
    }
    Ok(newest.is_some_and(|(_, running)| running))
}

fn steering_before(conn: &Connection, session_id: &str, before: u64) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            NEWEST_CAPABILITIES_SQL,
            params![session_id, i64::try_from(before).unwrap_or(i64::MAX)],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(raw) => match serde_json::from_str(&raw)? {
            Event::PromptCapabilities { steering, .. } => Ok(steering),
            _ => Ok(false),
        },
        None => Ok(false),
    }
}

/// A model for a prompt with no stored state below it, or `None` while a
/// steering turn is running, since the prompt then continues that turn.
fn restart_model(conn: &Connection, session_id: &str, seq: u64) -> Result<Option<TranscriptModel>> {
    let running = turn_running_before(conn, session_id, seq)?;
    let steering = steering_before(conn, session_id, seq)?;
    Ok((!(running && steering)).then(|| TranscriptModel::with_steering(steering)))
}

/// Stores the state `event` leaves at `seq` where it changes, or on a prompt.
/// A failed write marks the row unknown; the event fails only when that fails too.
pub(super) fn record(
    conn: &Connection,
    session_id: &str,
    seq: u64,
    event: &Event,
    metadata: &EventMetadata,
) -> Result<()> {
    let Err(e) = write(conn, session_id, seq, event, metadata) else {
        return Ok(());
    };
    conn.execute(
        "UPDATE acp_events SET transcript_grouping = ?1 WHERE session_id = ?2 AND seq = ?3",
        params![encode(None), session_id, seq as i64],
    )
    .with_context(|| {
        format!("mark transcript grouping of {session_id} seq {seq} unknown after: {e}")
    })?;
    warn!(target: "acp.event_store", session = %session_id, seq, "write transcript grouping: {e}");
    Ok(())
}

fn write(
    conn: &Connection,
    session_id: &str,
    seq: u64,
    event: &Event,
    metadata: &EventMetadata,
) -> Result<()> {
    let previous = trusted_before(
        conn,
        session_id,
        seq,
        i64::try_from(seq).unwrap_or(i64::MAX),
    )?;
    let mut model = match &previous {
        Some(previous) => TranscriptModel::from_grouping(previous.clone(), seq - 1),
        None if seq == 1 => TranscriptModel::new(),
        None if is_prompt(event) => match restart_model(conn, session_id, seq)? {
            Some(model) => model,
            None => return Ok(()),
        },
        None => return Ok(()),
    };
    model.observe_prior(seq, event, metadata);
    let grouping = model.grouping();
    if previous.as_ref() == Some(&grouping) && !is_prompt(event) {
        return Ok(());
    }
    conn.execute(
        "UPDATE acp_events SET transcript_grouping = ?1 WHERE session_id = ?2 AND seq = ?3",
        params![encode(Some(&grouping)), session_id, seq as i64],
    )?;
    Ok(())
}

fn clear_session(conn: &Connection, session_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE acp_events SET transcript_grouping = NULL
         WHERE session_id = ?1 AND transcript_grouping IS NOT NULL",
        params![session_id],
    )?;
    Ok(())
}

fn clear_after_failure(
    conn: &Connection,
    session_id: &str,
    doing: &str,
    failure: &rusqlite::Error,
) -> Result<()> {
    clear_session(conn, session_id).with_context(|| {
        format!("clear transcript grouping of {session_id} after {doing}: {failure}")
    })?;
    warn!(target: "acp.event_store", session = %session_id, "{doing}: {failure}; cleared the session's transcript grouping");
    Ok(())
}

/// The progress rows `replace_run_progress` is about to delete that carry a
/// stored state, lowest first, with that state. A failed read clears the
/// session's stored states.
pub(super) fn stored_states_to_delete(
    conn: &Connection,
    session_id: &str,
    run_id: &str,
) -> Result<Vec<(u64, String)>> {
    let read = || -> rusqlite::Result<Vec<(u64, String)>> {
        conn.prepare(
            "SELECT seq, transcript_grouping FROM acp_events WHERE session_id = ?1
               AND transcript_grouping IS NOT NULL
               AND discriminant = 'WorkflowRunProgress'
               AND json_extract(event_json, '$.WorkflowRunProgress.run_id') = ?2
               AND seq < (SELECT MAX(seq) FROM acp_events WHERE session_id = ?1
                 AND discriminant = 'WorkflowRunProgress'
                 AND json_extract(event_json, '$.WorkflowRunProgress.run_id') = ?2)
             ORDER BY seq",
        )?
        .query_map(params![session_id, run_id], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get(1)?))
        })?
        .collect()
    };
    match read() {
        Ok(states) => Ok(states),
        Err(e) => {
            clear_after_failure(
                conn,
                session_id,
                "read transcript grouping of replaced progress",
                &e,
            )?;
            Ok(Vec::new())
        }
    }
}

/// Repairs the stored states after the rows in `deleted` are gone. A failed
/// repair clears the session's stored states.
pub(super) fn carry_over_deleted(
    conn: &Connection,
    session_id: &str,
    deleted: &[(u64, String)],
) -> Result<()> {
    for (seq, state) in deleted {
        if let Err(e) = carry_over(conn, session_id, *seq, state) {
            return clear_after_failure(conn, session_id, "carry over transcript grouping", &e);
        }
    }
    Ok(())
}

struct Neighbour {
    seq: i64,
    discriminant: String,
    state: Option<String>,
}

/// The next event in that direction. A failed handoff only labels an earlier
/// prompt, so the chunks on both sides of it still join.
fn neighbour(
    conn: &Connection,
    session_id: &str,
    seq: u64,
    above: bool,
) -> rusqlite::Result<Option<Neighbour>> {
    let (cmp, order) = if above { (">", "ASC") } else { ("<", "DESC") };
    conn.query_row(
        &format!(
            "SELECT seq, discriminant, transcript_grouping FROM acp_events WHERE session_id = ?1
               AND seq {cmp} ?2 AND discriminant IS NOT 'PromptHandoffFailed'
             ORDER BY seq {order} LIMIT 1"
        ),
        params![session_id, seq as i64],
        |row| {
            Ok(Neighbour {
                seq: row.get(0)?,
                discriminant: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                state: row.get(2)?,
            })
        },
    )
    .optional()
}

fn carry_over(
    conn: &Connection,
    session_id: &str,
    deleted: u64,
    state: &str,
) -> rusqlite::Result<()> {
    let Some(above) = neighbour(conn, session_id, deleted, true)? else {
        return Ok(());
    };
    let below = neighbour(conn, session_id, deleted, false)?;
    let same_kind_chunks = below.is_some_and(|below| {
        below.discriminant == above.discriminant
            && matches!(
                above.discriminant.as_str(),
                "AgentMessageChunk" | "AgentThoughtChunk"
            )
    });
    if same_kind_chunks {
        let next_prompt: Option<i64> = conn.query_row(
            "SELECT MIN(seq) FROM acp_events WHERE session_id = ?1 AND seq > ?2
               AND discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt')",
            params![session_id, deleted as i64],
            |row| row.get(0),
        )?;
        conn.execute(
            MARK_UNKNOWN_SQL,
            params![
                session_id,
                above.seq,
                encode(None),
                next_prompt.unwrap_or(i64::MAX)
            ],
        )?;
    } else if above.state.is_none() {
        conn.execute(
            "UPDATE acp_events SET transcript_grouping = ?3 WHERE session_id = ?1 AND seq = ?2",
            params![session_id, above.seq, state],
        )?;
    }
    Ok(())
}

impl EventStore {
    /// The grouping state after the newest event below `lowest` that stored one.
    pub fn transcript_grouping_before(
        &self,
        session_id: &str,
        lowest: u64,
    ) -> Option<TranscriptGrouping> {
        trusted_before(&self.reader(), session_id, lowest, i64::MAX).unwrap_or_else(|e| {
            warn!(target: "acp.event_store", session = %session_id, "read transcript grouping: {e}");
            None
        })
    }

    /// The seq that opened the Turn running at `before` when no prompt did, for a
    /// page folded without a stored state: the newest `Stopped` or resumed prompt
    /// with no visible prompt after it.
    pub fn unprompted_turn_before(&self, session_id: &str, before: u64) -> Option<u64> {
        let read = || -> Result<Option<u64>> {
            let conn = self.reader();
            let newest = newest_of(&conn, session_id, UNPROMPTED_TURN_BOUNDARIES, before)?;
            let Some((seq, discriminant)) = newest else {
                return Ok(None);
            };
            let opens = match discriminant {
                "Stopped" => true,
                "UserPromptSent" => {
                    let raw: String =
                        conn.query_row(EVENT_AT_SQL, params![session_id, seq], |row| row.get(0))?;
                    matches!(
                        serde_json::from_str(&raw)?,
                        Event::UserPromptSent {
                            synthesized: true,
                            ..
                        }
                    )
                }
                _ => false,
            };
            Ok(opens.then_some(seq as u64))
        };
        read().unwrap_or_else(|e| {
            warn!(target: "acp.event_store", session = %session_id, "read unprompted turn: {e}");
            None
        })
    }

    /// Whether `before` falls in a conversation an import or a fork replayed, for a page
    /// folded without a stored state. `None` before the first prompt or assignment.
    pub fn imported_before(&self, session_id: &str, before: u64) -> Option<bool> {
        let read = || -> Result<Option<bool>> {
            let conn = self.reader();
            let newest = newest_of(&conn, session_id, IMPORT_BOUNDARIES, before)?;
            let Some((seq, discriminant)) = newest else {
                // The replay of a compacted conversation opens with the compaction.
                let compacted = newest_seq(&conn, session_id, "ConversationCompacted", before)?;
                return Ok(compacted.map(|_| true));
            };
            if discriminant != "UserPromptSent" {
                return Ok(Some(false));
            }
            let raw: String =
                conn.query_row(EVENT_AT_SQL, params![session_id, seq], |row| row.get(0))?;
            Ok(Some(matches!(
                serde_json::from_str(&raw)?,
                Event::UserPromptSent {
                    origin: crate::daemon::PromptOrigin::History,
                    ..
                }
            )))
        };
        read().unwrap_or_else(|e| {
            warn!(target: "acp.event_store", session = %session_id, "read imported history: {e}");
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::test_support::{
        form_elicitation, handoff_failed, prompt, stopped, tool_started,
    };
    use crate::acp::state::{StartupErrorDetail, WorkflowProgress};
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

    fn tool_completed(id: &str) -> Event {
        Event::ToolCallCompleted {
            tool_call_id: id.into(),
            is_error: false,
            content: "ok".into(),
            output: Vec::new(),
            completed_at: at(200),
            async_subagent: false,
            output_redacted: false,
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

    fn diff_comments_prompt() -> Event {
        Event::UserDiffCommentsPrompt {
            intro: String::new(),
            outro: String::new(),
            is_multi_repo: false,
            comments: Vec::new(),
            assembled_markdown: "review".into(),
        }
    }

    fn steering_capabilities(steering: bool) -> Event {
        Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering,
        }
    }

    fn clear_stored_states(store: &EventStore) {
        store
            .hold_writer()
            .execute("UPDATE acp_events SET transcript_grouping = NULL", [])
            .unwrap();
    }

    fn record_more(store: &EventStore, log: &mut Vec<Event>, more: &[Event]) {
        for event in more {
            log.push(event.clone());
            store
                .record(
                    SESSION,
                    log.len() as u64,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
    }

    fn recorded_seqs(store: &EventStore) -> Vec<u64> {
        store
            .replay_from(SESSION, 0)
            .unwrap()
            .into_iter()
            .map(|stored| stored.seq)
            .collect()
    }

    fn record_log(store: &EventStore, log: &[Event]) {
        for (seq, event) in (1..).zip(log) {
            store
                .record(
                    SESSION,
                    seq,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
    }

    fn grouping_after(log: &[super::super::StoredEvent], lowest: u64) -> TranscriptGrouping {
        let mut model = TranscriptModel::new();
        for stored in log.iter().filter(|row| row.seq < lowest) {
            model.observe_prior(stored.seq, &stored.event, &stored.metadata);
        }
        model.grouping()
    }

    fn numbered(log: &[Event]) -> Vec<super::super::StoredEvent> {
        (1..)
            .zip(log.iter().cloned())
            .map(|(seq, event)| super::super::StoredEvent {
                seq,
                event: std::sync::Arc::new(event),
                metadata: EventMetadata::history(),
            })
            .collect()
    }

    fn stored_values(store: &EventStore) -> Vec<(u64, String)> {
        let conn = store.hold_writer();
        let mut statement = conn
            .prepare(
                "SELECT seq, CAST(transcript_grouping AS TEXT) FROM acp_events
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
            form_elicitation("t-1"),
            message("q", None),
            switched(),
            message("r", None),
            stopped("end_turn"),
            diff_comments_prompt(),
            tool_started("t-2"),
            tool_completed("t-2"),
            stopped("end_turn"),
            prompt("three"),
            message("z", None),
            steering_capabilities(true),
            prompt("four"),
            message("steered", None),
            prompt("five"),
            message("continued", None),
            stopped("end_turn"),
        ];
        let store = EventStore::temporary_for_test(0).unwrap();
        record_log(&store, &log);
        let numbered = numbered(&log);

        let mut expected = Vec::new();
        let mut previous = TranscriptModel::new().grouping();
        for stored in &numbered {
            let state = grouping_after(&numbered, stored.seq + 1);
            if stored.seq == 1 || is_prompt(&stored.event) || state != previous {
                expected.push((stored.seq, stored_json(&state)));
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
    fn a_page_without_a_stored_state_knows_it_is_in_replayed_history() {
        let mut replayed = prompt("old");
        if let Event::UserPromptSent { origin, .. } = &mut replayed {
            *origin = crate::daemon::PromptOrigin::History;
        }
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "native".into(),
            connection_ready: false,
            native_subject: None,
        };
        let store = EventStore::temporary_for_test(0).unwrap();
        record_log(
            &store,
            &[
                Event::ConversationCompacted,
                replayed.clone(),
                assigned,
                replayed,
                prompt("live"),
            ],
        );
        let imported: Vec<_> = (1..=6)
            .map(|before| store.imported_before(SESSION, before))
            .collect();
        assert_eq!(
            imported,
            [
                None,
                Some(true),
                Some(true),
                Some(false),
                Some(true),
                Some(false)
            ]
        );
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
        let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> Vec<String> {
            let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            statement
                .query_map(params, |row| row.get(3))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let lookup = plan(LOOKUP_SQL, rusqlite::params![SESSION, 10_i64]);
        assert!(
            lookup
                .iter()
                .any(|step| step.contains("idx_acp_events_session_grouping")),
            "{lookup:?}"
        );
        let mark_unknown = plan(
            MARK_UNKNOWN_SQL,
            rusqlite::params![SESSION, 10_i64, "{}", 20_i64],
        );
        assert!(
            mark_unknown
                .iter()
                .any(|step| step.contains("seq>?") && step.contains("seq<?")),
            "the update searches the seq range: {mark_unknown:?}"
        );
    }

    #[test]
    fn retention_writes_no_state_and_opening_the_store_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = [prompt("go"), message("a", Some("m-1"))];

        let full = EventStore::open(&dir.path().join("full.db"), 0, Default::default()).unwrap();
        record_log(&full, &log);
        assert_eq!(stored_seqs(&full), [1, 2]);

        let capped =
            EventStore::open(&dir.path().join("capped.db"), 100, Default::default()).unwrap();
        record_log(&capped, &log);
        assert_eq!(stored_seqs(&capped), Vec::<u64>::new());
        assert_eq!(capped.transcript_grouping_before(SESSION, 3), None);

        drop(full);
        let reopened =
            EventStore::open(&dir.path().join("full.db"), 100, Default::default()).unwrap();
        assert_eq!(stored_seqs(&reopened), Vec::<u64>::new());
        assert_eq!(reopened.transcript_grouping_before(SESSION, 3), None);
    }

    struct RestartCase {
        name: &'static str,
        steering: Option<bool>,
        turn: Vec<Event>,
        stays_unindexed: bool,
    }

    fn turn_then(boundary: Vec<Event>) -> Vec<Event> {
        [prompt("one"), message("a", None)]
            .into_iter()
            .chain(boundary)
            .collect()
    }

    #[test]
    fn a_prompt_with_no_state_below_restarts_the_index_unless_a_steering_turn_is_running() {
        let cases = [
            RestartCase {
                name: "steering and a running turn",
                steering: Some(true),
                turn: turn_then(Vec::new()),
                stays_unindexed: true,
            },
            RestartCase {
                name: "steering and an ended turn",
                steering: Some(true),
                turn: turn_then(vec![stopped("end_turn")]),
                stays_unindexed: false,
            },
            RestartCase {
                name: "no steering and a running turn",
                steering: Some(false),
                turn: turn_then(Vec::new()),
                stays_unindexed: false,
            },
            RestartCase {
                name: "no capabilities and a running turn",
                steering: None,
                turn: turn_then(Vec::new()),
                stays_unindexed: false,
            },
            RestartCase {
                name: "steering and thinking started after an ended turn",
                steering: Some(true),
                turn: turn_then(vec![stopped("end_turn"), Event::ThinkingStarted]),
                stays_unindexed: true,
            },
            RestartCase {
                name: "steering and an incompatible agent ending the turn",
                steering: Some(true),
                turn: turn_then(vec![Event::IncompatibleAgent {
                    detail: StartupErrorDetail::InvalidProxyHello { reason: "x".into() },
                }]),
                stays_unindexed: false,
            },
            RestartCase {
                name: "steering and a startup error ending the turn",
                steering: Some(true),
                turn: turn_then(vec![Event::startup_error("boom")]),
                stays_unindexed: false,
            },
            RestartCase {
                name: "steering and no turn boundary at all",
                steering: Some(true),
                turn: Vec::new(),
                stays_unindexed: false,
            },
        ];
        for case in cases {
            let store = EventStore::temporary_for_test(0).unwrap();
            let mut log: Vec<Event> = case
                .steering
                .map(steering_capabilities)
                .into_iter()
                .chain(case.turn.iter().cloned())
                .collect();
            record_log(&store, &log);
            clear_stored_states(&store);
            assert_eq!(stored_seqs(&store), Vec::<u64>::new(), "{}", case.name);

            record_more(&store, &mut log, &[prompt("two")]);
            let prompt_seq = log.len() as u64;
            if case.stays_unindexed {
                assert_eq!(
                    stored_seqs(&store),
                    Vec::<u64>::new(),
                    "{}: the prompt stays unindexed",
                    case.name
                );
                assert_eq!(
                    store.transcript_grouping_before(SESSION, prompt_seq + 1),
                    None,
                    "{}",
                    case.name
                );
                record_more(
                    &store,
                    &mut log,
                    &[message("b", None), stopped("end_turn"), prompt("three")],
                );
            }
            let restart_seq = log.len() as u64;
            assert_eq!(
                stored_seqs(&store),
                [restart_seq],
                "{}: the index restarts at the prompt",
                case.name
            );
            assert_eq!(
                store.transcript_grouping_before(SESSION, restart_seq + 1),
                Some(grouping_after(&numbered(&log), restart_seq + 1)),
                "{}",
                case.name
            );
        }
    }

    fn fail_updates(store: &EventStore, when: &str) {
        store
            .hold_writer()
            .execute_batch(&format!(
                "CREATE TRIGGER fail_grouping_write BEFORE UPDATE OF transcript_grouping ON acp_events
                 {when} BEGIN SELECT RAISE(ABORT, 'x'); END"
            ))
            .unwrap();
    }

    #[test]
    fn a_failed_state_write_marks_the_row_unknown_and_a_later_prompt_restarts_the_index() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store
            .record(
                SESSION,
                1,
                &prompt("go"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        fail_updates(
            &store,
            r#"WHEN NEW.transcript_grouping NOT LIKE '%"g":null%'"#,
        );
        store
            .record(
                SESSION,
                2,
                &message("a", Some("m-1")),
                &EventMetadata::history(),
            )
            .unwrap();

        assert_eq!(recorded_seqs(&store), [1, 2]);
        assert!(
            stored_seqs(&store).contains(&2),
            "{:?}",
            stored_seqs(&store)
        );
        assert_eq!(store.transcript_grouping_before(SESSION, 3), None);

        store
            .hold_writer()
            .execute_batch("DROP TRIGGER fail_grouping_write")
            .unwrap();
        store
            .record(
                SESSION,
                3,
                &prompt("two"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let log = [prompt("go"), message("a", Some("m-1")), prompt("two")];
        assert_eq!(
            store.transcript_grouping_before(SESSION, 4),
            Some(grouping_after(&numbered(&log), 4))
        );
    }

    #[test]
    fn an_event_is_not_stored_when_its_state_cannot_be_marked_unknown() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store
            .record(
                SESSION,
                1,
                &prompt("go"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        let after_prompt = grouping_after(&numbered(&[prompt("go")]), 2);
        fail_updates(&store, "");

        let result = store.record(
            SESSION,
            2,
            &message("a", Some("m-1")),
            &EventMetadata::history(),
        );

        assert!(result.is_err(), "the event was recorded without its state");
        assert_eq!(recorded_seqs(&store), [1]);
        assert_eq!(stored_seqs(&store), [1]);
        assert_eq!(
            store.transcript_grouping_before(SESSION, 3),
            Some(after_prompt)
        );
    }

    fn store_with_a_stateful_progress_row() -> EventStore {
        let store = EventStore::temporary_for_test(0).unwrap();
        record_log(
            &store,
            &[prompt("go"), message("x", None), progress("run", 1)],
        );
        assert!(
            stored_seqs(&store).contains(&3),
            "the progress row must carry a state: {:?}",
            stored_seqs(&store)
        );
        store
    }

    #[test]
    fn a_failed_repair_of_a_replaced_progress_row_clears_every_stored_state() {
        let store = store_with_a_stateful_progress_row();
        fail_updates(&store, "WHEN NEW.transcript_grouping IS NOT NULL");

        store
            .record(
                SESSION,
                4,
                &progress("run", 2),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();

        assert_eq!(recorded_seqs(&store), [1, 2, 4]);
        assert_eq!(stored_seqs(&store), Vec::<u64>::new());
        for lowest in 1..=5 {
            assert_eq!(
                store.transcript_grouping_before(SESSION, lowest),
                None,
                "lowest {lowest}"
            );
        }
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
                "a failed handoff below, between messages",
                vec![message("x", None), handoff_failed(1)],
                Some(message("y", None)),
                true,
            ),
            DeleteCase {
                name: "a failed handoff above, between messages",
                log: vec![
                    prompt("go"),
                    message("x", None),
                    progress("r", 1),
                    handoff_failed(1),
                    message("y", None),
                    progress("r", 2),
                    message("tail", None),
                ],
                unknown_lowest: vec![6, 7, 8],
            },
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
            DeleteCase {
                name: "a prompt already recorded bounds the unknown stretch",
                log: vec![
                    prompt("go"),
                    message("x", None),
                    progress("r", 1),
                    message("y", None),
                    message("z", Some("m-1")),
                    diff_comments_prompt(),
                    message("w", None),
                    progress("r", 2),
                    message("tail", None),
                ],
                unknown_lowest: vec![5, 6],
            },
            DeleteCase {
                name: "with no prompt yet the stretch stays unknown until one arrives",
                log: vec![
                    prompt("go"),
                    message("x", None),
                    progress("r", 1),
                    message("y", None),
                    message("z", Some("m-1")),
                    progress("r", 2),
                    message("tail", None),
                    diff_comments_prompt(),
                    message("after", None),
                ],
                unknown_lowest: (5..=8).collect(),
            },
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
            let retained = store.replay_from(SESSION, 0).unwrap();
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
                .filter(|row| matches!(row.event.as_ref(), Event::WorkflowRunProgress { .. }))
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
