//! Migration v086: record applied suggestion item renames.
//!
//! The ledger applies a declared `previous_ids` rename once and lets
//! completion writes find the new item ID after the published payload no
//! longer carries it.

use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join(crate::plugin::host_api::EVENTS_DB))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(path)
        .with_context(|| format!("open plugin store {}", path.display()))?;
    let has_items: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'suggestion_items')",
        [],
        |row| row.get(0),
    )?;
    if !has_items {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS suggestion_item_renames (
             id          INTEGER PRIMARY KEY,
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             old_item_id TEXT NOT NULL,
             new_item_id TEXT NOT NULL,
             batch       INTEGER NOT NULL,
             blocked     TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_suggestion_item_renames_pair
             ON suggestion_item_renames (profile, provider_id, old_item_id, new_item_id, batch);
         CREATE INDEX IF NOT EXISTS idx_suggestion_item_renames_incoming
             ON suggestion_item_renames (profile, provider_id, new_item_id, batch);",
    )?;
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(suggestion_item_renames)")?
        .query_map([], |row| row.get(1))?
        .collect::<Result<_, _>>()?;
    if !columns.iter().any(|column| column == "blocked") {
        conn.execute_batch(
            "ALTER TABLE suggestion_item_renames ADD COLUMN blocked TEXT NOT NULL DEFAULT '';",
        )?;
    }
    info!(target: "migrations.v086", "Suggestion item rename ledger ready");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded(path: &Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE suggestion_items (
                     profile     TEXT NOT NULL,
                     provider_id TEXT NOT NULL,
                     item_id     TEXT NOT NULL,
                     item_json   TEXT NOT NULL,
                     PRIMARY KEY (profile, provider_id, item_id)
                 );",
            )
            .unwrap();
    }

    fn has_ledger(path: &Path) -> bool {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'suggestion_item_renames')
                    AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_suggestion_item_renames_pair')
                    AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_suggestion_item_renames_incoming')",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn adds_the_ledger_once_to_an_existing_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin_events.db");
        migrate_database(&path).unwrap();
        assert!(!path.exists());
        seeded(&path);
        migrate_database(&path).unwrap();
        assert!(has_ledger(&path));
        migrate_database(&path).unwrap();
        assert!(has_ledger(&path));
    }
}
