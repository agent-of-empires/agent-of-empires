//! Install the native event schema on both main and ACP histories.

use std::path::Path;

pub fn run() -> anyhow::Result<()> {
    super::v054_acp_establishment::run()?;
    migrate_database(&crate::session::get_app_dir()?.join("acp_events.db"))?;
    tracing::info!(target: "migrations.v088", "Reconciled native ACP history");
    Ok(())
}

pub(super) fn migrate_database(path: &Path) -> anyhow::Result<()> {
    super::v055_acp_event_scope::migrate_with_snapshot(path, |tx| {
        super::v055_acp_event_scope::apply(tx)?;
        super::v056_native_prompt_publication::apply(tx)?;
        super::v057_acp_budget_knowledge::apply(tx)?;
        super::v068_reconcile_acp_lineages::apply_autonomous_metadata(tx)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn v87_quota_park_survives_without_historical_prompt_authority() {
        use crate::acp::event_store::{ControlKnowledge, EventStore};

        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("acp_events.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE acp_events (
                session_id TEXT NOT NULL, seq INTEGER NOT NULL,
                event_json TEXT NOT NULL, created_at INTEGER NOT NULL,
                discriminant TEXT, PRIMARY KEY(session_id, seq)
             );",
        )
        .unwrap();
        let cap = crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON;
        let reset = "2026-01-01T00:00:00Z";
        for id in ["parked", "superseded", "retained-stop"] {
            let history = [
                (
                    "UserPromptSent",
                    serde_json::json!({"text":"never replay this prompt"}),
                ),
                (
                    "RateLimit",
                    serde_json::json!({"info":{"status":"limited","resets_at":reset,"kind":"rate_limit"}}),
                ),
                ("Stopped", serde_json::json!({"reason":"rate_limited"})),
                ("Stopped", serde_json::json!({"reason":cap})),
                (
                    "UserPromptSent",
                    serde_json::json!({"text":"new prompt superseded the park"}),
                ),
            ];
            for (index, (kind, body)) in history.into_iter().enumerate() {
                if (id == "parked" && index == 4) || (id == "retained-stop" && index != 2) {
                    continue;
                }
                let json = serde_json::json!({ (kind): body }).to_string();
                conn.execute(
                    "INSERT INTO acp_events VALUES (?1, ?2, ?3, 17, ?4)",
                    rusqlite::params![id, index as i64 + 1, json, kind],
                )
                .unwrap();
            }
        }
        drop(conn);
        migrate_database(&db).unwrap();
        let store = EventStore::open(&db, 0, Default::default()).unwrap();

        let ControlKnowledge::Known(Some(park)) = store.rate_limit_park("parked").unwrap() else {
            panic!("v87 quota park was lost");
        };
        assert_eq!(park.seq, 4);
        assert!(park.cap_reached);
        let reset_at: crate::time::Timestamp =
            serde_json::from_value(serde_json::json!(reset)).unwrap();
        assert_eq!(park.info.unwrap().resets_at, Some(reset_at));
        assert!(matches!(
            store.rate_limited_turn_prompt("parked").unwrap(),
            ControlKnowledge::Indeterminate
        ));
        assert_eq!(
            store.rate_limit_redelivery_streak("parked").unwrap(),
            ControlKnowledge::Indeterminate
        );
        assert!(matches!(
            store.rate_limit_park("superseded").unwrap(),
            ControlKnowledge::Known(None)
        ));
        let ControlKnowledge::Known(Some(park)) = store.rate_limit_park("retained-stop").unwrap()
        else {
            panic!("retained quota stop was lost");
        };
        assert_eq!(park.seq, 3);
        assert!(park.info.is_none());
    }

    #[test]
    fn v87_link_keeps_one_wal_inclusive_pre_upgrade_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("acp_events.db");
        let target = temp.path().join("history.db");
        let wal = temp.path().join("history.db-wal");

        migrate_database(&link).unwrap();
        assert!(!link.exists());
        symlink("history.db", &link).unwrap();
        fs::write(&wal, b"retained sidecar").unwrap();
        migrate_database(&link).unwrap();
        assert_eq!(fs::read(&wal).unwrap(), b"retained sidecar");
        assert!(!target.exists());
        fs::remove_file(wal).unwrap();

        let conn = Connection::open(&target).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             CREATE TABLE acp_events (
                session_id TEXT NOT NULL, seq INTEGER NOT NULL,
                event_json TEXT NOT NULL, created_at INTEGER NOT NULL,
                PRIMARY KEY(session_id, seq)
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO acp_events VALUES ('history', 1, ?1, 17)",
            [r#"{"FutureDiagnostic":{"detail":"retained WAL row"}}"#],
        )
        .unwrap();

        migrate_database(&link).unwrap();
        migrate_database(&link).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("history.db"));
        assert_eq!(
            crate::acp::event_store::EventStore::event_table_shape(&conn).unwrap(),
            crate::acp::event_store::EventTableShape::Scoped
        );
        let backups = crate::session::migration_backups(&target).unwrap();
        assert_eq!(backups.len(), 1);
        let backup = Connection::open(&backups[0].1).unwrap();
        assert_eq!(
            crate::acp::event_store::EventStore::event_table_shape(&backup).unwrap(),
            crate::acp::event_store::EventTableShape::Legacy {
                discriminant: false
            }
        );
        let row: String = backup
            .query_row("SELECT event_json FROM acp_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(row, r#"{"FutureDiagnostic":{"detail":"retained WAL row"}}"#);
    }
}
