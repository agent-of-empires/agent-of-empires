//! Local clients share one private daemon startup path.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::acp::client::discovery::discover_env;
use crate::acp::client::{locate_daemon, DiscoveryError, ManagerError};
use crate::daemon::serve_files::service_record;
use crate::daemon::DaemonEndpoint;

static AUTOSTART_DISABLED: AtomicBool = AtomicBool::new(false);

/// Set once at startup from `--no-autostart` / `AOE_NO_AUTOSTART`.
pub fn set_autostart_disabled(disabled: bool) {
    AUTOSTART_DISABLED.store(disabled, Ordering::Relaxed);
}

pub(crate) fn autostart_disabled() -> bool {
    AUTOSTART_DISABLED.load(Ordering::Relaxed)
}

/// Start a local daemon if needed; only its spawning caller receives the PID.
pub async fn ensure_daemon(
    announce_wait: bool,
) -> Result<(DaemonEndpoint, Option<u32>), ManagerError> {
    if discover_env().is_some() || autostart_disabled() {
        return match locate_daemon().await {
            Err(ManagerError::NoDaemonRunning(DiscoveryError::NoLocalDaemon))
                if !matches!(service_record(), Ok(None)) =>
            {
                let disabled = super::serve::LocalAutostartDisabled::new().await;
                Err(start_error(disabled.map_or_else(|error| error, Into::into)))
            }
            located => located.map(|endpoint| (endpoint, None)),
        };
    }
    super::serve::ensure_local_daemon(Some(""), true, announce_wait)
        .await
        .map_err(start_error)
}

fn start_error(error: anyhow::Error) -> ManagerError {
    let says_what_to_do = error.is::<super::serve::ServiceDown>()
        || (error.is::<super::serve::LocalAutostartDisabled>()
            && !matches!(service_record(), Ok(None)));
    if says_what_to_do {
        ManagerError::ServiceDown(error.to_string())
    } else {
        ManagerError::AutostartFailed(error.to_string())
    }
}

/// Announce CLI autostart on stderr, also under `--json`.
pub async fn require_daemon() -> Result<DaemonEndpoint, ManagerError> {
    let (endpoint, started) = ensure_daemon(true).await?;
    announce_start(started);
    Ok(endpoint)
}

/// Read scope is resolved from the snapshot, not the Daemon's startup profile.
pub(crate) async fn require_local_read_daemon() -> Result<DaemonEndpoint, ManagerError> {
    let (endpoint, started) = ensure_local_read_daemon(true).await?;
    announce_start(started);
    Ok(endpoint)
}

/// `announce_wait` prints on stderr, so a drawn TUI must not set it.
pub(crate) async fn ensure_local_read_daemon(
    announce_wait: bool,
) -> Result<(DaemonEndpoint, Option<u32>), ManagerError> {
    super::serve::ensure_local_daemon(None, !autostart_disabled(), announce_wait)
        .await
        .map_err(start_error)
}

/// Acquire configuration authority without requiring an existing session profile.
pub(crate) async fn require_config_daemon() -> Result<DaemonEndpoint, ManagerError> {
    if discover_env().is_some() {
        return require_daemon().await;
    }
    require_local_read_daemon().await
}

fn announce_start(started: Option<u32>) {
    if let Some(pid) = started {
        super::output::diagnostic(format_args!("Started aoe daemon (pid {pid})"));
    }
}

/// Initial native bootstrap and explicit reconnect may start the local Daemon.
pub async fn ensure_native_daemon(
    profile: &str,
    announce_wait: bool,
) -> anyhow::Result<DaemonEndpoint> {
    if discover_env().is_some() {
        return locate_daemon().await.map_err(Into::into);
    }
    super::serve::ensure_local_daemon(Some(profile), !autostart_disabled(), announce_wait)
        .await
        .map(|(endpoint, _)| endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn damaged_service_record_keeps_its_remedy_in_final_disabled_autostart_errors() {
        use crate::daemon::serve_files::record_service;
        use crate::process::{Service, ServiceManager};
        use crate::session::test_support::{isolate_app_dir, EnvGuard};

        let _home = isolate_app_dir();
        let _env = EnvGuard::unset(&["AOE_DAEMON_URL"]);
        record_service(Some(Service {
            manager: ServiceManager::SystemdUser,
            name: None,
        }))
        .unwrap();
        let record = std::fs::read_dir(crate::session::get_app_dir().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("serve.supervisor.")
            })
            .unwrap();
        std::fs::write(&record, "{").unwrap();
        assert!(crate::daemon::status::daemon_pid().is_none());

        let previous = AUTOSTART_DISABLED.swap(true, Ordering::Relaxed);
        let errors = [
            ensure_daemon(false).await.err(),
            ensure_local_read_daemon(false).await.err(),
        ];
        set_autostart_disabled(previous);
        for error in errors
            .into_iter()
            .map(Option::unwrap)
            .chain(std::iter::once(ManagerError::AutostartFailed(
                "daemon unavailable".into(),
            )))
        {
            let formatted = error.to_string();
            assert!(
                formatted.contains(&record.display().to_string()),
                "{formatted}"
            );
            assert!(
                formatted.contains("delete the file and try again"),
                "{formatted}"
            );
            assert!(!formatted.contains("aoe serve --core-only"), "{formatted}");
            assert!(!formatted.contains("AOE_DAEMON_URL=<url>"), "{formatted}");
        }
    }
}
