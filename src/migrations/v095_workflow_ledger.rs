//! Preserve first workflow reports independently of retained transcript rows.

use crate::acp::event_store::EventStore;

pub(super) fn run() -> anyhow::Result<()> {
    let path = crate::session::get_app_dir()?.join("acp_events.db");
    super::v092_reconcile_acp::migrate_with_snapshot(&path, EventStore::migrate_workflow_ledger)?;
    tracing::info!(target: "migrations.v095", "Migrated workflow finish evidence");
    Ok(())
}
