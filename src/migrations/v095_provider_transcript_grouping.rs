//! Invalidate derived transcript grouping left stale by legacy provider turns.
//! The schema bump excludes older writers that did not maintain this index.

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join("acp_events.db"))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("open retained history {}", path.display()))?;
    let tx = conn.transaction()?;
    let has_provider_turns: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema
         WHERE type = 'table' AND name = 'acp_provider_turns')",
        [],
        |row| row.get(0),
    )?;
    if !has_provider_turns {
        return Ok(());
    }
    // Turn ids have no recorded sequence interval. Clear every derived state for
    // sessions with provider turns; ordinary-only sessions are unaffected.
    let changed = tx
        .execute(
            "UPDATE acp_events SET transcript_grouping = NULL
             WHERE transcript_grouping IS NOT NULL AND session_id IN
                 (SELECT DISTINCT session_id FROM acp_provider_turns)",
            [],
        )
        .context("invalidate legacy provider transcript grouping")?;
    tx.commit()?;
    tracing::info!(target: "migrations.v095", changed, "Invalidated legacy provider transcript grouping");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::event_sender::EventMetadata;
    use crate::acp::event_store::{EventStore, TurnAppend};
    use crate::acp::state::test_support::{prompt, stopped};
    use crate::acp::state::Event;
    use crate::acp::transcript::TranscriptModel;

    type RetainedRow = (
        String,
        i64,
        String,
        i64,
        Option<String>,
        i64,
        Option<String>,
    );

    fn retained_rows(conn: &Connection) -> Result<Vec<RetainedRow>> {
        let mut stmt = conn.prepare(
            "SELECT session_id, seq, event_json, created_at, discriminant, scope,
                    qualification_json
             FROM acp_events ORDER BY session_id, seq",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    fn turn_ids(conn: &Connection) -> Result<Vec<(String, String)>> {
        let mut stmt =
            conn.prepare("SELECT session_id, turn_id FROM acp_provider_turns ORDER BY 1, 2")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    fn provider_turn(id: &str) -> Vec<Event> {
        vec![
            prompt("go"),
            Event::AgentMessageChunk {
                text: "first".into(),
                message_id: Some(format!("{id}#1")),
            },
            Event::AgentMessageChunk {
                text: "second".into(),
                message_id: Some(format!("{id}#2")),
            },
            stopped("prompt_complete"),
        ]
    }

    #[test]
    #[serial_test::serial]
    fn upgrades_legacy_provider_rows_once_without_rewriting_history() -> Result<()> {
        use super::super::{get_current_version, run_migrations, set_version, CURRENT_VERSION};

        let dir = tempfile::tempdir()?;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        let app = crate::session::get_app_dir()?;
        std::fs::create_dir_all(&app)?;
        let path = app.join("acp_events.db");
        let store = EventStore::open(&path, 0, Default::default())?;
        let metadata = EventMetadata::history();
        store.record("mixed", 1, &stopped("prompt_complete"), &metadata)?;
        store.record("ordinary", 1, &prompt("unrelated"), &metadata)?;
        let ordinary = store.transcript_grouping_before("ordinary", 2);
        assert!(ordinary.is_some());
        // Build the old persisted state using the former provider writer's real
        // two-column dedup record and raw event insertion, with no grouping writes.
        {
            let schema = crate::events::Schema::new("acp")?;
            let mut conn = store.hold_writer();
            let tx = conn.transaction()?;
            for (id, first) in [("mixed", 2), ("provider-only", 1)] {
                for (offset, event) in provider_turn("legacy").iter().enumerate() {
                    let json = serde_json::to_string(event)?;
                    crate::events::insert_event(
                        &tx,
                        &schema,
                        id,
                        first + offset as u64,
                        &json,
                        1000,
                    )?;
                }
                tx.execute(
                    "INSERT INTO acp_provider_turns (session_id, turn_id) VALUES (?1, 'legacy')",
                    [id],
                )?;
            }
            tx.commit()?;
        }
        let stale = store.transcript_grouping_before("mixed", 4);
        assert!(stale.is_some(), "the legacy writer must leave a stale seed");
        let mut model = TranscriptModel::new();
        for row in store.replay_from("mixed", 0)? {
            if row.seq >= 4 {
                break;
            }
            model.observe_prior(row.seq, &row.event, &row.metadata);
        }
        assert_ne!(stale, Some(model.grouping()));
        assert!(store
            .transcript_grouping_before("provider-only", 3)
            .is_none());
        let (old_rows, old_ids) = {
            let conn = store.hold_writer();
            (retained_rows(&conn)?, turn_ids(&conn)?)
        };
        drop(store);

        set_version(94)?;
        run_migrations()?;
        assert_eq!(get_current_version(), CURRENT_VERSION);
        // Check the registered step before a direct repeat can hide a missed upgrade.
        {
            let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let remaining: i64 = conn.query_row(
                "SELECT COUNT(*) FROM acp_events
                 WHERE session_id = 'mixed' AND transcript_grouping IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(remaining, 0, "registered migration left a stale seed");
            assert_eq!(retained_rows(&conn)?, old_rows);
            assert_eq!(turn_ids(&conn)?, old_ids);
        }
        // Running the transformation again on the same legacy result is harmless.
        migrate_database(&path)?;
        let store = EventStore::open(&path, 0, Default::default())?;
        assert!(store.transcript_grouping_before("mixed", 4).is_none());
        assert!(store
            .transcript_grouping_before("provider-only", 3)
            .is_none());
        assert_eq!(store.transcript_grouping_before("ordinary", 2), ordinary);
        {
            let conn = store.hold_writer();
            assert_eq!(retained_rows(&conn)?, old_rows);
            assert_eq!(turn_ids(&conn)?, old_ids);
        }
        // Dedup still refuses old ids. New turns can rebuild grouping from the
        // retained history, and later ordinary startup must preserve that index.
        for (id, next) in [("mixed", 6), ("provider-only", 5)] {
            assert_eq!(
                store.append_provider_turn(id, "legacy", next, &provider_turn("legacy"))?,
                TurnAppend::Duplicate
            );
            assert_eq!(store.highest_seq(id)?, next - 1);
            assert!(matches!(
                store.append_provider_turn(id, "new", next, &provider_turn("new"))?,
                TurnAppend::Appended { .. }
            ));
        }
        let expected: Vec<_> = [("mixed", 8), ("provider-only", 7)]
            .into_iter()
            .map(|(id, lowest)| {
                let mut model = TranscriptModel::new();
                for row in store.replay_from(id, 0).unwrap() {
                    if row.seq >= lowest {
                        break;
                    }
                    model.observe_prior(row.seq, &row.event, &row.metadata);
                }
                let grouping = Some(model.grouping());
                assert_eq!(store.transcript_grouping_before(id, lowest), grouping);
                (id, lowest, grouping)
            })
            .collect();
        drop(store);
        run_migrations()?;
        assert_eq!(get_current_version(), CURRENT_VERSION);
        let reopened = EventStore::open(&path, 0, Default::default())?;
        for (id, lowest, grouping) in expected {
            assert_eq!(reopened.transcript_grouping_before(id, lowest), grouping);
            assert_eq!(reopened.highest_seq(id)?, lowest + 1);
        }
        assert_eq!(reopened.transcript_grouping_before("ordinary", 2), ordinary);
        Ok(())
    }

    #[test]
    fn missing_history_does_not_create_database_or_tables() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acp_events.db");
        migrate_database(&path)?;
        assert!(!path.exists());
        drop(Connection::open(&path)?);
        migrate_database(&path)?;
        let conn = Connection::open(&path)?;
        let tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tables, 0);
        conn.execute_batch("CREATE TABLE acp_events (session_id TEXT, transcript_grouping TEXT)")?;
        conn.execute("INSERT INTO acp_events VALUES ('ordinary', 'preserve')", [])?;
        migrate_database(&path)?;
        let grouping: String =
            conn.query_row("SELECT transcript_grouping FROM acp_events", [], |row| {
                row.get(0)
            })?;
        assert_eq!(grouping, "preserve");
        let tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tables, 1);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn malformed_history_refuses_migration_without_advancing_schema() -> Result<()> {
        use super::super::{get_current_version, run_migrations, set_version};

        let dir = tempfile::tempdir()?;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        let app = crate::session::get_app_dir()?;
        std::fs::create_dir_all(&app)?;
        let path = app.join("acp_events.db");
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE acp_events (session_id TEXT, event_json TEXT);
             CREATE TABLE acp_provider_turns (session_id TEXT, turn_id TEXT);
             INSERT INTO acp_events VALUES ('s', 'unchanged');
             INSERT INTO acp_provider_turns VALUES ('s', 'legacy');",
        )?;
        set_version(94)?;
        let error = run_migrations().unwrap_err();
        assert!(error.to_string().contains("migration v095"), "{error:#}");
        assert_eq!(get_current_version(), 94);
        let raw: String =
            conn.query_row("SELECT event_json FROM acp_events", [], |row| row.get(0))?;
        assert_eq!(raw, "unchanged");
        assert_eq!(
            turn_ids(&conn)?,
            vec![("s".to_owned(), "legacy".to_owned())]
        );
        // A provider table without its events table is malformed, not an empty
        // history. Refuse rather than stamp a migration over orphaned identities.
        conn.execute_batch("DROP TABLE acp_events")?;
        assert!(run_migrations().is_err());
        assert_eq!(get_current_version(), 94);
        assert_eq!(
            turn_ids(&conn)?,
            vec![("s".to_owned(), "legacy".to_owned())]
        );
        Ok(())
    }
}
