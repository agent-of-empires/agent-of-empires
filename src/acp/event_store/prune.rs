//! Deleting old history on request, and the space the store takes on disk.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::{
    prune_completed_pairs, prune_superseded_turn_starts, transcript_checkpoint,
    transcript_grouping, EventStore, RETENTION_PINNED_EVENT_DISCRIMINANTS,
};
use crate::events;

/// A prune never deletes a session's newest events, this many of them.
const KEPT_EVENTS: usize = 1000;

/// The control fold reads only the unbroken end of the log. It needs the last turn to know
/// whether the session is working or parked, and the one before to know how that began.
const KEPT_TURNS: usize = 2;

/// Seqs deleted per transaction, so other sessions can write in between.
const BATCH: i64 = 5_000;
const BATCH_PAUSE: Duration = Duration::from_millis(1);

/// What a prune would delete.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrunePlan {
    pub events: u64,
    pub sessions: u64,
}

impl PrunePlan {
    fn add(&mut self, events: u64) {
        self.events += events;
        self.sessions += u64::from(events > 0);
    }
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

/// Where the last [`KEPT_TURNS`] turns begin, or `None` when AoE never ran one.
fn kept_turns_start(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
) -> rusqlite::Result<Option<i64>> {
    let newest = |kind: &str, qualified: &str, below: i64| {
        conn.query_row(
            &format!(
                "SELECT seq FROM {events}
                 WHERE session_id = ?1 AND seq < ?2 AND discriminant = '{kind}'
                   AND (scope = 0 OR json_extract(qualification_json, '{qualified}') IS NOT NULL)
                 ORDER BY seq DESC LIMIT 1",
                events = schema.events_table()
            ),
            params![session_id, below],
            |row| row.get::<_, i64>(0),
        )
        .optional()
    };
    let mut start = None;
    for _ in 0..KEPT_TURNS {
        let below = start.unwrap_or(i64::MAX);
        let Some(admitted) = newest("ThinkingStarted", "$.operation", below)? else {
            break;
        };
        let prompt = newest("UserPromptSent", "$.host_action", admitted)?.max(newest(
            "UserDiffCommentsPrompt",
            "$.host_action",
            admitted,
        )?);
        start = Some(prompt.unwrap_or(admitted));
    }
    Ok(start)
}

/// The last seq a prune may delete: below the first event at or after `before_ms`, outside
/// the newest [`KEPT_EVENTS`], and before the last turns. `None` when nothing may go.
fn prune_cutoff(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    before_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    let Some(floor) = events::try_retention_cutoff(conn, schema, session_id, KEPT_EVENTS)? else {
        return Ok(None);
    };
    let Some(turns) = kept_turns_start(conn, schema, session_id)? else {
        return Ok(None);
    };
    let floor = floor.min(turns - 1);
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
    /// Approximate: counts the ended approvals and background work a prune also deletes only
    /// when there is nothing else, so an empty plan means a prune deletes nothing.
    pub fn prune_plan(&self, before_ms: i64) -> Result<PrunePlan> {
        let sessions = self.stored_sessions()?;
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
        let mut cutoffs = Vec::new();
        for session_id in sessions {
            let Some(cutoff) = prune_cutoff(&conn, &self.schema, &session_id, before_ms)? else {
                continue;
            };
            let events: i64 =
                count.query_row(params![session_id, cutoff, pinned], |row| row.get(0))?;
            plan.add(events as u64);
            cutoffs.push((session_id, cutoff));
        }
        drop(count);
        drop(conn);
        if plan.events == 0 {
            for (session_id, cutoff) in cutoffs {
                let mut conn = self.conn();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                plan.add(self.prune_ended(&tx, &session_id, cutoff)? as u64);
                tx.rollback()?;
            }
        }
        Ok(plan)
    }

    fn prune_ended(&self, conn: &Connection, session_id: &str, cutoff: i64) -> Result<usize> {
        Ok(
            prune_completed_pairs(conn, &self.schema, session_id, cutoff)?
                + prune_superseded_turn_starts(conn, &self.schema, session_id, cutoff)?,
        )
    }

    pub fn stored_sessions(&self) -> Result<Vec<String>> {
        let topics = events::try_all_topic_seqs(&self.reader(), &self.schema)?;
        Ok(topics
            .into_iter()
            .map(|(session_id, _)| session_id)
            .collect())
    }

    /// Adds each committed delete to `deleted`, so a failure still tells what is gone.
    pub fn prune_before(&self, session_id: &str, before_ms: i64, deleted: &mut u64) -> Result<()> {
        let (mut after, cutoff) = {
            let conn = self.reader();
            let Some(cutoff) = prune_cutoff(&conn, &self.schema, session_id, before_ms)? else {
                return Ok(());
            };
            let first = events::try_lowest_seq(&conn, &self.schema, session_id)?.unwrap_or(1);
            (first as i64 - 1, cutoff)
        };
        while after < cutoff {
            let through = cutoff.min(after + BATCH);
            *deleted += self.prune_batch(session_id, before_ms, cutoff, |tx| {
                let pruned = events::prune_through(
                    tx,
                    &self.schema,
                    session_id,
                    after,
                    through,
                    RETENTION_PINNED_EVENT_DISCRIMINANTS,
                )?;
                if pruned > 0 {
                    events::prune_attachments_through(
                        tx,
                        &self.schema,
                        session_id,
                        after,
                        through,
                    )?;
                }
                Ok(pruned)
            })?;
            after = through;
        }
        *deleted += self.prune_batch(session_id, before_ms, cutoff, |tx| {
            self.prune_ended(tx, session_id, cutoff)
        })?;
        Ok(())
    }

    /// Deletes nothing once an event at `cutoff` is as new as `before_ms`: the log was replaced
    /// since the cutoff was read.
    fn prune_batch(
        &self,
        session_id: &str,
        before_ms: i64,
        cutoff: i64,
        delete: impl FnOnce(&Connection) -> Result<usize>,
    ) -> Result<u64> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let newest_to_delete: Option<i64> = tx
            .query_row(
                &format!(
                    "SELECT created_at FROM {events}
                     WHERE session_id = ?1 AND seq <= ?2 ORDER BY seq DESC LIMIT 1",
                    events = self.schema.events_table()
                ),
                params![session_id, cutoff],
                |row| row.get(0),
            )
            .optional()?;
        if newest_to_delete.is_none_or(|created_at| created_at >= before_ms) {
            return Ok(0);
        }
        let deleted = delete(&tx)?;
        if deleted == 0 {
            return Ok(0);
        }
        transcript_checkpoint::delete(&tx, session_id)?;
        transcript_grouping::clear_session(&tx, session_id)?;
        tx.commit()?;
        drop(conn);
        self.bump_revision();
        std::thread::sleep(BATCH_PAUSE);
        Ok(deleted as u64)
    }

