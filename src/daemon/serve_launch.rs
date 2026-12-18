//! The record of the running Daemon in `serve.launch`, and whether a live process is that Daemon.

use anyhow::{Context, Result};

/// The gates requested for dashboard HTTP and WebSocket traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// A URL token, with an optional passphrase wall.
    Token,
    /// The passphrase wall alone.
    Passphrase,
    /// Neither gate.
    None,
}

impl AuthMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::Passphrase => "passphrase",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ServeLaunch {
    pub schema: u32,
    pub pid: u32,
    /// Absent in records written before instance IDs existed (schema 1).
    #[serde(default)]
    pub instance_id: Option<String>,
    pub profile: String,
    /// Absent in records written before core-only launches existed (schema 2);
    /// such a record is always a full daemon, so `false` is the value it
    /// would have been persisted with.
    #[serde(default)]
    pub core_only: bool,
    pub host: String,
    pub port: u16,
    pub auth_mode: AuthMode,
    pub has_passphrase: bool,
    pub behind_proxy: bool,
    #[serde(default)]
    pub allow_plaintext_remote: bool,
    pub read_only: bool,
    /// CityHall client mode. Persisted so `--restart` and the `aoe update`
    /// re-exec replay it; without this the mode would silently drop because it
    /// is otherwise only carried by the `AOE_CITYHALL_MODE` env var (#7).
    #[serde(default)]
    pub cityhall: bool,
    pub remote: bool,
    pub tunnel_name: Option<String>,
    pub tunnel_url: Option<String>,
    pub no_tailscale: bool,
    #[serde(default)]
    pub tailnet: bool,
    /// Absent in records written before `--funnel-port`: a restart fills it from the setting, a
    /// rollback with the 443 those builds ran on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funnel_port: Option<crate::session::config::FunnelPort>,
    #[serde(default)]
    pub allowed_host: Vec<String>,
    #[serde(default)]
    pub allowed_origin: Vec<String>,
    /// The daemon's kernel birth, recorded at spawn. It identifies the daemon
    /// where the OS hides its environment; absent in earlier records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub birth: Option<crate::process::ProcessBirthIdentity>,
    /// Preserve unknown options when a catalogue mutation only changes the profile.
    #[serde(flatten)]
    pub additional_fields: serde_json::Map<String, serde_json::Value>,
}

impl ServeLaunch {
    pub(crate) fn uses_token_auth(&self) -> bool {
        self.auth_mode == AuthMode::Token
    }
}

pub(crate) const SERVE_LAUNCH_SCHEMA: u32 = 4;

pub(crate) const SERVE_INSTANCE_ENV: &str = "AOE_SERVE_INSTANCE_ID";

pub(crate) fn launch_file(name: &str) -> Result<crate::session::ResolvedDataFile> {
    crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?
        .bind_file(std::ffi::OsStr::new(name))
}

pub(crate) fn write_serve_launch(state: &ServeLaunch) -> Result<()> {
    launch_file("serve.launch")?.replace(&serde_json::to_vec_pretty(state)?)
}

pub(crate) fn read_serve_launch() -> Result<ServeLaunch> {
    let raw = launch_file("serve.launch")?
        .read()?
        .context("Missing daemon launch record")?;
    serde_json::from_str(&raw).context("Invalid daemon launch record")
}

pub(crate) struct LaunchProfileUpdates(Vec<(crate::session::ResolvedDataFile, Vec<u8>)>);

impl LaunchProfileUpdates {
    pub(crate) fn prepare(
        _transaction: &crate::daemon::lifecycle::Transaction,
        old_profile: &str,
        new_profile: &str,
    ) -> Result<Self> {
        let mut updates = Vec::new();
        for name in ["serve.launch", "serve.rollback.launch"] {
            let file = launch_file(name)?;
            let Some(raw) = file.read()? else { continue };
            let mut launch: ServeLaunch =
                serde_json::from_str(&raw).with_context(|| format!("Invalid {name}"))?;
            if launch.profile == old_profile {
                new_profile.clone_into(&mut launch.profile);
                updates.push((file, serde_json::to_vec_pretty(&launch)?));
            }
        }
        Ok(Self(updates))
    }

    pub(crate) fn commit(self) -> Result<()> {
        for (file, content) in self.0 {
            file.replace(&content)?;
        }
        Ok(())
    }
}

/// Whether this launch record authorizes aoe to restart the process at `pid`.
/// A record written before instance IDs existed has only the PID to go on;
/// rejecting it would tell the user their daemon was externally launched, which
/// is both false and hides the `aoe serve --restart` that does work for it.
pub(crate) fn launch_authorizes(launch: &ServeLaunch, pid: u32, instance_is_live: bool) -> bool {
    launch.pid == pid && !launch_contradicts(launch, pid, instance_is_live)
}

/// The launch settings of the daemon running as `pid`, when `serve.launch` belongs to it.
pub(crate) fn running_launch(pid: u32) -> Option<ServeLaunch> {
    read_serve_launch()
        .ok()
        .filter(|launch| launch_authorizes(launch, pid, instance_is_live(launch, pid)))
}

pub(crate) fn serve_launch_matches(pid: u32) -> bool {
    read_serve_launch()
        .is_ok_and(|launch| launch_authorizes(&launch, pid, instance_is_live(&launch, pid)))
}

pub(crate) fn instance_is_live(launch: &ServeLaunch, pid: u32) -> bool {
    launch.instance_id.as_deref().is_some_and(|instance_id| {
        live_daemon_instance_matches(pid, instance_id, launch.birth.as_ref())
    })
}

/// `true` when `serve.launch` claims this PID as our daemon but the live
/// process carries a different instance ID, which is the PID-recycle
/// signature. A missing launch record (a foreground `aoe serve` writes only
/// the PID file) or a record for a different PID is not a contradiction, so
/// stopping those still falls back to executable + subcommand verification.
pub(crate) fn launch_contradicts(launch: &ServeLaunch, pid: u32, instance_is_live: bool) -> bool {
    launch.pid == pid && launch.instance_id.is_some() && !instance_is_live
}

pub(crate) fn serve_launch_contradicts(pid: u32) -> bool {
    read_serve_launch()
        .is_ok_and(|launch| launch_contradicts(&launch, pid, instance_is_live(&launch, pid)))
}

pub(crate) fn live_daemon_instance_matches(
    pid: u32,
    instance_id: &str,
    birth: Option<&crate::process::ProcessBirthIdentity>,
) -> bool {
    crate::process::launched_process_matches(
        pid,
        &format!("{SERVE_INSTANCE_ENV}={instance_id}"),
        birth,
    )
}
