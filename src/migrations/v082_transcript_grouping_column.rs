//! Add the transcript grouping column to retained ACP history. The version
//! bump is the point: an older build would append rows that leave it stale.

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
        .with_context(|| format!("open retained history {}", path.display()))?;
    let has_events: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'acp_events')",
        [],
        |row| row.get(0),
    )?;
    if !has_events {
        return Ok(());
    }
    crate::acp::event_store::transcript_grouping::ensure_schema(&conn)?;
    info!(target: "migrations.v082", "Transcript grouping column ready");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::v092_reconcile_acp::{
        migrate_database as reconcile_acp, migrate_with_snapshot,
    };
    use super::*;
    use crate::acp::{event_store::EventStore, state::Event};

    fn has_grouping_schema(path: &Path) -> (bool, bool) {
        let conn = rusqlite::Connection::open(path).unwrap();
        let exists = |sql: &str| {
            conn.query_row(sql, [], |row| row.get::<_, bool>(0))
                .unwrap()
        };
        (
            exists(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('acp_events') \
                 WHERE name = 'transcript_grouping')",
            ),
            exists(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema \
                 WHERE type = 'index' AND name = 'idx_acp_events_session_grouping')",
            ),
        )
    }

    #[test]
    fn adds_the_column_to_existing_history_and_leaves_its_rows_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        migrate_database(&path).unwrap();
        assert!(!path.exists());
        drop(rusqlite::Connection::open(&path).unwrap());
        migrate_database(&path).unwrap();
        let schema = crate::events::Schema::new("acp").unwrap();
        let conn = crate::events::open(&path, &schema).unwrap();
        crate::events::insert_event(
            &conn,
            &schema,
            "retained",
            7,
            &serde_json::to_string(&Event::ThinkingStarted).unwrap(),
            1,
        )
        .unwrap();
        drop(conn);
        assert_eq!(has_grouping_schema(&path), (false, false));
        migrate_database(&path).unwrap();
        assert_eq!(has_grouping_schema(&path), (true, true));
        let stored: Option<String> = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT transcript_grouping FROM acp_events WHERE seq = 7",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, None);
        migrate_database(&path).unwrap();
        reconcile_acp(&path).unwrap();
        migrate_with_snapshot(&path, EventStore::migrate_workflow_ledger).unwrap();
        let store = EventStore::open(&path, 0, Default::default()).unwrap();
        let events = store.replay_from("retained", 0).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 7);
        assert!(matches!(events[0].event.as_ref(), Event::ThinkingStarted));
    }
}
