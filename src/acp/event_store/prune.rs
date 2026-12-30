//! Deleting old history on request, and the space the store takes on disk.

use std::path::Path;

use anyhow::Result;

use super::EventStore;

/// What a prune would delete.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrunePlan {
    pub events: u64,
    pub sessions: u64,
}

/// Size of the database at `db_path` together with its `-wal`.
pub fn store_bytes(_db_path: &Path) -> u64 {
    0
}

impl EventStore {
    pub fn prune_plan(&self, _before_ms: i64) -> Result<PrunePlan> {
        Ok(PrunePlan::default())
    }

    /// Returns how many events were deleted.
    pub fn prune_before(&self, _session_id: &str, _before_ms: i64) -> Result<usize> {
        Ok(0)
    }

    /// Returns false when the file could not be shrunk.
    pub fn shrink(&self) -> Result<bool> {
        Ok(false)
    }

    pub fn size_bytes(&self) -> u64 {
        store_bytes(&self.db_path)
    }

    /// Empty space inside the database file.
    pub fn unused_bytes(&self) -> Result<u64> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use std::ops::RangeInclusive;

    use super::super::test_support::*;
    use super::*;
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
            let kept = seqs(&store.replay_from(session, 0));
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
        let kept = seqs(&store.replay_from("s-1", 0));
        let outside_the_floor: Vec<u64> = kept.iter().copied().filter(|seq| *seq <= 10).collect();
        assert_eq!(outside_the_floor, [1, 2, 6, 7, 8, 9]);
        assert_eq!(kept.len(), 1_006);
    }
}
