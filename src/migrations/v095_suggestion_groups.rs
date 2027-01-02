//! Add presentation-only metadata to the existing flat suggestions store.

use anyhow::Result;
use rusqlite::Connection;

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &std::path::Path) -> Result<()> {
    let path = app_dir.join(crate::plugin::host_api::EVENTS_DB);
    if !path.exists() {
        return Ok(());
    }
    let conn = Connection::open(path)?;
    let has_items = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'suggestion_items')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if has_items {
        crate::plugin::suggestions::init_group_schema(&conn)?;
        tracing::info!(target: "migrations.v095", "suggestion group metadata initialized");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_only_empty_metadata_and_a_delete_trigger_to_existing_publications() {
        let dir = tempfile::tempdir().unwrap();
        run_in(dir.path()).unwrap();
        let conn = Connection::open(dir.path().join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE suggestion_items (
                profile TEXT, provider_id TEXT, item_id TEXT, item_json TEXT,
                PRIMARY KEY(profile, provider_id, item_id)
             );
             INSERT INTO suggestion_items VALUES ('p', 'gh', 'a', '{\"title\":\"old\"}');",
        )
        .unwrap();
        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();
        assert_eq!(
            conn.query_row("SELECT item_json FROM suggestion_items", [], |row| row
                .get::<_, String>(
                0
            ))
            .unwrap(),
            r#"{"title":"old"}"#
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM suggestion_group_members", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
        conn.execute(
            "INSERT INTO suggestion_group_members VALUES ('p', 'gh', 'a', 0, 0, 0)",
            [],
        )
        .unwrap();
        // An older publisher only deletes its previous item rows.
        conn.execute(
            "DELETE FROM suggestion_items WHERE profile = 'p' AND provider_id = 'gh'",
            [],
        )
        .unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM suggestion_group_members", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
    }
}