    /// Returns false when the file could not be shrunk.
    pub fn shrink(&self) -> Result<bool> {
        let conn = self.conn();
        let vacuumed = conn.execute_batch("VACUUM");
        // A failed VACUUM leaves its copy in the write-ahead log.
        let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        vacuumed.context("vacuum the event store")?;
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
    use super::super::test_support::*;
    use super::*;
    use crate::acp::event_store::AttachmentBlob;
    use crate::acp::state::{BackgroundTaskStatus, Event};
    use crate::daemon::PromptAttachmentKind;

    const BEFORE: i64 = 5_000;
    const OLD: i64 = BEFORE - 1;

    fn stamp(store: &EventStore, session_id: &str, rows: std::ops::RangeInclusive<u64>, at: i64) {
        store
            .hold_writer()
            .execute(
                "UPDATE acp_events SET created_at = ?1
                 WHERE session_id = ?2 AND seq BETWEEN ?3 AND ?4",
                rusqlite::params![at, session_id, *rows.start() as i64, *rows.end() as i64],
            )
            .unwrap();
    }

    fn prune(store: &EventStore, session: &str) -> u64 {
        let mut deleted = 0;
        store.prune_before(session, BEFORE, &mut deleted).unwrap();
        deleted
    }

    #[test]
    fn only_rows_before_the_date_and_outside_the_last_1000_are_deleted() {
        // (session, runs of (rows, created_at), rows deleted)
        let cases: [(&str, &[(u64, i64)], u64); 6] = [
            ("date", &[(300, OLD), (1_700, BEFORE)], 300),
            ("floor", &[(1_500, OLD), (100, BEFORE)], 600),
            ("small", &[(900, OLD)], 0),
            ("all-old", &[(1_200, OLD)], 200),
            ("batches", &[(6_100, OLD)], 5_100),
            (
                "late-stamp",
                &[(100, OLD), (1, BEFORE), (200, OLD), (1_200, BEFORE)],
                100,
            ),
        ];
        let store = EventStore::temporary_for_test(0).unwrap();
        for (session, runs, _) in cases {
            let rows: u64 = runs.iter().map(|(rows, _)| rows).sum();
            let mut log = vec![agent_chunk("x"); rows as usize - 1];
            log.push(Event::ThinkingStarted);
            store.test_record_all(session, &log);
            let mut first = 1;
            for &(rows, at) in runs {
                stamp(&store, session, first..=first + rows - 1, at);
                first += rows;
            }
        }
        let blob = AttachmentBlob {
            id: "blob".into(),
            kind: PromptAttachmentKind::Image,
            mime_type: "image/png".into(),
            name: None,
            data: vec![1],
        };
        assert!(store.record_attachment("batches", 5_050, &blob));
        let plan = store.prune_plan(BEFORE).unwrap();
        for (session, runs, deleted) in cases {
            let rows: u64 = runs.iter().map(|(rows, _)| rows).sum();
            let count = prune(&store, session);
            let kept = seqs(&store.replay_from(session, 0).unwrap());
            let expected: Vec<u64> = (deleted + 1..=rows).collect();
            assert_eq!(kept, expected, "{session}");
            assert_eq!(count, deleted, "{session}");
        }
        let expected = PrunePlan {
            events: 6_300,
            sessions: 5,
        };
        assert_eq!(plan, expected);
        assert!(store.load_attachment("batches", "blob").is_none());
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
                label: None,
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
        for task in ["armed", "ended"] {
            log.push(Event::MonitorArmed {
                description: None,
                timeout_ms: None,
                tool_call_id: Some(task.into()),
            });
            log.push(Event::MonitorTaskStarted {
                tool_call_id: task.into(),
                task_id: task.into(),
                timeout_ms: None,
            });
        }
        log.push(Event::BackgroundTaskFinished {
            task_id: "ended".into(),
            status: Some(BackgroundTaskStatus::Stopped),
            exit_code: None,
            ended_at: None,
        });
        log.extend(vec![agent_chunk("x"); 999]);
        log.push(Event::ThinkingStarted);
        let store = EventStore::temporary_for_test(0).unwrap();
        record_projection(&store, "s-1", 1, log);
        stamp(&store, "s-1", 1..=1_015, OLD);
        prune(&store, "s-1");
        let kept = seqs(&store.replay_from("s-1", 0).unwrap());
        let outside_the_floor: Vec<u64> = kept.iter().copied().filter(|seq| *seq <= 15).collect();
        assert_eq!(outside_the_floor, [1, 2, 6, 7, 8, 9, 12]);
        assert_eq!(kept.len(), 1_007);
    }

    #[test]
    fn a_plan_is_empty_only_when_a_prune_deletes_nothing() {
        let turn = |ordinal| Event::TurnStarted {
            generation: 1,
            ordinal,
        };
        let mut log = vec![
            approval("done"),
            approval_resolved("done"),
            turn(1),
            turn(2),
        ];
        log.extend(vec![agent_chunk("x"); 999]);
        log.push(Event::ThinkingStarted);
        let store = EventStore::temporary_for_test(0).unwrap();
        store.test_record_all("s-1", &log);
        stamp(&store, "s-1", 1..=1_004, OLD);
        let expected = PrunePlan {
            events: 3,
            sessions: 1,
        };
        assert_eq!(store.prune_plan(BEFORE).unwrap(), expected);
        assert_eq!(prune(&store, "s-1"), 3);
        assert_eq!(store.prune_plan(BEFORE).unwrap(), PrunePlan::default());
    }

    #[test]
    fn a_log_replaced_during_the_prune_keeps_its_new_events() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store.test_record_all("s-1", &vec![agent_chunk("new"); 3]);
        let delete = |tx: &Connection| Ok(tx.execute("DELETE FROM acp_events", [])?);
        let prune = |cutoff| store.prune_batch("s-1", BEFORE, cutoff, delete).unwrap();
        stamp(&store, "s-1", 1..=3, BEFORE);
        assert_eq!([prune(0), prune(1), prune(3), prune(1_100)], [0; 4]);
        assert_eq!(seqs(&store.replay_from("s-1", 0).unwrap()), [1, 2, 3]);
        stamp(&store, "s-1", 1..=1, OLD);
        assert_eq!([prune(2), prune(1)], [0, 3]);
    }

