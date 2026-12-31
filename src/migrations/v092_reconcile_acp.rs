//! Install native ACP metadata without granting authority to historical rows.

mod budget_knowledge;
mod establishment;
mod event_scope;
mod prompt_publication;

pub(super) use event_scope::migrate_with_snapshot;

use std::path::Path;

use crate::acp::event_store::EventStore;

pub fn run() -> anyhow::Result<()> {
    let app = crate::session::get_app_dir()?;
    establishment::validate_session_authority(&app)?;
    migrate_database(&app.join("acp_events.db"))?;
    tracing::info!(target: "migrations.v092", "Migrated native ACP history");
    Ok(())
}

pub(super) fn migrate_database(path: &Path) -> anyhow::Result<()> {
    event_scope::migrate_with_snapshot(path, |tx| {
        event_scope::apply(tx)?;
        prompt_publication::apply(tx)?;
        budget_knowledge::apply(tx)?;
        apply_autonomous_metadata(tx)
    })
}

fn apply_autonomous_metadata(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('acp_establishment_commit')
         WHERE name='autonomous_commit_json')",
        [],
        |row| row.get(0),
    )?;
    if !present {
        conn.execute_batch(
            "ALTER TABLE acp_establishment_commit ADD COLUMN autonomous_commit_json TEXT;",
        )?;
    }
    EventStore::validate_autonomous_commit_schema(conn)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    #[serial_test::serial]
    fn main_v89_retains_history_identity_without_granting_authority() -> anyhow::Result<()> {
        use super::super::{get_current_version, run_migrations, set_version, CURRENT_VERSION};

        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let sessions = app.join("profiles/main/sessions.json");
        fs::create_dir_all(sessions.parent().unwrap())?;
        let original = br#" [{"id":"session","agent_session_id":"native","acp_session_id":"alias","default_instructions_sent":true}] "#;
        fs::write(&sessions, original)?;
        let conn = Connection::open(app.join("acp_events.db"))?;
        let event = r#" { "FutureDiagnostic" : {"detail":"preserve bytes"} } "#;
        conn.execute_batch(
            "CREATE TABLE acp_events (
                session_id TEXT NOT NULL, seq INTEGER NOT NULL,
                event_json TEXT NOT NULL, created_at INTEGER NOT NULL,
                discriminant TEXT, transcript_grouping TEXT, PRIMARY KEY(session_id, seq)
            );",
        )?;
        conn.execute(
            "INSERT INTO acp_events VALUES ('session', 1, ?1, 1000, 'FutureDiagnostic', NULL)",
            [event],
        )?;
        super::super::v054_retained_history_identity::run()?;
        let identity = || -> rusqlite::Result<(String, String)> {
            conn.query_row(
                "SELECT incarnation, version FROM acp_history_store, acp_history_versions
                 WHERE id = 1 AND session_id = 'session'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        };
        let before = identity()?;
        set_version(89)?;

        for _ in 0..2 {
            run_migrations()?;
            assert_eq!(get_current_version(), CURRENT_VERSION);
            assert_eq!(fs::read(&sessions)?, original.as_slice());
            assert_eq!(identity()?, before);
            let retained: (String, i64, Option<String>) = conn.query_row(
                "SELECT event_json, scope, qualification_json FROM acp_events
                 WHERE session_id = 'session' AND seq = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(retained, (event.to_owned(), 0, None));
            let authoritative_commits: i64 =
                conn.query_row("SELECT COUNT(*) FROM acp_establishment_commit", [], |row| {
                    row.get(0)
                })?;
            assert_eq!(authoritative_commits, 0);
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn malformed_establishment_evidence_prevents_schema_stamp() -> anyhow::Result<()> {
        use super::super::{get_current_version, run_migrations, set_version};

        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        let sessions = app.join("profiles/main/sessions.json");
        fs::create_dir_all(sessions.parent().unwrap())?;
        let original = br#"[{"id":"session","acp_establishment":{"version":999}}]"#;
        fs::write(&sessions, original)?;
        set_version(90)?;
        assert_eq!(get_current_version(), 90);

        let err = run_migrations().unwrap_err();
        assert_eq!(err.to_string(), "migration v092 (reconcile_acp) failed");
        assert!(format!("{err:#}").contains("existing ACP establishment authority is malformed"));
        assert_eq!(get_current_version(), 91);
        assert_eq!(fs::read(&sessions)?, original.as_slice());
        Ok(())
    }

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
        migrate_with_snapshot(&db, EventStore::migrate_workflow_ledger).unwrap();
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
