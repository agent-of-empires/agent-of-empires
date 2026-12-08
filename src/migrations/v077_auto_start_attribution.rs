//! Migration v077: attribute the Sessions a build without attribution started.
//! Nothing recorded which kind auto started a Session, so an upgrade would count
//! none of the ones already running. Adopt them once from the attempt ledger: a
//! link whose item it shows as tried and not failed. An adopted row has no
//! Project path, which was never stored, so its Session counts under its own
//! path.
//!
//! A hand Start is recorded as `started_via = 'start'`, exactly as auto start
//! records one, and it leaves a successful attempt of its own item behind when
//! the user retries after a failure. The old schema cannot tell the two apart, so
//! one adopted row may name a Session the user started; it holds a slot until
//! that Session idles.

use anyhow::Result;
use rusqlite::Connection;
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
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name IN
                 ('suggestion_links', 'suggestion_items', 'suggestion_auto_started')",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if tables.len() < 3 {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS suggestion_auto_sessions (
             session_id   TEXT PRIMARY KEY,
             profile      TEXT NOT NULL,
             provider_id  TEXT NOT NULL,
             item_id      TEXT NOT NULL,
             criterion    TEXT NOT NULL,
             project_path TEXT,
             pending      INTEGER NOT NULL
         );",
    )?;
    // A failed attempt left no Session behind, so its item being in the ledger
    // says nothing about the Session a link now names.
    let attributed = conn.execute(
        "INSERT OR IGNORE INTO suggestion_auto_sessions
             (session_id, profile, provider_id, item_id, criterion, project_path, pending)
         SELECT link.holder, link.profile, link.provider_id, link.item_id,
                json_extract(item.item_json, '$.criterion'), NULL, 0
           FROM suggestion_links AS link
           JOIN suggestion_items AS item
             ON item.profile = link.profile
            AND item.provider_id = link.provider_id
            AND item.item_id = link.item_id
          WHERE json_extract(item.item_json, '$.criterion') IS NOT NULL
            -- A wizard start is always the user's, whoever held the link before.
            AND link.started_via <> 'wizard'
            AND EXISTS (
                SELECT 1 FROM suggestion_auto_started AS tried
                 WHERE tried.profile = link.profile
                   AND tried.provider_id = link.provider_id
                   AND tried.item_id = link.item_id
                   AND tried.failure IS NULL)",
        [],
    )?;
    if attributed > 0 {
        info!(
            target: "migrations.v077",
            "attributed {attributed} Session(s) that earlier auto start runs created"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The store as the build before this table left it.
    fn seeded(dir: &std::path::Path) -> Connection {
        std::fs::create_dir_all(dir).unwrap();
        let conn = Connection::open(dir.join(crate::plugin::host_api::EVENTS_DB)).unwrap();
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
             CREATE TABLE suggestion_items (
                 profile     TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 item_id     TEXT NOT NULL,
                 item_json   TEXT NOT NULL,
                 position    INTEGER NOT NULL DEFAULT 0,
                 spec_hash   TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY (profile, provider_id, item_id)
             );
             CREATE TABLE suggestion_auto_started (
                 profile     TEXT NOT NULL,
                 provider_id TEXT NOT NULL,
                 item_id     TEXT NOT NULL,
                 failure     TEXT,
                 PRIMARY KEY (profile, provider_id, item_id)
             );
             INSERT INTO suggestion_links (profile, provider_id, item_id, holder, pending, started_via)
             VALUES ('default', 'acme.github', 'auto', 's-auto', 0, 'start'),
                    ('default', 'acme.github', 'by-hand', 's-hand', 0, 'start'),
                    ('default', 'acme.github', 'failed', 's-late', 0, 'start'),
                    ('default', 'acme.github', 'wizarded', 's-wizard', 0, 'wizard'),
                    ('default', 'acme.github', 'gone', 's-gone', 0, 'start');
             INSERT INTO suggestion_items (profile, provider_id, item_id, item_json)
             VALUES ('default', 'acme.github', 'auto', '{\"criterion\":\"assigned\"}'),
                    ('default', 'acme.github', 'by-hand', '{\"criterion\":\"assigned\"}'),
                    ('default', 'acme.github', 'failed', '{\"criterion\":\"assigned\"}'),
                    ('default', 'acme.github', 'wizarded', '{\"criterion\":\"assigned\"}');
             INSERT INTO suggestion_auto_started (profile, provider_id, item_id, failure)
             VALUES ('default', 'acme.github', 'auto', NULL),
                    ('default', 'acme.github', 'failed', 'Auto start failed: boom.'),
                    ('default', 'acme.github', 'wizarded', NULL),
                    ('default', 'acme.github', 'gone', NULL);",
        )
        .unwrap();
        conn
    }

    fn attributed(app_dir: &std::path::Path) -> Vec<(String, String, Option<String>)> {
        let conn = Connection::open(app_dir.join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT session_id, criterion, project_path FROM suggestion_auto_sessions
                 ORDER BY session_id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn an_earlier_auto_start_is_attributed_and_a_handed_or_failed_start_is_not() {
        let dir = tempfile::tempdir().unwrap();
        drop(seeded(dir.path()));

        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();

        assert_eq!(
            attributed(dir.path()),
            [("s-auto".to_string(), "assigned".to_string(), None)],
            "a failed attempt and a wizard start leave the item's Session alone"
        );
    }

    #[test]
    fn a_store_without_the_tables_or_with_attributions_already_is_left_alone() {
        let empty = tempfile::tempdir().unwrap();
        run_in(empty.path()).unwrap();
        assert!(!empty
            .path()
            .join(crate::plugin::host_api::EVENTS_DB)
            .exists());

        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(dir.path());
        conn.execute_batch(
            "CREATE TABLE suggestion_auto_sessions (
                 session_id   TEXT PRIMARY KEY,
                 profile      TEXT NOT NULL,
                 provider_id  TEXT NOT NULL,
                 item_id      TEXT NOT NULL,
                 criterion    TEXT NOT NULL,
                 project_path TEXT,
                 pending      INTEGER NOT NULL
             );
             INSERT INTO suggestion_auto_sessions
                 (session_id, profile, provider_id, item_id, criterion, project_path, pending)
             VALUES ('s-hand', 'default', 'acme.github', 'by-hand', 'quiet', '/repos/acme', 0);",
        )
        .unwrap();
        drop(conn);
        run_in(dir.path()).unwrap();
        assert_eq!(
            attributed(dir.path()),
            [
                ("s-auto".to_string(), "assigned".to_string(), None),
                (
                    "s-hand".to_string(),
                    "quiet".to_string(),
                    Some("/repos/acme".to_string())
                ),
            ],
            "a recorded attribution keeps its Project path"
        );
    }
}
