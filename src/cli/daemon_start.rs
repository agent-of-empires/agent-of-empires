//! Local clients share one private daemon startup path.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::acp::client::discovery::discover_env;
use crate::acp::client::{locate_daemon, ManagerError};
use crate::daemon::DaemonEndpoint;

static AUTOSTART_DISABLED: AtomicBool = AtomicBool::new(false);

/// Set once at startup from `--no-autostart` / `AOE_NO_AUTOSTART`.
pub fn set_autostart_disabled(disabled: bool) {
    AUTOSTART_DISABLED.store(disabled, Ordering::Relaxed);
}

pub(crate) fn autostart_disabled() -> bool {
    AUTOSTART_DISABLED.load(Ordering::Relaxed)
}

async fn ensure_daemon_start(
) -> Result<(DaemonEndpoint, Option<super::serve::AutostartedDaemon>), ManagerError> {
    if discover_env().is_some() || autostart_disabled() {
        return locate_daemon().await.map(|endpoint| (endpoint, None));
    }
    super::serve::ensure_local_daemon(Some(""), true)
        .await
        .map_err(|error| ManagerError::AutostartFailed(error.to_string()))
}

/// Start a local daemon if needed; only its spawning caller receives the
/// retained-launch notice.
pub(crate) async fn ensure_daemon_with_notice(
) -> Result<(DaemonEndpoint, Option<String>), ManagerError> {
    ensure_daemon_start()
        .await
        .map(|(endpoint, started)| (endpoint, started.and_then(|started| started.notice)))
}

/// Announce CLI autostart on stderr, also under `--json`.
pub async fn require_daemon() -> Result<DaemonEndpoint, ManagerError> {
    let (endpoint, started) = ensure_daemon_start().await?;
    announce_start(started);
    Ok(endpoint)
}

/// Read scope is resolved from the snapshot, not the Daemon's startup profile.
pub(crate) async fn require_local_read_daemon() -> Result<DaemonEndpoint, ManagerError> {
    let (endpoint, started) = super::serve::ensure_local_daemon(None, !autostart_disabled())
        .await
        .map_err(|error| ManagerError::AutostartFailed(error.to_string()))?;
    announce_start(started);
    Ok(endpoint)
}

/// Acquire configuration authority without requiring an existing session profile.
pub(crate) async fn require_config_daemon() -> Result<DaemonEndpoint, ManagerError> {
    if discover_env().is_some() {
        return require_daemon().await;
    }
    require_local_read_daemon().await
}

fn announce_start(started: Option<super::serve::AutostartedDaemon>) {
    if let Some(started) = started {
        super::output::diagnostic(format_args!("Started aoe daemon (pid {})", started.pid));
        if let Some(notice) = started.notice {
            super::output::diagnostic(format_args!("{notice}"));
        }
    }
}

/// Initial native bootstrap and explicit reconnect may start the local Daemon.
pub(crate) async fn ensure_native_daemon_with_notice(
    profile: &str,
) -> anyhow::Result<(DaemonEndpoint, Option<String>)> {
    if discover_env().is_some() {
        return locate_daemon()
            .await
            .map(|endpoint| (endpoint, None))
            .map_err(Into::into);
    }
    super::serve::ensure_local_daemon(Some(profile), !autostart_disabled())
        .await
        .map(|(endpoint, started)| (endpoint, started.and_then(|started| started.notice)))
}
