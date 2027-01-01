//! Add an independent, uncapped ledger for provider-switch outcomes.

use std::io::Read;
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tracing::info;

use super::v094_handoff_native_history::read_unique_component;
use crate::session::{self, TerminalHandoffIntent};

pub fn run() -> Result<()> {
    migrate_database(&session::get_app_dir()?.join("acp_events.db"))
}

/// The ledger's presence is not proof of which build stamped v094. Inspect both
/// locations that can retain a handoff, without replaying v094 or changing files.
pub(super) fn check_v094_handoff_history() -> Result<()> {
    let app = session::get_app_dir()?;
    for path in super::sessions_file::session_files(&app)? {
        if !path.try_exists()? {
            continue;
        }
        let parent = path.parent().context("sessions file has no parent")?;
        let _lock = session::acquire_storage_flock(parent, session::STORAGE_LOCK_FILENAME)?;
        let file = session::ResolvedDataFile::open(&path)?;
        let Some((mut snapshot, _)) = file.open_read_snapshot()? else {
            continue;
        };
        let mut bytes = Vec::new();
        snapshot.read_to_end(&mut bytes)?;
        let document = read_unique_component(&bytes, &path)?;
        let rows = document
            .as_array()
            .with_context(|| format!("invalid session list in {}", path.display()))?;
        for (index, row) in rows.iter().enumerate() {
            check_decision(row).with_context(|| {
                format!(
                    "invalid terminal handoff at row {index} in {}",
                    path.display()
                )
            })?;
        }
    }

    let path = app.join(session::purge_owners::FILE_NAME);
    if !path.try_exists()? {
        return Ok(());
    }
    let root = session::AnchoredDir::open(&app)?;
    let file = root.bind_file(session::purge_owners::FILE_NAME.as_ref())?;
    let (lock, lock_path) = file.open_sidecar()?;
    let _guard = session::acquire_open_storage_flock(lock, &lock_path)?;
    let Some(raw) = file.read()? else {
        return Ok(());
    };
    let journal = read_unique_component(raw.as_bytes(), &path)?;
    ensure!(
        journal.get("version").and_then(Value::as_u64) == Some(3),
        "unsupported pending purge journal version in {}",
        path.display()
    );
    let owners = journal
        .get("owners")
        .and_then(Value::as_array)
        .with_context(|| format!("invalid pending purge journal owners in {}", path.display()))?;
    for (index, owner) in owners.iter().enumerate() {
        if let Some(row) = owner
            .get("request")
            .and_then(|request| request.get("instance"))
        {
            check_decision(row).with_context(|| {
                format!(
                    "invalid terminal handoff at owner {index} in {}",
                    path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn check_decision(row: &Value) -> Result<()> {
    let Some(handoff) = row.get("terminal_handoff").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    ensure!(
        handoff
            .get("preserve_native_history")
            .and_then(Value::as_bool)
            .is_some(),
        "terminal handoff lacks a valid explicit preserve_native_history decision"
    );
    let intent = TerminalHandoffIntent::deserialize(handoff)
        .context("existing terminal handoff authority is malformed")?;
    intent.validate_relationships()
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
    info!(target: "migrations.v095", "Provider switch outcome ledger ready");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_is_idempotent_and_invents_no_switch_outcomes() {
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

        // The shipping reader now requires the scoped history metadata from v092.
        super::super::v092_reconcile_acp::migrate_database(&path).unwrap();
        migrate_database(&path).unwrap();
        migrate_database(&path).unwrap();

        let store =
            crate::acp::event_store::EventStore::open(&path, 1, Default::default()).unwrap();
        assert!(store.provider_switch_records().unwrap().is_empty());
        let replayed = store.replay_from("old-session", 0).unwrap();
        assert!(matches!(
            replayed.as_slice(),
            [stored] if stored.seq == 7
                && matches!(stored.event.as_ref(), crate::acp::Event::SessionContextReset { .. })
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
