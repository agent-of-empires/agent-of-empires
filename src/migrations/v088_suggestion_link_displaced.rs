//! Migration v088: keep a renamed item's displaced destination link on
//! `suggestion_links`, so a failed incoming create restores it as the primary.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use tracing::info;

const COLUMNS: [&str; 4] = [
    "displaced_holder TEXT",
    "displaced_pending INTEGER",
    "displaced_started_via TEXT",
    "displaced_started_prompt TEXT",
];

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &std::path::Path) -> Result<()> {
    let path = app_dir.join(crate::plugin::host_api::EVENTS_DB);
    if !path.exists() {
        return Ok(());
    }
    let conn = Connection::open(&path)?;
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'suggestion_links'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.is_none() {
        return Ok(());
    }
    let existing: Vec<String> = conn
        .prepare("PRAGMA table_info(suggestion_links)")?
        .query_map([], |row| row.get(1))?
        .collect::<Result<_, _>>()?;
    let missing: Vec<&str> = COLUMNS
        .iter()
        .filter(|column| {
            let name = column.split_whitespace().next().unwrap_or_default();
            !existing.iter().any(|have| have == name)
        })
        .copied()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    for column in &missing {
        conn.execute_batch(&format!(
            "ALTER TABLE suggestion_links ADD COLUMN {column};"
        ))?;
    }
    info!(
        target: "migrations.v088",
        "added displaced destination link columns to suggestion_links"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_the_columns_to_existing_links_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path()).unwrap();
        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE suggestion_links (
                 profile        TEXT NOT NULL,
                 provider_id    TEXT NOT NULL,
                 item_id        TEXT NOT NULL,
                 holder         TEXT NOT NULL,
                 pending        INTEGER NOT NULL,
                 started_via    TEXT NOT NULL DEFAULT 'wizard',
                 started_prompt TEXT,
                 PRIMARY KEY (profile, provider_id, item_id)
             );
             INSERT INTO suggestion_links (profile, provider_id, item_id, holder, pending, started_via)
             VALUES ('p', 'acme.github', 'a', 's1', 0, 'start');",
        )
        .unwrap();
        drop(conn);

        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();

        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(suggestion_links)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for column in [
            "displaced_holder",
            "displaced_pending",
            "displaced_started_via",
            "displaced_started_prompt",
        ] {
            assert!(columns.iter().any(|name| name == column), "{column}");
        }
        let holder: String = conn
            .query_row("SELECT holder FROM suggestion_links", [], |row| row.get(0))
            .unwrap();
        assert_eq!(holder, "s1");
    }
}
