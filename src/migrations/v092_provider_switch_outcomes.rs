//! Add an independent, uncapped ledger for provider-switch outcomes.

use std::path::Path;

use anyhow::{Context, Result};
use tracing::info;

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join("acp_events.db"))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(path)
        .with_context(|| format!("open provider switch history {}", path.display()))?;
    let has_events: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'acp_events')",
        [],
        |row| row.get(0),
    )?;
    if !has_events {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    crate::acp::event_store::provider_switches::ensure_schema(&tx)?;
    tx.commit()?;
    info!(target: "migrations.v092", "Provider switch outcome ledger ready");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_91_upgrade_is_idempotent_and_invents_no_switch_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        migrate_database(&path).unwrap();
        assert!(!path.exists());
        let schema = crate::events::Schema::new("acp").unwrap();
        let mut conn = crate::events::open(&path, &schema).unwrap();
        crate::acp::event_store::identity::install(&mut conn).unwrap();
        let old_json = serde_json::to_string(&crate::acp::Event::SessionContextReset {
            reason: "historical load refusal".into(),
        })
        .unwrap();
        crate::events::insert_event(&conn, &schema, "old-session", 7, &old_json, 1).unwrap();
        let incarnation: String = conn
            .query_row(
                "SELECT incarnation FROM acp_history_store WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);

        migrate_database(&path).unwrap();
        migrate_database(&path).unwrap();

        let store = crate::acp::event_store::EventStore::open(&path, 1).unwrap();
        assert!(store.provider_switch_records().unwrap().is_empty());
        assert!(matches!(
            store.replay_from("old-session", 0).as_slice(),
            [(7, crate::acp::Event::SessionContextReset { .. })]
        ));
        let conn = rusqlite::Connection::open(&path).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT incarnation FROM acp_history_store WHERE id = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
            incarnation
        );
    }
}
