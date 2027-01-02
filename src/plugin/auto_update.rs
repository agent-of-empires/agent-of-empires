//! Opt-in clean-only plugin auto-update sweep at Daemon startup.
//!
//! Gated on `updates.auto_update_plugins` (off by default). When on, `aoe serve`
//! runs [`run_if_enabled`] at startup; it checks installed
//! external plugins for updates and applies only the ones that need no new
//! consent. Anything that changes capabilities, build steps, or UI slots is
//! skipped and left for a manual `aoe plugin update`, so a background sweep never
//! grants new capabilities or runs a changed build step unattended, and never
//! deactivates a working plugin.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::session::Config;

use super::{install, update_check};

/// The running plugin host as the sweep sees it. Kept abstract so the sweep
/// never reaches into the plugin host; the `aoe serve` daemon implements it on
/// `PluginHost`.
pub trait UpdateNotifier: Send + Sync {
    /// Surface a consent-needed skip in-product.
    fn needs_approval(&self, plugin_id: &str, reason: &str);
    /// Move a running worker onto an update that just landed.
    fn update_applied(
        self: Arc<Self>,
        plugin_id: String,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

impl UpdateNotifier for super::host::PluginHost {
    fn needs_approval(&self, plugin_id: &str, reason: &str) {
        self.notify_host(
            plugin_id,
            super::ui_state::Tone::Warn,
            format!("Update for {plugin_id} needs approval"),
            Some(reason.to_string()),
        );
    }

    fn update_applied(
        self: Arc<Self>,
        plugin_id: String,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            self.restart_worker(&plugin_id, &super::registry()).await;
        })
    }
}

/// What a sweep did, for logging and tests.
#[derive(Debug, Default)]
pub struct SweepSummary {
    pub applied: Vec<String>,
    pub skipped: Vec<(String, String)>,
    pub errors: Vec<(String, String)>,
}

/// Check outdated external plugins and apply only the clean updates. Logs each
/// outcome. Safe to call regardless of the setting; callers gate on it via
/// [`run_if_enabled`].
///
/// When a `notifier` is present (the `aoe serve` daemon), an applied update
/// restarts its worker there, and an update skipped because it needs fresh
/// consent also surfaces a notification so the dashboard shows it in-product
/// instead of only logging a CLI instruction, unless the user already dismissed
/// that exact version. Without one, a running daemon is asked to reload each
/// applied update.
pub async fn sweep(
    notifier: Option<&Arc<dyn UpdateNotifier>>,
    read_only: bool,
    shutdown: &CancellationToken,
) -> SweepSummary {
    let mut summary = SweepSummary::default();
    let statuses = match update_check::check_now(shutdown, !read_only).await {
        Ok((statuses, _)) => statuses,
        Err(error) => {
            tracing::warn!(target: "plugin.auto_update", "could not check plugins for updates: {error:#}");
            return summary;
        }
    };
    for status in statuses {
        if shutdown.is_cancelled() {
            break;
        }
        if let Some(error) = &status.error {
            tracing::warn!(
                target: "plugin.auto_update",
                plugin = %status.id,
                %error,
                "could not check plugin for updates",
            );
            summary.errors.push((status.id.clone(), error.clone()));
            continue;
        }
        if !status.needs_update {
            continue;
        }
        match install::update_clean(&status.id).await {
            Ok(install::UpdateOutcome::Applied(report)) => {
                tracing::info!(
                    target: "plugin.auto_update",
                    plugin = %report.id,
                    version = %report.version,
                    "auto-updated plugin",
                );
                match notifier {
                    Some(notifier) => Arc::clone(notifier).update_applied(report.id.clone()).await,
                    None => {
                        if let install::LiveRestart::DaemonStale { reason } =
                            install::restart_worker_live(&report.id).await
                        {
                            tracing::warn!(
                                target: "plugin.auto_update",
                                plugin = %report.id,
                                %reason,
                                "daemon did not reload the updated plugin; its worker runs the old build",
                            );
                        }
                    }
                }
                summary.applied.push(report.id);
            }
            Ok(install::UpdateOutcome::Skipped {
                id,
                reason,
                fingerprint,
            }) => {
                tracing::info!(
                    target: "plugin.auto_update",
                    plugin = %id,
                    %reason,
                    "skipped plugin auto-update; run `aoe plugin update` to review",
                );
                if let Some(notifier) = notifier {
                    if !already_dismissed(&id, &fingerprint) {
                        notifier.needs_approval(&id, &reason);
                    }
                }
                summary.skipped.push((id, reason));
            }
            Err(e) => {
                let error = format!("{e:#}");
                tracing::warn!(
                    target: "plugin.auto_update",
                    plugin = %status.id,
                    %error,
                    "plugin auto-update failed",
                );
                summary.errors.push((status.id, error));
            }
        }
    }
    summary
}

/// Whether the user already dismissed in-app the exact version a sweep skipped,
/// so the sweep does not re-notify on every daemon restart.
fn already_dismissed(id: &str, fingerprint: &str) -> bool {
    Config::load()
        .ok()
        .and_then(|c| c.plugins.get(id).and_then(|p| p.dismissed_update.clone()))
        .as_deref()
        == Some(fingerprint)
}

/// Run a consent-preserving sweep when enabled. The caller owns its lifetime.
pub async fn run_if_enabled(
    config: &Config,
    notifier: Option<Arc<dyn UpdateNotifier>>,
    read_only: bool,
    shutdown: &CancellationToken,
) {
    if !config.updates.auto_update_plugins {
        return;
    }
    let summary = sweep(notifier.as_ref(), read_only, shutdown).await;
    tracing::info!(
        target: "plugin.auto_update",
        applied = summary.applied.len(),
        skipped = summary.skipped.len(),
        errors = summary.errors.len(),
        "plugin auto-update sweep complete",
    );
}