    #[test]
    fn a_prune_never_makes_a_known_session_state_unknown() {
        let limited = || Event::RateLimit {
            info: crate::acp::state::RateLimitInfo::undated(),
        };
        let turn = |tail: Vec<Event>| {
            let start = vec![user_prompt("go"), Event::ThinkingStarted];
            [start, tail].concat()
        };
        let ended = || turn(vec![stopped("prompt_complete")]);
        let long = |tail: Vec<Event>| {
            let work = vec![agent_chunk("x"); 1_100];
            [ended(), ended(), turn([work, tail].concat())].concat()
        };
        let imported = vec![agent_chunk("x"); 1_500];
        type Record = fn(&EventStore, &str, u64, Vec<Event>);
        let live: Record = record_projection;
        let history: Record = record_from;
        for (case, record, log, rows) in [
            ("open", live, long(vec![]), 3),
            ("steered", live, long(vec![user_prompt("steer")]), 3),
            ("ended", live, long(vec![stopped("prompt_complete")]), 3),
            (
                "limited",
                live,
                long(vec![limited(), stopped("rate_limited")]),
                3,
            ),
            ("cut-short", live, long(vec![limited()]), 3),
            ("imported", history, imported, 0),
        ] {
            let store = EventStore::temporary_for_test(0).unwrap();
            let last = log.len() as u64;
            record(&store, case, 1, log);
            stamp(&store, case, 1..=last, OLD);
            let state = || {
                store.control_cache().forget(case);
                format!(
                    "{:?} {:?} {:?} {:?}",
                    store.has_open_turn(case).unwrap(),
                    store.has_unsuccessful_main_outcome(case).unwrap(),
                    store.rate_limit_park(case).unwrap(),
                    store.rate_limited_turn_prompt(case).unwrap(),
                )
            };
            let before = state();
            let deleted = prune(&store, case);
            assert_eq!(state(), before, "{case}");
            assert_eq!(deleted, rows, "{case}");
        }
    }
}
