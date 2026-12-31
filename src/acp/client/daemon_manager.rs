//! Finds the daemon a client talks to; never starts one.

use thiserror::Error;

use super::discovery::{discover, discover_env, DiscoveryError};
use super::http::HttpError;
use crate::daemon::DaemonEndpoint;

#[derive(Debug, Error)]
pub enum ManagerError {
    #[error(
        "AOE_DAEMON_URL is set but the daemon at that URL is unreachable; check the address or unset to use a local daemon"
    )]
    EnvOverrideUnreachable,
    #[error(
        "AOE_DAEMON_URL is set but authentication was rejected; check AOE_DAEMON_TOKEN and daemon policy"
    )]
    EnvOverrideUnauthorized,
    #[error("local daemon unavailable: {0}")]
    NoDaemonRunning(#[from] DiscoveryError),
    #[error("could not start a local aoe daemon: {0}{advice}", advice = autostart_advice())]
    AutostartFailed(String),
    /// The text already says how to recover without starting an unmanaged Daemon.
    #[error("{0}")]
    ServiceDown(String),
}

fn autostart_advice() -> String {
    if let Some(advice) = crate::daemon::serve_files::failed_service_advice() {
        return format!("\n\n{advice}");
    }
    "\n\nStart one by hand with `aoe serve --core-only`, or attach to an existing remote daemon with:\n  AOE_DAEMON_URL=<url> AOE_DAEMON_TOKEN=<token> aoe …".into()
}

/// Check the selected endpoint without spawning or changing exposure.
pub async fn locate_daemon() -> Result<DaemonEndpoint, ManagerError> {
    if discover_env().is_some() {
        let endpoint = discover().map_err(|_| ManagerError::EnvOverrideUnreachable)?;
        let client = super::HttpClient::new(endpoint.clone())
            .map_err(|_| ManagerError::EnvOverrideUnreachable)?;
        return match client.health_check().await {
            Ok(()) => Ok(endpoint),
            Err(HttpError::Unauthorized) => Err(ManagerError::EnvOverrideUnauthorized),
            Err(_) => Err(ManagerError::EnvOverrideUnreachable),
        };
    }
    let endpoint = discover().map_err(ManagerError::NoDaemonRunning)?;
    let client = super::HttpClient::new(endpoint.clone())
        .map_err(|_| ManagerError::NoDaemonRunning(DiscoveryError::Unreachable))?;
    client
        .health_check()
        .await
        .map_err(|_| ManagerError::NoDaemonRunning(DiscoveryError::Unreachable))?;
    Ok(endpoint)
}
