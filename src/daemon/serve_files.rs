//! What a running Daemon leaves on disk for Clients: its addresses and its log.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use super::serve_launch::launch_file;
use crate::process::{is_service_name, Service, ServiceState};

/// Outlives the Daemon, unlike the rest of the serve state, so a Client can tell a restart
/// by the service manager from a Daemon that nobody runs. The app dir can be synced or copied, so
/// each machine and app dir has its own file, and neither reads nor changes another's.
fn service_file() -> Result<crate::session::ResolvedDataFile> {
    launch_file(&service_file_name()?)
}

fn service_file_name() -> Result<String> {
    let scope = namespace_scope(&crate::session::get_app_dir()?)?;
    Ok(format!("serve.supervisor.{scope}"))
}

/// Names `app_dir` on this machine.
pub fn namespace_scope(app_dir: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let host = crate::process::host_scope().context("this machine has no identity")?;
    let digest = Sha256::new()
        .chain_update(host)
        .chain_update(app_dir.canonicalize()?.as_os_str().as_encoded_bytes())
        .finalize();
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Records what starts this Daemon again; `None` forgets an earlier service.
pub fn record_service(service: Option<Service>) -> Result<()> {
    let file = service_file()?;
    match service {
        Some(service) => file.replace(&serde_json::to_vec(&service)?),
        None if file.read()?.is_some() => file.remove(),
        None => Ok(()),
    }
}

/// The service that ran the last Daemon here. A name that no unit can have does not count.
/// `Err` names a record that exists and cannot be read.
pub fn service_record() -> Result<Option<Service>, PathBuf> {
    // Without a name for it, no record was ever written.
    let (Ok(app_dir), Ok(name)) = (crate::session::get_app_dir(), service_file_name()) else {
        return Ok(None);
    };
    let unreadable = || app_dir.join(&name);
    let Some(raw) = launch_file(&name)
        .and_then(|file| file.read())
        .map_err(|_| unreadable())?
    else {
        return Ok(None);
    };
    let mut service: Service = serde_json::from_str(&raw).map_err(|_| unreadable())?;
    service.name = service.name.filter(|name| is_service_name(name));
    Ok(Some(service))
}

pub fn recorded_service() -> Option<Service> {
    service_record().ok().flatten()
}

/// Why auto-start starts nothing while the record at `path` cannot be read.
pub fn unreadable_record(path: &Path) -> String {
    format!(
        "AoE did not start its daemon: it cannot read {}, which says whether a service manager \
         runs it. Your Sessions are saved. If a service runs aoe, start that service; if none \
         does, delete the file and try again.",
        path.display()
    )
}

/// What to do when no local Daemon runs. The TUI formats it on its event loop, so it does not
/// ask the service manager.
pub fn start_advice() -> String {
    start_advice_for(|_| ServiceState::Unknown)
}

/// [`start_advice`] that first asks the service manager, so it can take a few seconds.
pub fn asked_start_advice() -> String {
    start_advice_for(Service::state)
}

fn start_advice_for(state: impl FnOnce(&Service) -> ServiceState) -> String {
    match service_record() {
        Ok(None) => "start one with `aoe serve --core-only`".into(),
        Ok(Some(service)) => format!("the {}", service_advice(&service, &state(&service))),
        Err(path) => unreadable_record(&path),
    }
}

/// [`asked_start_advice`] for a CLI command about the dashboard.
pub fn dashboard_start_advice() -> String {
    match service_record() {
        Ok(None) => "Start one with: aoe serve".into(),
        Ok(Some(service)) => format!("The {}", service_advice(&service, &service.state())),
        Err(path) => unreadable_record(&path),
    }
}

/// What to do after a failed start; `None` only without a service record.
pub fn failed_service_advice() -> Option<String> {
    let service = match service_record() {
        Ok(Some(service)) => service,
        Ok(None) => return None,
        Err(path) => return Some(unreadable_record(&path)),
    };
    Some(format!(
        "The {} starts aoe, so do not start another one. Look for the reason with `aoe logs`.",
        service_title(&service)
    ))
}

/// For a Daemon that its service manager did not bring back within `waited`.
pub fn not_restarted(service: &Service, waited: Duration) -> String {
    not_restarted_in(service, &service.state(), waited)
}

fn not_restarted_in(service: &Service, state: &ServiceState, waited: Duration) -> String {
    if *state == ServiceState::NotLoaded {
        let advice = service_advice(service, state);
        return format!("aoe is not running, and its {advice}");
    }
    format!(
        "aoe is not running, and {} did not restart it within {} seconds. Start {}",
        service.manager.name(),
        waited.as_secs(),
        how_to_start(service, state)
    )
}

/// For a lifecycle lock that another aoe process still holds after `waited`.
pub fn still_busy(waited: Duration) -> String {
    format!(
        "Another aoe process is still busy with the aoe daemon after {} seconds, for example to \
         start or update it. Try again in a moment. If this does not end, look for the reason \
         with `aoe logs`.",
        waited.as_secs()
    )
}

fn service_title(service: &Service) -> String {
    let manager = service.manager.name();
    match &service.name {
        Some(name) => format!("{manager} service {name}"),
        None => format!("{manager} service"),
    }
}

/// Agents follow this text, so it names `aoe serve`, which would start a second Daemon, only
/// once the manager says that the service is gone.
fn service_advice(service: &Service, state: &ServiceState) -> String {
    let title = service_title(service);
    if *state == ServiceState::NotLoaded {
        return format!(
            "{title} is not loaded. Load the service again. If you removed it, run `aoe serve` \
             once, and aoe will start by itself from then on."
        );
    }
    format!(
        "{title} starts aoe, so do not start another one. It may be restarting: try again in a \
         few seconds. If aoe stays down, start {}",
        how_to_start(service, state)
    )
}

fn how_to_start(service: &Service, state: &ServiceState) -> String {
    match state {
        ServiceState::Loaded(command) => format!(
            "it with `{command}`. If it does not stay up, look for the reason with `aoe logs`."
        ),
        _ => format!(
            "the {} again. If you removed it, see \"Running under systemd or launchd\" in the web \
             dashboard guide.",
            service_title(service)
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
        for (state, names, serve) in [
            (ServiceState::Loaded(kickstart.into()), kickstart, false),
            (
                ServiceState::NotLoaded,
                "com.example.aoe is not loaded",
                true,
            ),
            (
                ServiceState::Unknown,
                "start the launchd service com.example.aoe",
                false,
            ),
        ] {
            for advice in [
                service_advice(&service, &state),
                not_restarted_in(&service, &state, Duration::from_secs(30)),
            ] {
                assert!(advice.to_lowercase().contains(names), "{advice}");
                assert_eq!(advice.contains("aoe serve"), serve, "{advice}");
            }
        }
    }
}
