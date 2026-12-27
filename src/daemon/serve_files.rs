//! What a running Daemon leaves on disk for Clients: its addresses and its log.

use std::path::PathBuf;

use anyhow::Result;

use super::serve_launch::launch_file;
use crate::process::ServiceManager;

/// Outlives the Daemon, unlike the rest of the serve state, so a Client can tell a restart
/// by the service manager from a Daemon that nobody runs.
const SUPERVISOR_FILE: &str = "serve.supervisor";

/// Records who starts this Daemon again; `None` forgets an earlier service.
pub fn record_service_manager(manager: Option<ServiceManager>) -> Result<()> {
    let file = launch_file(SUPERVISOR_FILE)?;
    match manager {
        Some(manager) => file.replace(manager_name(manager).as_bytes()),
        None if file.read()?.is_some() => file.remove(),
        None => Ok(()),
    }
}

/// The service manager that ran the last Daemon.
pub fn recorded_service_manager() -> Option<ServiceManager> {
    let raw = launch_file(SUPERVISOR_FILE).ok()?.read().ok()??;
    [ServiceManager::Launchd, ServiceManager::Systemd]
        .into_iter()
        .find(|manager| manager_name(*manager) == raw.trim())
}

pub fn manager_name(manager: ServiceManager) -> &'static str {
    match manager {
        ServiceManager::Launchd => "launchd",
        ServiceManager::Systemd => "systemd",
    }
}

/// What to do when no local Daemon runs.
pub fn start_advice() -> String {
    supervised_advice().unwrap_or_else(|| "start one with `aoe serve --core-only`".into())
}

/// [`start_advice`] for a command that is about the dashboard.
pub fn dashboard_start_advice() -> String {
    supervised_advice().unwrap_or_else(|| "Start one with: aoe serve".into())
}

/// `None` when no service manager runs the Daemon. Agents follow this text, so it must not
/// name a command that starts a second Daemon.
pub fn supervised_advice() -> Option<String> {
    let manager = recorded_service_manager()?;
    let control = match manager {
        ServiceManager::Launchd => "`launchctl`",
        ServiceManager::Systemd => "`systemctl --user` (`sudo systemctl` for a system unit)",
    };
    Some(format!(
        "{} runs this Daemon, so do not start another one. Wait a moment and retry the same \
         command. If it stays down, start its service with {control}. If that service was \
         removed, see \"Running under systemd or launchd\" in the web dashboard guide",
        manager_name(manager)
    ))
}

/// One URL we can show in the Active state. Tunnel mode has a public primary
/// plus a loopback alternate for same-host clients. Local mode may have
/// multiple entries (Tailscale + LAN + localhost), and the user can Tab-cycle
/// between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeUrl {
    /// Optional human-readable label ("tailscale", "lan", "localhost").
    /// None for the primary URL, which does not need one.
    pub label: Option<String>,
    pub url: String,
}

/// Read `$APP_DIR/serve.url`. Returns `[]` when the file is missing or
/// empty. The primary URL gets `label: None` for rendering; alternates
/// carry their label.
pub fn read_serve_urls() -> Vec<ServeUrl> {
    let Some(raw) = launch_file("serve.url")
        .ok()
        .and_then(|file| file.read().ok().flatten())
    else {
        return Vec::new();
    };
    let mut out: Vec<ServeUrl> = Vec::new();
    for (i, line) in raw.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if i == 0 {
            // Primary line is the bare URL.
            out.push(ServeUrl {
                label: None,
                url: line.to_string(),
            });
        } else if let Some((label, url)) = line.split_once('\t') {
            out.push(ServeUrl {
                label: Some(label.to_string()),
                url: url.to_string(),
            });
        } else {
            // Defensive: unlabeled extra line. Show as a nameless extra.
            out.push(ServeUrl {
                label: None,
                url: line.to_string(),
            });
        }
    }
    out
}

/// Configured log shared by tracing and the Daemon's redirected stdout/stderr.
pub fn stdio_redirect_path() -> Result<PathBuf> {
    stdio_redirect_logging().map(|(path, _)| path)
}

pub(crate) fn stdio_redirect_logging() -> Result<(PathBuf, crate::session::config::LoggingConfig)> {
    let dir = crate::session::get_app_dir()?;
    let log_cfg = crate::session::load_config()
        .ok()
        .flatten()
        .map(|c| c.logging)
        .unwrap_or_default();
    let path = crate::logging::resolve_log_path(&log_cfg, &dir);
    Ok((path, log_cfg))
}
