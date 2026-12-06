//! Add the `trigger` column to plugin suggestions' dismissals.
//!
//! `''` keeps a dismissal permanent; otherwise it holds the hash of the
//! occurrence the user dismissed, which a later publish can invalidate. Rows
//! written before this column existed were permanent, so the default says so.

use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

const TABLE: &str = "suggestion_dismissals";

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join("plugin_events.db"))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(path)
        .with_context(|| format!("open plugin store {}", path.display()))?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [TABLE],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(());
    }
    let has_trigger: bool = conn
        .prepare(&format!("PRAGMA table_info({TABLE})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|name| name == "trigger");
    if has_trigger {
        return Ok(());
    }
    conn.execute(
        &format!("ALTER TABLE {TABLE} ADD COLUMN trigger TEXT NOT NULL DEFAULT ''"),
        [],
    )
    .with_context(|| format!("add trigger to {TABLE}"))?;
    info!(
        target: "migrations.v073",
        "Added the trigger column to suggestion dismissals"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(path: &Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE suggestion_dismissals (
                     profile     TEXT NOT NULL,
                     provider_id TEXT NOT NULL,
                     item_id     TEXT NOT NULL,
                     PRIMARY KEY (profile, provider_id, item_id)
                 );
                 INSERT INTO suggestion_dismissals VALUES ('p', 'acme.github', 'a');",
            )
            .unwrap();
    }

    fn triggers(path: &Path) -> Vec<String> {
        rusqlite::Connection::open(path)
            .unwrap()
            .prepare("SELECT trigger FROM suggestion_dismissals ORDER BY item_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn existing_dismissals_become_permanent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugin_events.db");
        legacy(&path);
        migrate_database(&path).unwrap();
        assert_eq!(triggers(&path), [""]);
        migrate_database(&path).unwrap();
        assert_eq!(triggers(&path), [""], "a second run changes nothing");
    }

    #[test]
    fn a_missing_database_or_table_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        migrate_database(&dir.path().join("plugin_events.db")).unwrap();
        let path = dir.path().join("other.db");
        rusqlite::Connection::open(&path).unwrap();
        migrate_database(&path).unwrap();
    }
}
