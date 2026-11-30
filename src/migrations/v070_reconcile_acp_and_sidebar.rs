//! Reconcile ACP history and bridge the two published meanings of v069.

pub fn run() -> anyhow::Result<()> {
    super::v068_reconcile_acp_lineages::run()?;
    super::v069_shared_custom_order::reconcile()?;
    tracing::info!(target: "migrations.v070", "Reconciled ACP history and sidebar preferences");
    Ok(())
}
