//! Stored transcript prefix states ("rungs"), so a fold observes only the
//! events after the newest one instead of the whole log. Kept only while
//! retention keeps every event; deleting the log or a prune deletes them.

use std::collections::HashMap;

use rusqlite::{params, OptionalExtension};

use super::EventStore;
use crate::acp::transcript::TRANSCRIPT_FOLD_VERSION;

pub(super) const TABLE: &str = "acp_transcript_checkpoint";

/// Rungs kept per session; older ones are deleted on each write.
pub const TRANSCRIPT_RUNGS_KEPT: u64 = 4;

pub(super) fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {TABLE} (
            session_id   TEXT    NOT NULL,
            last_seq     INTEGER NOT NULL,
            fold_version INTEGER NOT NULL,
            prefix_json  TEXT    NOT NULL,
            PRIMARY KEY (session_id, last_seq)
        );"
    ))
}

impl EventStore {
    /// Whether retention keeps every event, which rungs require.
    pub fn keeps_full_history(&self) -> bool {
        self.max_events_per_session == 0
    }

    /// The newest current-version rung at or below `at_most`, as its seq and
    /// prefix JSON.
    pub fn load_transcript_checkpoint(
        &self,
        session_id: &str,
        at_most: u64,
    ) -> rusqlite::Result<Option<(u64, String)>> {
        if !self.keeps_full_history() {
            return Ok(None);
        }
        self.reader()
            .query_row(
                &format!(
                    "SELECT last_seq, prefix_json FROM {TABLE}
                     WHERE session_id = ?1 AND last_seq <= ?2 AND fold_version = ?3
                     ORDER BY last_seq DESC LIMIT 1"
                ),
                params![
                    session_id,
                    i64::try_from(at_most).unwrap_or(i64::MAX),
                    TRANSCRIPT_FOLD_VERSION
                ],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)),
            )
            .optional()
    }

    /// The newest current-version rung's seq per session.
    pub fn transcript_rung_heads(&self) -> rusqlite::Result<HashMap<String, u64>> {
        let conn = self.reader();
        let mut stmt = conn.prepare(&format!(
            "SELECT session_id, MAX(last_seq) FROM {TABLE}
             WHERE fold_version = ?1 GROUP BY session_id"
        ))?;
        let rows = stmt.query_map([TRANSCRIPT_FOLD_VERSION], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        rows.collect()
    }

    /// Store a rung at `last_seq`, keeping the newest few. Refused (`false`)
    /// past the stored log or while retention prunes.
    pub fn write_transcript_checkpoint(
        &self,
        session_id: &str,
        last_seq: u64,
        prefix_json: &str,
    ) -> rusqlite::Result<bool> {
        if !self.keeps_full_history() {
            return Ok(false);
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let written = tx.execute(
            &format!(
                "INSERT OR REPLACE INTO {TABLE} (session_id, last_seq, fold_version, prefix_json)
                 SELECT ?1, ?2, ?3, ?4
                 WHERE ?2 <= (SELECT COALESCE(MAX(seq), 0) FROM {events} WHERE session_id = ?1)",
                events = self.schema.events_table()
            ),
            params![
                session_id,
                i64::try_from(last_seq).unwrap_or(i64::MAX),
                TRANSCRIPT_FOLD_VERSION,
                prefix_json
            ],
        )?;
        tx.execute(
            &format!(
                "DELETE FROM {TABLE} WHERE session_id = ?1 AND last_seq NOT IN (
                     SELECT last_seq FROM {TABLE} WHERE session_id = ?1
                     ORDER BY last_seq DESC LIMIT ?2)"
            ),
            params![session_id, TRANSCRIPT_RUNGS_KEPT as i64],
        )?;
        tx.commit()?;
        Ok(written > 0)
    }
}

pub(super) fn delete(conn: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<usize> {
    conn.execute(
        &format!("DELETE FROM {TABLE} WHERE session_id = ?1"),
        [session_id],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::test_support::chunk;

    fn rungs(store: &EventStore) -> Vec<u64> {
        let conn = store.hold_writer();
        let mut statement = conn
            .prepare(&format!(
                "SELECT last_seq FROM {TABLE} WHERE session_id = 's-1' ORDER BY last_seq"
            ))
            .unwrap();
        let seqs = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(|seq| seq.unwrap() as u64)
            .collect();
        seqs
    }

    #[test]
    fn rungs_stay_within_the_log_and_only_the_newest_are_kept() {
        let store = EventStore::temporary_for_test(0).unwrap();
        for seq in 1..=60 {
            store
                .record(
                    "s-1",
                    seq,
                    &chunk("x"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        assert!(!store.write_transcript_checkpoint("s-1", 61, "{}").unwrap());
        for seq in [10, 20, 30, 40, 50, 60] {
            assert!(store.write_transcript_checkpoint("s-1", seq, "{}").unwrap());
        }
        assert_eq!(rungs(&store), [30, 40, 50, 60]);
        store
            .hold_writer()
            .execute(
                &format!("UPDATE {TABLE} SET fold_version = fold_version + 1 WHERE last_seq = 50"),
                [],
            )
            .unwrap();
        let newest = |at_most| {
            store
                .load_transcript_checkpoint("s-1", at_most)
                .unwrap()
                .map(|(seq, _)| seq)
        };
        assert_eq!(newest(59), Some(40), "another fold version is skipped");
        assert_eq!(newest(60), Some(60));
        assert_eq!(newest(29), None);
    }

    /// Rungs go with the log, by either delete, and with any retention prune.
    #[test]
    fn deleting_or_pruning_the_log_deletes_its_rungs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("acp.db");
        let delete_checked = |store: &EventStore| store.delete_session_checked("s-1").unwrap();
        let prune = |_: &EventStore| {
            let capped = EventStore::open(&path, 2, Default::default()).unwrap();
            assert!(!capped.write_transcript_checkpoint("s-1", 3, "{}").unwrap());
            assert_eq!(rungs(&capped), [3], "kept until a prune");
            capped
                .record(
                    "s-1",
                    4,
                    &chunk("x"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        };
        let cases: [(&str, &dyn Fn(&EventStore)); 3] = [
            ("delete", &|store| store.delete_session("s-1")),
            ("checked delete", &delete_checked),
            ("prune", &prune),
        ];
        for (case, remove) in cases {
            let store = EventStore::open(&path, 0, Default::default()).unwrap();
            store.delete_session("s-1");
            for seq in 1..=3 {
                store
                    .record(
                        "s-1",
                        seq,
                        &chunk("x"),
                        &crate::acp::event_sender::EventMetadata::history(),
                    )
                    .unwrap();
            }
            assert!(store.write_transcript_checkpoint("s-1", 3, "{}").unwrap());
            remove(&store);
            assert!(rungs(&store).is_empty(), "{case}");
        }
    }
}
