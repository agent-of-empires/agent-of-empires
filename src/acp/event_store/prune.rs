//! Deleting old history on request, and the space the store takes on disk.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::{
    prune_completed_pairs, prune_superseded_turn_starts, transcript_checkpoint,
    transcript_grouping, EventStore, RETENTION_PINNED_EVENT_DISCRIMINANTS,
};
use crate::events;

/// A prune never deletes a session's newest events, this many of them.
const KEPT_EVENTS: usize = 1000;

/// What a prune would delete.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrunePlan {
    pub events: u64,
    pub sessions: u64,
}

/// Size of the database at `db_path` together with its `-wal`.
pub fn store_bytes(db_path: &Path) -> u64 {
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    [db_path, Path::new(&wal)]
        .iter()
        .filter_map(|path| path.metadata().ok())
        .map(|file| file.len())
        .sum()
}

/// Where the newest admitted turn begins. Without it the control fold can't tell whether the
/// session is still working.
fn last_turn_start(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
) -> rusqlite::Result<Option<i64>> {
    let newest = |kinds: &str, qualified: &str, below: i64| {
        conn.query_row(
            &format!(
                "SELECT seq FROM {events}
                 WHERE session_id = ?1 AND seq < ?2 AND discriminant IN ({kinds})
                   AND (scope = 0 OR json_extract(qualification_json, '{qualified}') IS NOT NULL)
                 ORDER BY seq DESC LIMIT 1",
                events = schema.events_table()
            ),
            params![session_id, below],
            |row| row.get::<_, i64>(0),
        )
        .optional()
    };
    let Some(admitted) = newest("'ThinkingStarted'", "$.operation", i64::MAX)? else {
        return Ok(None);
    };
    let prompts = "'UserPromptSent', 'UserDiffCommentsPrompt'";
    let prompt = newest(prompts, "$.host_action", admitted)?;
    Ok(Some(prompt.unwrap_or(admitted)))
}

/// The last seq a prune may delete: below the first event at or after `before_ms`, outside
/// the newest [`KEPT_EVENTS`], and before the last turn.
fn prune_cutoff(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    before_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    let Some(floor) = events::try_retention_cutoff(conn, schema, session_id, KEPT_EVENTS)? else {
        return Ok(None);
    };
    let floor = match last_turn_start(conn, schema, session_id)? {
        Some(start) => floor.min(start - 1),
        None => floor,
    };
    // `NOT IN` stays on indexes and skips recent history, and stamps need not rise with `seq`.
    let first_recent: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT seq FROM {events}
                 WHERE session_id = ?1 AND seq <= ?3 AND rowid NOT IN (
                     SELECT rowid FROM {events} WHERE session_id = ?1 AND created_at < ?2)
                 ORDER BY seq LIMIT 1",
                events = schema.events_table()
            ),
            params![session_id, before_ms, floor],
            |row| row.get(0),
        )
        .optional()?;
    Ok(Some(first_recent.map_or(floor, |seq| seq - 1)))
}

impl EventStore {
    /// Approximate: leaves out the ended approvals and background work a prune also deletes.
    pub fn prune_plan(&self, before_ms: i64) -> Result<PrunePlan> {
        let conn = self.reader();
        let pinned = serde_json::to_string(RETENTION_PINNED_EVENT_DISCRIMINANTS)?;
        // Another index would read `discriminant` from the row, past `event_json`.
        let mut count = conn.prepare(&format!(
            "SELECT COUNT(*) FROM {events} INDEXED BY idx_{events}_session_discriminant_seq
             WHERE session_id = ?1 AND seq <= ?2
               AND (discriminant IS NULL OR discriminant NOT IN (SELECT value FROM json_each(?3)))",
            events = self.schema.events_table()
        ))?;
        let mut plan = PrunePlan::default();
        for (session_id, _) in events::try_all_topic_seqs(&conn, &self.schema)? {
            let Some(cutoff) = prune_cutoff(&conn, &self.schema, &session_id, before_ms)? else {
                continue;
            };
            let events: i64 =
                count.query_row(params![session_id, cutoff, pinned], |row| row.get(0))?;
            if events > 0 {
                plan.events += events as u64;
                plan.sessions += 1;
            }
        }
        Ok(plan)
    }

