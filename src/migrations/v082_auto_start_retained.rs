//! Migration v081: give every stored auto start switch the option to count its
//! Sessions toward the per-Project in-flight limit until they are archived or
//! trashed. Earlier builds only counted Sessions that were running or waiting
//! to start, so existing switches keep that default.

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
    if columns.iter().any(|column| column == "retained") {
        return Ok(());
    }
    conn.execute_batch(
        "ALTER TABLE suggestion_auto_start
         ADD COLUMN retained INTEGER NOT NULL DEFAULT 0;",
    )?;
    info!(
        target: "migrations.v081",
        count = count_switches(&conn)?,
        "added the retained option to auto start switch(es)"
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
             INSERT INTO suggestion_auto_start (profile, provider_id, criterion, cap, in_flight)
             VALUES ('default', 'acme.github', 'assigned', 5, 2);"
        ))
        .unwrap();
        conn
    }

    fn retained_of(conn: &Connection) -> Vec<Option<i64>> {
        conn.prepare(
            "SELECT retained FROM suggestion_auto_start ORDER BY profile, provider_id, criterion",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    #[test]
    fn an_old_switch_gains_the_default_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(
            dir.path(),
            "cap INTEGER NOT NULL,\n                 in_flight INTEGER NOT NULL DEFAULT 3,\n",
        );
        drop(conn);

        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();

        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        assert_eq!(retained_of(&conn), [Some(0)]);
    }

    #[test]
    fn a_store_that_already_has_the_option_or_no_table_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(
            dir.path(),
            "cap INTEGER NOT NULL,\n                 in_flight INTEGER NOT NULL DEFAULT 3,\n                 retained INTEGER NOT NULL DEFAULT 1,\n",
        );
        drop(conn);
        run_in(dir.path()).unwrap();
        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        assert_eq!(retained_of(&conn), [Some(1)]);
        drop(conn);

        let empty = tempfile::tempdir().unwrap();
        run_in(empty.path()).unwrap();
        assert!(!empty
            .path()
            .join(crate::plugin::host_api::EVENTS_DB)
            .exists());
    }
}
