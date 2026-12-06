//! Migration v075: attribute the Sessions earlier builds started on their own.
//! v073 gave each auto start switch a per-Project in-flight limit, but a link
//! did not record which kind started its Session, so an upgrade would count none
//! of the Sessions already running until the next auto start. The attribution
//! starts empty with this column, and is adopted once from what those builds
//! counted: a link whose item the attempt ledger shows as tried.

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
    let table: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'suggestion_links'",
            [],
            |row| row.get(0),
        )
        .ok();
    if table.is_none() {
        return Ok(());
    }
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(suggestion_links)")?
        .query_map([], |row| row.get(1))?
        .collect::<Result<_, _>>()?;
    if !columns.iter().any(|column| column == "auto_criterion") {
        conn.execute_batch("ALTER TABLE suggestion_links ADD COLUMN auto_criterion TEXT;")?;
    }
    // A link whose item is gone leaves the criterion unknown, which counts
    // nothing: the same silence that build would have had once the item left its
    // publication.
    let attributed = conn.execute(
        "UPDATE suggestion_links AS link
            SET auto_criterion = (
                SELECT json_extract(item.item_json, '$.criterion')
                  FROM suggestion_items AS item
                 WHERE item.profile = link.profile
                   AND item.provider_id = link.provider_id
                   AND item.item_id = link.item_id)
          WHERE link.auto_criterion IS NULL
            AND EXISTS (
                SELECT 1 FROM suggestion_auto_started AS tried
                 WHERE tried.profile = link.profile
                   AND tried.provider_id = link.provider_id
                   AND tried.item_id = link.item_id)",
        [],
    )?;
    if attributed > 0 {
        info!(
            target: "migrations.v075",
            "attributed {attributed} Session(s) that earlier auto start runs created"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The store as the build before this column left it.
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
                    ('default', 'acme.github', 'gone', 's-gone', 0, 'start');
             INSERT INTO suggestion_items (profile, provider_id, item_id, item_json)
             VALUES ('default', 'acme.github', 'auto', '{\"criterion\":\"assigned\"}'),
                    ('default', 'acme.github', 'by-hand', '{\"criterion\":\"assigned\"}');
             INSERT INTO suggestion_auto_started (profile, provider_id, item_id)
             VALUES ('default', 'acme.github', 'auto'),
                    ('default', 'acme.github', 'gone');",
        )
        .unwrap();
        conn
    }

    fn attributed(app_dir: &std::path::Path) -> Vec<(String, Option<String>)> {
        let conn = Connection::open(app_dir.join(crate::plugin::host_api::EVENTS_DB)).unwrap();
        let rows = conn
            .prepare("SELECT item_id, auto_criterion FROM suggestion_links ORDER BY item_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn an_earlier_auto_start_is_attributed_and_a_handed_start_is_not() {
        let dir = tempfile::tempdir().unwrap();
        drop(seeded(dir.path()));

        run_in(dir.path()).unwrap();
        run_in(dir.path()).unwrap();

        assert_eq!(
            attributed(dir.path()),
            [
                ("auto".to_string(), Some("assigned".to_string())),
                ("by-hand".to_string(), None),
                ("gone".to_string(), None),
            ]
        );
    }

    #[test]
    fn a_store_without_the_link_table_or_the_column_is_left_alone() {
        let empty = tempfile::tempdir().unwrap();
        run_in(empty.path()).unwrap();
        assert!(!empty
            .path()
            .join(crate::plugin::host_api::EVENTS_DB)
            .exists());

        let dir = tempfile::tempdir().unwrap();
        let conn = seeded(dir.path());
        conn.execute_batch(
            "ALTER TABLE suggestion_links ADD COLUMN auto_criterion TEXT;
             UPDATE suggestion_links SET auto_criterion = 'quiet' WHERE item_id = 'by-hand';",
        )
        .unwrap();
        drop(conn);
        run_in(dir.path()).unwrap();
        assert_eq!(
            attributed(dir.path()),
            [
                ("auto".to_string(), Some("assigned".to_string())),
                ("by-hand".to_string(), Some("quiet".to_string())),
                ("gone".to_string(), None),
            ],
            "a set attribution is kept"
        );
    }
}