    pub fn stored_sessions(&self) -> Result<Vec<String>> {
        let topics = events::try_all_topic_seqs(&self.reader(), &self.schema)?;
        Ok(topics
            .into_iter()
            .map(|(session_id, _)| session_id)
            .collect())
    }

    /// Returns how many events were deleted.
    pub fn prune_before(&self, session_id: &str, before_ms: i64) -> Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(cutoff) = prune_cutoff(&tx, &self.schema, session_id, before_ms)? else {
            return Ok(0);
        };
        let deleted = events::prune_through(
            &tx,
            &self.schema,
            session_id,
            cutoff,
            RETENTION_PINNED_EVENT_DISCRIMINANTS,
        )? + prune_completed_pairs(&tx, &self.schema, session_id, cutoff)?
            + prune_superseded_turn_starts(&tx, &self.schema, session_id, cutoff)?;
        if deleted == 0 {
            return Ok(0);
        }
        transcript_checkpoint::delete(&tx, session_id)?;
        transcript_grouping::clear_session(&tx, session_id)?;
        tx.commit()?;
        self.bump_revision();
        Ok(deleted)
    }

    /// Returns false when the file could not be shrunk.
    pub fn shrink(&self) -> Result<bool> {
        let conn = self.conn();
        conn.execute_batch("VACUUM")
            .context("vacuum the event store")?;
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        Ok(busy == 0)
    }

    pub fn size_bytes(&self) -> u64 {
        store_bytes(&self.db_path)
    }

    /// How much a shrink could give back.
    pub fn unused_bytes(&self) -> Result<u64> {
        let used: i64 = self.reader().query_row(
            "SELECT (page_count - freelist_count) * page_size
             FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
            [],
            |row| row.get(0),
        )?;
        Ok(self.size_bytes().saturating_sub(u64::try_from(used)?))
    }
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use super::super::test_support::*;
    use super::*;
    use crate::acp::event_store::ControlKnowledge;
    use crate::acp::state::Event;

    const BEFORE: i64 = 5_000;
    const OLD: i64 = BEFORE - 1;

    fn stamp(store: &EventStore, session: &str, rows: RangeInclusive<u64>, at: i64) {
        store
            .hold_writer()
            .execute(
                "UPDATE acp_events SET created_at = ?1
                 WHERE session_id = ?2 AND seq BETWEEN ?3 AND ?4",
                rusqlite::params![at, session, *rows.start() as i64, *rows.end() as i64],
            )
            .unwrap();
    }

    #[test]
    fn only_rows_before_the_date_and_outside_the_last_1000_are_deleted() {
        // (session, runs of (rows, created_at), rows deleted)
        let cases: [(&str, &[(u64, i64)], u64); 5] = [
            ("date", &[(300, OLD), (1_700, BEFORE)], 300),
            ("floor", &[(1_500, OLD), (100, BEFORE)], 600),
            ("small", &[(900, OLD)], 0),
            ("all-old", &[(1_200, OLD)], 200),
            (
                "late-stamp",
                &[(100, OLD), (1, BEFORE), (200, OLD), (1_200, BEFORE)],
                100,
            ),
        ];
        let store = EventStore::temporary_for_test(0).unwrap();
        for (session, runs, _) in cases {
            let rows: u64 = runs.iter().map(|(rows, _)| rows).sum();
            store.test_record_all(session, &vec![agent_chunk("x"); rows as usize]);
            let mut first = 1;
            for &(rows, at) in runs {
                stamp(&store, session, first..=first + rows - 1, at);
                first += rows;
            }
        }
        let plan = store.prune_plan(BEFORE).unwrap();
        for (session, runs, deleted) in cases {
            let rows: u64 = runs.iter().map(|(rows, _)| rows).sum();
            let count = store.prune_before(session, BEFORE).unwrap() as u64;
            let kept = seqs(&store.replay_from(session, 0).unwrap());
            let expected: Vec<u64> = (deleted + 1..=rows).collect();
            assert_eq!(kept, expected, "{session}");
            assert_eq!(count, deleted, "{session}");
        }
        let expected = PrunePlan {
            events: 1_200,
            sessions: 4,
        };
        assert_eq!(plan, expected);
    }

    #[test]
    fn old_rows_a_session_still_needs_survive() {
        let turn = |ordinal| Event::TurnStarted {
            generation: 1,
            ordinal,
        };
        let mut log = vec![
            approval("open"),
            elicitation("open"),
            approval("done"),
            approval_resolved("done"),
            turn(1),
            turn(2),
            Event::PromptCapabilities {
                image: true,
                audio: false,
                embedded_context: false,
                load_session: None,
                steering: false,
            },
            Event::BackgroundTaskStarted {
                task_id: "task".into(),
                tool_call_id: None,
                description: None,
                workflow: None,
                started_at: None,
            },
            Event::BackgroundAgentLaunched {
                agent_id: "agent".into(),
                tool_call_id: "tc".into(),
                description: String::new(),
                prompt: String::new(),
                model: String::new(),
                output_file: String::new(),
                workflow: None,
                started_at: crate::time::Timestamp::now(),
            },
            agent_chunk("old"),
        ];
        log.extend(vec![agent_chunk("x"); 1_000]);
        let store = EventStore::temporary_for_test(0).unwrap();
        store.test_record_all("s-1", &log);
        stamp(&store, "s-1", 1..=1_010, OLD);
        store.prune_before("s-1", BEFORE).unwrap();
        let kept = seqs(&store.replay_from("s-1", 0).unwrap());
        let outside_the_floor: Vec<u64> = kept.iter().copied().filter(|seq| *seq <= 10).collect();
        assert_eq!(outside_the_floor, [1, 2, 6, 7, 8, 9]);
        assert_eq!(kept.len(), 1_006);
    }

    #[test]
    fn a_long_last_turn_is_kept_from_its_prompt() {
        let turn = |tail: Vec<Event>| {
            let mut log = vec![user_prompt("earlier"), stopped("prompt_complete")];
            log.extend([user_prompt("go"), Event::ThinkingStarted]);
            log.extend(vec![agent_chunk("x"); 1_100]);
            log.extend(tail);
            log
        };
        let limited = || Event::RateLimit {
            info: crate::acp::state::RateLimitInfo::undated(),
        };
        for (case, tail) in [
            ("open", vec![]),
            ("steered", vec![user_prompt("steer")]),
            ("ended", vec![stopped("prompt_complete")]),
            ("limited", vec![limited(), stopped("rate_limited")]),
        ] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let log = turn(tail);
            let rows = log.len() as u64;
            record_projection(&store, case, 1, log);
            stamp(&store, case, 1..=rows, OLD);
            let state = || {
                store.control_cache().forget(case);
                let park = store.rate_limit_park(case).unwrap();
                let parked = matches!(park, ControlKnowledge::Known(Some(_)));
                format!(
                    "{:?} {:?} {park:?} {:?}",
                    store.has_open_turn(case).unwrap(),
                    store.has_unsuccessful_main_outcome(case).unwrap(),
                    parked.then(|| store.rate_limited_turn_prompt(case).unwrap()),
                )
            };
            let before = state();
            let deleted = store.prune_before(case, BEFORE).unwrap();
            assert_eq!(state(), before, "{case}");
            assert_eq!(deleted, 2, "{case}");
        }
    }
}
