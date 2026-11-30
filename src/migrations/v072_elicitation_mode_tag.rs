//! Tag retained `ElicitationRequested` events with `"mode": "form"`.
//!
//! An elicitation is now `form` or `url`, told apart by a `mode` tag. Every elicitation stored
//! before that was a form, so the tag is added in place. A build that predates the tag ignores it.

use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

const ELICITATION: &str = "$.ElicitationRequested.elicitation";

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join("acp_events.db"))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let conn = rusqlite::Connection::open(path)
        .with_context(|| format!("open event store {}", path.display()))?;
    let has_events: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'acp_events')",
        [],
        |row| row.get(0),
    )?;
    if !has_events {
        return Ok(());
    }
    // JSON1 is already required: the event store uses json_extract.
    let tagged = conn
        .execute(
            &format!(
                "UPDATE acp_events
                    SET event_json = json_set(event_json, '{ELICITATION}.mode', 'form')
                  WHERE CASE WHEN json_valid(event_json)
                             THEN json_type(event_json, '{ELICITATION}') END = 'object'
                    AND CASE WHEN json_valid(event_json)
                             THEN json_extract(event_json, '{ELICITATION}.mode') END IS NULL"
            ),
            [],
        )
        .context("tag retained elicitations")?;
    if tagged > 0 {
        info!(target: "migrations.v072", "Tagged {tagged} retained elicitation(s) as form mode");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::approvals::Nonce;
    use crate::acp::elicitations::{Elicitation, ElicitationKind};
    use crate::acp::event_store::EventStore;
    use crate::acp::state::Event;

    fn stored(path: &Path, seq: i64) -> String {
        rusqlite::Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT event_json FROM acp_events WHERE session_id = 's' AND seq = ?1",
                [seq],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn legacy_elicitations_become_form_mode_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        migrate_database(&path).unwrap();
        assert!(!path.exists());
        drop(EventStore::open(&path, 0).unwrap());

        let event = Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce("n-1".into()),
                message: "Pick".into(),
                title: None,
                description: None,
                tool_call_id: None,
                kind: ElicitationKind::Form { questions: vec![] },
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        };
        // The stored shape before the tag: no `mode`, a bare `questions`.
        let mut legacy = serde_json::to_value(&event).unwrap();
        let body = legacy["ElicitationRequested"]["elicitation"]
            .as_object_mut()
            .unwrap();
        assert_eq!(body.remove("mode"), Some("form".into()));
        let current = legacy;
        let schema = crate::events::Schema::new("acp").unwrap();
        let conn = crate::events::open(&path, &schema).unwrap();
        crate::events::insert_event(&conn, &schema, "s", 1, &current.to_string(), 1).unwrap();
        let other = serde_json::to_string(&Event::ThinkingStarted).unwrap();
        crate::events::insert_event(&conn, &schema, "s", 2, &other, 1).unwrap();
        drop(conn);

        migrate_database(&path).unwrap();
        let after = (stored(&path, 1), stored(&path, 2));
        migrate_database(&path).unwrap();
        assert_eq!((stored(&path, 1), stored(&path, 2)), after, "idempotent");
        assert_eq!(after.1, other);

        let store = EventStore::open(&path, 0).unwrap();
        let replayed = store.replay_from("s", 0);
        let Some((1, Event::ElicitationRequested { elicitation })) = replayed.first() else {
            panic!("expected the elicitation to replay: {replayed:?}");
        };
        assert_eq!(
            elicitation.kind,
            ElicitationKind::Form { questions: vec![] }
        );
    }

    #[test]
    fn migrates_a_store_without_the_discriminant_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE acp_events (session_id TEXT, seq INTEGER, event_json TEXT, ts INTEGER);",
        )
        .unwrap();
        let form = r#"{"ElicitationRequested":{"elicitation":{"nonce":"n"}}}"#;
        let other = r#"{"ThinkingStarted":null}"#;
        for (seq, json) in [(1, form), (2, other)] {
            conn.execute(
                "INSERT INTO acp_events VALUES ('s', ?1, ?2, 1)",
                rusqlite::params![seq, json],
            )
            .unwrap();
        }
        drop(conn);

        migrate_database(&path).unwrap();
        assert!(stored(&path, 1).contains(r#""mode":"form""#));
        assert_eq!(stored(&path, 2), other);
    }

    #[test]
    fn skips_malformed_event_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE acp_events (session_id TEXT, seq INTEGER, event_json TEXT, ts INTEGER);",
        )
        .unwrap();
        let malformed = "not json";
        let form = r#"{"ElicitationRequested":{"elicitation":{"nonce":"n"}}}"#;
        for (seq, json) in [(1, malformed), (2, form)] {
            conn.execute(
                "INSERT INTO acp_events VALUES ('s', ?1, ?2, 1)",
                rusqlite::params![seq, json],
            )
            .unwrap();
        }
        drop(conn);

        migrate_database(&path).unwrap();
        assert_eq!(stored(&path, 1), malformed);
        assert!(stored(&path, 2).contains(r#""mode":"form""#));
    }

    #[test]
    fn leaves_a_row_without_an_elicitation_object_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE acp_events (session_id TEXT, seq INTEGER, event_json TEXT, ts INTEGER);",
        )
        .unwrap();
        let shapeless = r#"{"ElicitationRequested":{}}"#;
        let form = r#"{"ElicitationRequested":{"elicitation":{"nonce":"n"}}}"#;
        for (seq, json) in [(1, shapeless), (2, form)] {
            conn.execute(
                "INSERT INTO acp_events VALUES ('s', ?1, ?2, 1)",
                rusqlite::params![seq, json],
            )
            .unwrap();
        }
        drop(conn);

        migrate_database(&path).unwrap();
        assert_eq!(stored(&path, 1), shapeless);
        assert!(stored(&path, 2).contains(r#""mode":"form""#));
    }
}
