//! What a running Daemon leaves on disk for Clients: its addresses and its log.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use super::serve_launch::launch_file;
use crate::process::{is_plain_service_name, Service, ServiceState};

/// Outlives the Daemon, unlike the rest of the serve state, so a Client can tell a restart
/// by the service manager from a Daemon that nobody runs.
const SUPERVISOR_FILE: &str = "serve.supervisor";

/// Records what starts this Daemon again; `None` forgets an earlier service.
pub fn record_service(service: Option<Service>) -> Result<()> {
    let file = launch_file(SUPERVISOR_FILE)?;
    match service {
        Some(service) => file.replace(&serde_json::to_vec(&service)?),
        None if file.read()?.is_some() => file.remove(),
        None => Ok(()),
    }
}

/// The service that ran the last Daemon. The app dir can be synced between machines, so a
/// record from another OS does not count, nor does a name that is not a plain one.
pub fn recorded_service() -> Option<Service> {
    let raw = launch_file(SUPERVISOR_FILE).ok()?.read().ok()??;
    let mut service: Service = serde_json::from_str(&raw).ok()?;
    service.name = service.name.filter(|name| is_plain_service_name(name));
    service.manager.is_on_this_os().then_some(service)
}

/// What to do when no local Daemon runs. The TUI formats it on its event loop, so it does not
/// ask the service manager.
pub fn start_advice() -> String {
    supervised_advice(|_| ServiceState::Unknown)
        .unwrap_or_else(|| "start one with `aoe serve --core-only`".into())
}

/// [`start_advice`] for a CLI command about the dashboard, which can ask the manager.
pub fn dashboard_start_advice() -> String {
    supervised_advice(Service::state).unwrap_or_else(|| "Start one with: aoe serve".into())
}

fn supervised_advice(state: impl FnOnce(&Service) -> ServiceState) -> Option<String> {
    let service = recorded_service()?;
    Some(service_advice(&service, &state(&service), None))
}

/// For a Daemon that its service manager did not bring back within `waited`.
pub fn not_restarted(service: &Service, waited: Duration) -> String {
    service_advice(service, &service.state(), Some(waited))
}

/// Agents follow this text, so it names `aoe serve`, which would start a second Daemon, only
/// once the manager says that the service is gone.
fn service_advice(service: &Service, state: &ServiceState, waited: Option<Duration>) -> String {
    let manager = service.manager.name();
    let name = service.name.as_deref().unwrap_or("for aoe");
    let start = match state {
        ServiceState::NotLoaded => {
            let lead = if waited.is_some() {
                "aoe is not running, and its"
            } else {
                "the"
            };
            return format!(
                "{lead} {manager} service {name} is not loaded. Load the service again. If you \
                 removed it, run `aoe serve` once, and aoe will start by itself from then on."
            );
        }
        ServiceState::Loaded(command) => format!("it with `{command}`."),
        ServiceState::Unknown => format!(
            "its service {name} again. If you removed that service, see \"Running under systemd \
             or launchd\" in the web dashboard guide."
        ),
    };
    match waited {
        Some(waited) => format!(
            "aoe is not running, and {manager} did not restart it within {} seconds. Start {start}",
            waited.as_secs()
        ),
        None => format!(
            "{manager} runs aoe, so do not start another one. Wait a moment and retry the same \
             command. If aoe stays down, start {start}"
        ),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ServiceManager;

    #[test]
    fn only_a_missing_service_gets_the_advice_to_run_aoe_serve() {
        let service = Service {
            manager: ServiceManager::Launchd,
            name: Some("com.example.aoe".into()),
        };
        let kickstart = "launchctl kickstart gui/501/com.example.aoe";
        for waited in [None, Some(Duration::from_secs(30))] {
            for (state, names, serve) in [
                (ServiceState::Loaded(kickstart.into()), kickstart, false),
                (
                    ServiceState::NotLoaded,
                    "com.example.aoe is not loaded",
                    true,
                ),
                (ServiceState::Unknown, "com.example.aoe", false),
            ] {
                let advice = service_advice(&service, &state, waited);
                assert!(advice.contains(names), "{advice}");
                assert_eq!(advice.contains("aoe serve"), serve, "{advice}");
            }
        }
    }
}
