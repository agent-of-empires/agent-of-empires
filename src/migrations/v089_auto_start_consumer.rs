//! Migration v089: record which consumer enabled each auto-start switch.
//!
//! Earlier builds stored no consumer identity on `suggestion_auto_start`, so a
//! switch kept starting sessions after its plugin was disabled or lost the
//! `session.prompt` grant. Add a nullable `consumer` column for the enabling
//! plugin's id; switches made without a worker consumer stay `NULL`.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use tracing::info;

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
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'suggestion_auto_start'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if table.is_none() {
        return Ok(());
    }
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(suggestion_auto_start)")?
        .query_map([], |row| row.get(1))?
        .collect::<Result<_, _>>()?;
    if columns.iter().any(|column| column == "consumer") {
        return Ok(());
    }
    conn.execute_batch("ALTER TABLE suggestion_auto_start ADD COLUMN consumer TEXT;")?;
    info!(
        target: "migrations.v089",
        "added the enabling consumer to {} auto start switch(es)",
        count_switches(&conn)?
    );
    Ok(())
}

fn count_switches(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COUNT(*) FROM suggestion_auto_start", [], |row| {
            row.get(0)
        })?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded(dir: &std::path::Path, columns: &str) -> Connection {
        std::fs::create_dir_all(dir).unwrap();
        let conn = Connection::open(dir.join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE suggestion_auto_start (\n                 profile TEXT NOT NULL,\n                 provider_id TEXT NOT NULL,\n                 criterion TEXT NOT NULL,\n                 {columns}\n                 PRIMARY KEY (profile, provider_id, criterion)\n             );\n             INSERT INTO suggestion_auto_start (profile, provider_id, criterion, cap)\n             VALUES ('default', 'acme.github', 'assigned', 5);"
        ))
        .unwrap();
        conn
    }

    #[test]
    fn an_old_switch_gains_a_null_consumer_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(dir.path(), "cap INTEGER NOT NULL,\n");
        drop(conn);

        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();

        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        let consumers: Vec<Option<String>> = conn
            .prepare("SELECT consumer FROM suggestion_auto_start ORDER BY profile, provider_id, criterion")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(consumers, [None]);
    }
}
