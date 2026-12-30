//! Migration v090: drop the `(session_id, seq)` index on ACP history. It repeats the primary
//! key's index, so SQLite can reuse its pages and each append writes one index fewer.

use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join("acp_events.db"))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(path)
        .with_context(|| format!("open event store {}", path.display()))?;
    conn.execute_batch("DROP INDEX IF EXISTS idx_acp_events_session_seq")
        .context("drop the duplicate event sequence index")?;
    info!(target: "migrations.v090", "Dropped the duplicate event sequence index");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{insert_event, open, scan, Order, Schema, SeqBound};

    const EVENT: &str = "\"ThinkingStarted\"";

    fn used_pages(path: &Path) -> i64 {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT page_count - freelist_count FROM pragma_page_count, pragma_freelist_count",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn frees_the_duplicate_index_and_keeps_replay_and_uniqueness() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        migrate_database(&path).unwrap();
        assert!(!path.exists());

        let schema = Schema::new("acp").unwrap();
        let mut conn = open(&path, &schema).unwrap();
        conn.execute_batch(
            "CREATE INDEX idx_acp_events_session_seq ON acp_events(session_id, seq)",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        for seq in 1..=1024 {
            insert_event(&tx, &schema, "retained", seq, EVENT, 1).unwrap();
        }
        tx.commit().unwrap();
        drop(conn);
        let before = used_pages(&path);

        migrate_database(&path).unwrap();
        assert!(used_pages(&path) < before);
        migrate_database(&path).unwrap();

        let conn = open(&path, &schema).unwrap();
        let indexes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'idx_acp_events_session_seq'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            indexes, 0,
            "opening the store does not bring the index back"
        );
        assert_eq!(
            scan(
                &conn,
                &schema,
                "retained",
                SeqBound::After(1022),
                Order::Asc,
                None
            ),
            vec![(1023, EVENT.into()), (1024, EVENT.into())]
        );
        assert_eq!(
            insert_event(&conn, &schema, "retained", 1024, "\"Stopped\"", 1).unwrap(),
            0
        );
    }
}
