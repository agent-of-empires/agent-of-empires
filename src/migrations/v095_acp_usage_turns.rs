//! Migration v095: create the per-turn agent usage tables in `acp_events.db`.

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
    crate::acp::event_store::usage::ensure_schema(&conn).context("create usage tables")?;
    info!(target: "migrations.v095", "Ensured the agent usage tables");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_the_usage_tables_on_an_existing_database_and_is_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acp_events.db");
        migrate_database(&path)?;
        assert!(!path.exists(), "a missing database is not created");

        rusqlite::Connection::open(&path)?.execute_batch(
            "CREATE TABLE acp_events (session_id TEXT NOT NULL, seq INTEGER NOT NULL,
             event_json TEXT NOT NULL, created_at INTEGER NOT NULL,
             PRIMARY KEY(session_id, seq));",
        )?;
        migrate_database(&path)?;
        migrate_database(&path)?;
        let conn = rusqlite::Connection::open(&path)?;
        let tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'
             AND name IN ('acp_usage_turns', 'acp_usage_journals', 'acp_usage_checkpoints',
                          'acp_usage_pending')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tables, 4);
        Ok(())
    }
}
