//! Migration v077: give every stored auto start switch a per-Project in-flight
//! limit. Earlier builds only stored the per-refresh cap, so existing switches
//! get the default limit.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use tracing::info;

pub(crate) const DEFAULT_IN_FLIGHT: i64 = 3;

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
    if columns.iter().any(|column| column == "in_flight") {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "ALTER TABLE suggestion_auto_start
         ADD COLUMN in_flight INTEGER NOT NULL DEFAULT {DEFAULT_IN_FLIGHT};"
    ))?;
    info!(
        target: "migrations.v076",
        "added the in-flight limit to {} auto start switch(es)",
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
            "CREATE TABLE suggestion_auto_start (
                 profile TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 criterion TEXT NOT NULL,
                 {columns}
                 PRIMARY KEY (profile, provider_id, criterion)
             );
             INSERT INTO suggestion_auto_start (profile, provider_id, criterion, cap)
             VALUES ('default', 'acme.github', 'assigned', 5);"
        ))
        .unwrap();
        conn
    }

    fn in_flight_of(conn: &Connection) -> Vec<Option<i64>> {
        conn.prepare(
            "SELECT in_flight FROM suggestion_auto_start ORDER BY profile, provider_id, criterion",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    #[test]
    fn an_old_switch_gains_the_default_limit_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(dir.path(), "cap INTEGER NOT NULL,\n");
        drop(conn);

        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();

        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        assert_eq!(in_flight_of(&conn), [Some(DEFAULT_IN_FLIGHT)]);
    }

    #[test]
    fn a_store_that_already_has_the_limit_or_no_table_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(
            dir.path(),
            "cap INTEGER NOT NULL,\n                 in_flight INTEGER NOT NULL DEFAULT 1,\n",
        );
        drop(conn);
        run_in(dir.path()).unwrap();
        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        assert_eq!(in_flight_of(&conn), [Some(1)]);
        drop(conn);

        let empty = tempfile::tempdir().unwrap();
        run_in(empty.path()).unwrap();
        assert!(!empty
            .path()
            .join(crate::plugin::host_api::EVENTS_DB)
            .exists());
    }
}
