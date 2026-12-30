//! Prunes every session's old history, then gives the space back.

use tracing::{info, warn};

use super::control_cache::ControlStateCache;
use super::event_store::EventStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneResult {
    Shrunk,
    NotShrunk,
    DeleteFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOutcome {
    pub events: u64,
    pub sessions: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub result: PruneResult,
}

/// Blocking.
pub fn run(store: &EventStore, cache: &ControlStateCache, before_ms: i64) -> PruneOutcome {
    let bytes_before = store.size_bytes();
    let (mut events, mut sessions) = (0, 0);
    let result = 'prune: {
        let stored = match store.stored_sessions() {
            Ok(stored) => stored,
            Err(e) => {
                warn!(target: "acp.event_store", "list sessions to prune: {e:#}");
                break 'prune PruneResult::DeleteFailed;
            }
        };
        for session_id in stored {
            match cache.prune(store, &session_id, before_ms) {
                Ok(0) => {}
                Ok(deleted) => {
                    events += deleted as u64;
                    sessions += 1;
                }
                Err(e) => {
                    warn!(target: "acp.event_store", session = %session_id, "prune history: {e:#}");
                    break 'prune PruneResult::DeleteFailed;
                }
            }
            std::thread::yield_now();
        }
        match store.shrink() {
            Ok(true) => PruneResult::Shrunk,
            Ok(false) => PruneResult::NotShrunk,
            Err(e) => {
                warn!(target: "acp.event_store", "shrink after prune: {e:#}");
                PruneResult::NotShrunk
            }
        }
    };
    let outcome = PruneOutcome {
        events,
        sessions,
        bytes_before,
        bytes_after: store.size_bytes(),
        result,
    };
    info!(target: "acp.event_store", ?outcome, "pruned history");
    outcome
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::acp::state::test_support::{chunk, prompt, stopped};
    use crate::acp::state::Event;
    use crate::acp::transcript::TranscriptModel;
    use crate::acp::transcript_rung;

    const BEFORE: i64 = 5_000;
    const OLD: i64 = BEFORE - 1;

    fn stamp_all_old(store: &EventStore) {
        store
            .hold_writer()
            .execute("UPDATE acp_events SET created_at = ?1", [OLD])
            .unwrap();
    }

    /// A turn every 7 events, so grouping states are stored along the log.
    fn record_turns(store: &EventStore, session: &str, rows: u64) {
        for seq in 1..=rows {
            let event = match seq % 7 {
                1 => prompt("go"),
                0 => stopped("end_turn"),
                _ => chunk("x"),
            };
            store.record(session, seq, &event).unwrap();
        }
    }

    #[test]
    fn a_pruned_session_keeps_nothing_summarised_from_deleted_rows() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let cache = ControlStateCache::new();
        record_turns(&store, "pruned", 2_100);
        record_turns(&store, "kept", 1_000);
        stamp_all_old(&store);
        cache.ensure_transcript_rung(&store, "kept").unwrap();
        let grouping = |session| store.transcript_grouping_before(session, u64::MAX);
        let kept_grouping = grouping("kept");
        assert!(kept_grouping.is_some() && grouping("pruned").is_some());
        let revision = store.revision();

        let release = cache.test_hold_gate("pruned");
        let read = store.rows_read();
        std::thread::scope(|scope| {
            let build = scope.spawn(|| cache.ensure_transcript_rung(&store, "pruned").unwrap());
            let reading = store.wait_rows_read_above(read + 999, Duration::from_secs(10));
            let prune = scope.spawn(|| run(&store, &cache, BEFORE));
            // A prune outside the build flight deletes now, under the held build.
            let deadline = Instant::now() + Duration::from_millis(500);
            while store.lowest_seq("pruned") == Some(1) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(release);
            assert!(reading, "the build never read the log");
            build.join().unwrap();
            prune.join().unwrap();
        });

        let rung = |session| store.load_transcript_checkpoint(session, u64::MAX).unwrap();
        assert_eq!(rung("pruned"), None);
        assert_eq!(grouping("pruned"), None);
        assert!(store.revision() > revision);
        assert_eq!(rung("kept").map(|(seq, _)| seq), Some(1_000));
        assert_eq!(grouping("kept"), kept_grouping);
        cache.ensure_transcript_rung(&store, "pruned").unwrap();
        let (_, rebuilt) = transcript_rung::load(&store, "pruned", 2_000)
            .unwrap()
            .unwrap();
        let mut retained = TranscriptModel::new();
        for (seq, event) in store.replay_through("pruned", 0, 2_000) {
            retained.observe_prior(seq, &event);
        }
        assert_eq!(rebuilt.prefix_state(), retained.prefix_state());
    }

    /// 500 deletable rows of 8 kB each, all in the main file.
    fn bulky_store() -> (tempfile::TempDir, PathBuf, EventStore) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        let store = EventStore::open(&path, 0).unwrap();
        let mut log = vec![chunk(&"x".repeat(8_000)); 500];
        log.extend(vec![chunk("x"); 1_000]);
        store.test_record_all("s-1", &log);
        stamp_all_old(&store);
        store
            .hold_writer()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        (dir, path, store)
    }

    fn main_bytes(path: &Path) -> u64 {
        path.metadata().unwrap().len()
    }

    fn disk_bytes(path: &Path) -> u64 {
        let wal = path.with_file_name("acp_events.db-wal");
        main_bytes(path) + wal.metadata().map_or(0, |wal| wal.len())
    }

    #[test]
    fn a_prune_shrinks_the_file_and_reports_both_sizes() {
        let (_dir, path, store) = bulky_store();
        let (main, total) = (main_bytes(&path), disk_bytes(&path));
        let outcome = run(&store, &ControlStateCache::new(), BEFORE);
        let expected = PruneOutcome {
            events: 500,
            sessions: 1,
            bytes_before: total,
            bytes_after: disk_bytes(&path),
            result: PruneResult::Shrunk,
        };
        assert_eq!(outcome, expected);
        assert!(main_bytes(&path) + 3_000_000 < main);
        assert!(outcome.bytes_after < outcome.bytes_before);
    }

    #[test]
    fn a_file_held_by_a_reader_shrinks_on_the_next_run() {
        let (_dir, path, store) = bulky_store();
        let main = main_bytes(&path);
        store
            .hold_writer()
            .busy_timeout(Duration::from_millis(50))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        reader
            .query_row("SELECT COUNT(*) FROM acp_events", [], |_| Ok(()))
            .unwrap();
        let cache = ControlStateCache::new();
        let held = run(&store, &cache, BEFORE);
        assert_eq!(
            (held.result, held.events, held.sessions),
            (PruneResult::NotShrunk, 500, 1)
        );
        assert_eq!(store.lowest_seq("s-1"), Some(501));

        drop(reader);
        let again = run(&store, &cache, BEFORE);
        assert_eq!(
            (again.result, again.events, again.sessions),
            (PruneResult::Shrunk, 0, 0)
        );
        assert!(again.bytes_after < again.bytes_before);
        assert!(main_bytes(&path) + 3_000_000 < main);
    }

    #[test]
    fn a_failed_delete_stops_the_prune_and_reports_what_is_gone() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let mut first = vec![chunk(&"x".repeat(8_000)); 100];
        first.extend(vec![chunk("x"); 1_000]);
        store.test_record_all("a", &first);
        let turn = |ordinal| Event::TurnStarted {
            generation: 1,
            ordinal,
        };
        let mut second = vec![turn(1), turn(2)];
        second.extend(vec![chunk("x"); 1_100]);
        store.test_record_all("b", &second);
        store.test_record_all("c", &vec![chunk("x"); 1_100]);
        stamp_all_old(&store);
        // Fails the turn-start cleanup, after the session's other rows are deleted.
        store
            .hold_writer()
            .execute_batch(
                "CREATE TRIGGER fail_b BEFORE DELETE ON acp_events
                 WHEN old.session_id = 'b' AND old.discriminant = 'TurnStarted'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END",
            )
            .unwrap();

        let outcome = run(&store, &ControlStateCache::new(), BEFORE);
        assert_eq!(
            (outcome.result, outcome.events, outcome.sessions),
            (PruneResult::DeleteFailed, 100, 1)
        );
        for (session, lowest, rows) in [("a", 101, 1_000), ("b", 1, 1_102), ("c", 1, 1_100)] {
            let kept = store.replay_from(session, 0);
            assert_eq!((kept[0].0, kept.len()), (lowest, rows), "{session}");
        }
        assert!(store.unused_bytes().unwrap() > 0, "the file was shrunk");
    }
}
