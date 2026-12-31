//! Remote access view: a controller for the background `aoe serve` lifecycle, which outlives the TUI.

mod daemon;
mod device;
mod jobs;
mod render;
mod words;
mod work;

use std::cell::RefCell;
use std::future::Future;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;

use crate::acp::client::autostart::{initial_log_tail, LogContext};
use crate::cli::serve::{ServeLaunch, ServeUrl, TuiControlLease, TuiControlTarget};
use crate::server::tunnel::FunnelReach;
use crate::tui::components::hover::HoverState;
use crate::tui::dialogs::{contains, hit, target_rects};
use crate::tui::styles::Theme;
use daemon::*;
use device::{DeviceCodes, DeviceStep};
pub(crate) use jobs::ServeJobs;
use jobs::{Submitter, Ticket};
use work::{run_job, Job, JobResult, StartingObservation};

const FLASH_TTL: Duration = Duration::from_millis(1500);
const CONFIRM_TTL: Duration = Duration::from_secs(3);
/// How often the open provider screen re-checks its providers in the background.
const PROVIDER_REFRESH: Duration = Duration::from_secs(5);
/// How often an open Active view re-reads the daemon's URLs and Funnel state.
const ACCESS_REFRESH: Duration = Duration::from_secs(5);

pub enum ServeAction {
    Stop(ServeStopRequest),
    StopOwnedLaunch,
    Continue,
    Close,
}
pub struct ServeStopRequest {
    context: DashboardStop,
    retry: Option<(u64, Ticket)>,
}

#[derive(Clone)]
pub(crate) struct DashboardStop {
    target: TuiControlTarget,
    mode: ServeMode,
    transport: Option<TunnelTransport>,
}

impl ServeStopRequest {
    fn new(target: TuiControlTarget, mode: ServeMode, transport: Option<TunnelTransport>) -> Self {
        Self {
            context: DashboardStop {
                target,
                mode,
                transport,
            },
            retry: None,
        }
    }

    pub(crate) fn presentation(&self) -> DashboardStop {
        self.context.clone()
    }

    pub(crate) fn run(
        self,
        jobs: &mut ServeJobs,
    ) -> impl Future<Output = anyhow::Result<Option<String>>> + Send + 'static {
        let (attempt, ticket) = self.retry.unwrap_or_else(|| {
            (
                0,
                jobs.submitter().request(0, Job::Stop(self.context.target)),
            )
        });
        async move {
            match ticket.finish(attempt).await? {
                JobResult::Stopped(note) => Ok(note),
                JobResult::Retried { note, .. } => Ok(note),
                JobResult::Failed(message) => Err(anyhow::anyhow!(message)),
                _ => anyhow::bail!("The dashboard stop returned an unrelated result"),
            }
        }
    }
}

enum LaunchIntent {
    Start(Option<TuiControlTarget>),
    Restart(TuiControlTarget),
}

pub struct ServeLaunchRequest {
    intent: LaunchIntent,
    mode: ServeMode,
    transport: Option<TunnelTransport>,
    passphrase: Option<String>,
}

#[derive(Clone)]
pub struct ServeLaunchFailure {
    pub(crate) message: String,
    pub(crate) log_tail: LogContext,
    pub(crate) target: Option<TuiControlTarget>,
}

impl ServeLaunchFailure {
    /// Capture on the launch owner, not on the event loop.
    pub(crate) fn capture(message: String) -> Self {
        Self {
            message,
            log_tail: initial_log_tail(),
            target: None,
        }
    }
}

impl From<crate::cli::serve::TuiDashboardLaunchFailure> for ServeLaunchFailure {
    fn from(failure: crate::cli::serve::TuiDashboardLaunchFailure) -> Self {
        let error = failure.error;
        let message = if error.downcast_ref::<crate::session::LoadSource>().is_some()
            || matches!(
                error.downcast_ref::<crate::daemon::RuntimeConnectionError>(),
                Some(crate::daemon::RuntimeConnectionError::Protocol)
            ) {
            crate::session::sanitized_load_failure(&error)
        } else {
            tracing::warn!(target: "tui.home", error = %format_args!("{error:#}"), "dashboard launch failed");
            "Dashboard start failed. Check `aoe logs`; use `aoe serve --status` to inspect the current daemon. If replacement stopped its predecessor, restore the retained launch explicitly with `aoe serve --rollback`.".to_owned()
        };
        let mut captured = Self::capture(message);
        captured.target = failure.target;
        captured
    }
}

/// A dashboard launch the App runs, kept on Home so a view opened meanwhile shows it.
#[derive(Clone)]
pub enum DashboardLaunch {
    Running {
        target: LaunchTarget,
        started_at: Instant,
    },
    /// Failed with no view open; the next view shows it, once.
    Failed {
        target: LaunchTarget,
        failure: ServeLaunchFailure,
    },
}

impl DashboardLaunch {
    pub(crate) fn observed_target(self) -> Option<TuiControlTarget> {
        match self {
            Self::Running { target, .. } | Self::Failed { target, .. } => target.observed_target,
        }
    }

    pub(crate) fn stop_request(self, control: TuiControlTarget) -> ServeStopRequest {
        let target = match self {
            Self::Running { target, .. } | Self::Failed { target, .. } => target,
        };
        ServeStopRequest::new(control, target.mode, target.transport)
    }
}

#[cfg(test)]
impl DashboardLaunch {
    pub(crate) fn tunnel_for_test(started_at: Instant) -> Self {
        DashboardLaunch::Running {
            target: LaunchTarget {
                mode: ServeMode::Tunnel,
                transport: Some(TunnelTransport::Tailscale),
                passphrase: None,
                observed_target: None,
            },
            started_at,
        }
    }
}

#[derive(Clone)]
pub struct LaunchTarget {
    mode: ServeMode,
    transport: Option<TunnelTransport>,
    passphrase: Option<String>,
    observed_target: Option<TuiControlTarget>,
}

impl ServeLaunchRequest {
    pub(crate) fn target(&self) -> LaunchTarget {
        let observed_target = match &self.intent {
            LaunchIntent::Start(target) => target.clone(),
            LaunchIntent::Restart(target) => Some(target.clone()),
        };
        LaunchTarget {
            mode: self.mode,
            transport: self.transport,
            passphrase: self.passphrase.clone(),
            observed_target,
        }
    }

    pub(crate) async fn run(
        self,
        profile: String,
        predecessor_epoch: Option<String>,
    ) -> Result<crate::cli::serve::TuiDashboardLaunch, ServeLaunchFailure> {
        use clap::Parser;
        let restart = match self.intent {
            LaunchIntent::Restart(target) => Some(
                TuiControlLease::prepare(target, &tokio_util::sync::CancellationToken::new())
                    .await
                    .map_err(|error| {
                        ServeLaunchFailure::from(crate::cli::serve::TuiDashboardLaunchFailure {
                            error,
                            target: None,
                        })
                    })?,
            ),
            LaunchIntent::Start(_) => None,
        };
        // An explicit AOE_SERVE_PORT wins over the saved or random port.
        let port = std::env::var_os("AOE_SERVE_PORT")
            .is_none_or(|value| value.is_empty())
            .then(|| crate::acp::client::autostart::load_or_generate_port().to_string());
        let mut argv = vec!["aoe", "serve"];
        if let Some(port) = port.as_deref() {
            argv.extend(["--port", port]);
        }
        match self.mode {
            ServeMode::Local => argv.extend(["--host", "0.0.0.0"]),
            ServeMode::Tunnel => {
                argv.extend(["--remote", "--host", "127.0.0.1"]);
                if self.transport == Some(TunnelTransport::Cloudflare) {
                    argv.push("--no-tailscale");
                }
            }
        }
        let parsed = crate::cli::Cli::try_parse_from(argv).map_err(|error| ServeLaunchFailure {
            message: error.to_string(),
            log_tail: LogContext::default(),
            target: None,
        })?;
        let Some(crate::cli::Commands::Serve(mut args)) = parsed.command else {
            unreachable!();
        };
        args.passphrase = self.passphrase.clone();
        let mut result = crate::cli::serve::start_dashboard_for_tui(
            &profile,
            args,
            predecessor_epoch.as_deref(),
            restart,
        )
        .await
        .map_err(ServeLaunchFailure::from);
        if result.is_ok() {
            remember_last_mode(self.mode);
        }
        // A failed reconnect can follow a successor that already runs the new passphrase.
        if let Some(passphrase) = self.passphrase {
            let (passphrase, running) = if result.is_ok() {
                (passphrase, true)
            } else {
                match tokio::task::spawn_blocking(move || {
                    let running = crate::cli::serve::daemon_runs_passphrase(&passphrase);
                    (passphrase, running)
                })
                .await
                {
                    Ok(observation) => observation,
                    Err(error) => {
                        if let Err(failure) = &mut result {
                            let _ = std::fmt::Write::write_fmt(
                                &mut failure.message,
                                format_args!("\nCould not verify the rotated passphrase: {error}"),
                            );
                        }
                        return result;
                    }
                }
            };
            if running {
                save_passphrase_to_disk(&passphrase);
            }
        }
        result
    }
}

/// Persisted to `serve.mode` and `serve.last_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServeMode {
    Local,
    Tunnel,
}

impl ServeMode {
    fn file_token(self) -> &'static str {
        match self {
            ServeMode::Local => "local",
            ServeMode::Tunnel => "tunnel",
        }
    }

    fn from_file_token(s: &str) -> Option<Self> {
        match s.trim() {
            "local" => Some(ServeMode::Local),
            "tunnel" => Some(ServeMode::Tunnel),
            _ => None,
        }
    }

    /// How a running Daemon is reachable, from the `serve.mode` token it writes. A Tunnel's
    /// token names its provider ("tailscale", "tailnet", or "tunnel" for Cloudflare).
    fn reachability(s: &str) -> Option<&'static str> {
        match s.trim() {
            "tailscale" => Some("Tailscale"),
            "tunnel" => Some("Cloudflare"),
            "tailnet" => Some("Tailnet"),
            "local" => Some("Local network"),
            _ => None,
        }
    }
}

/// How the running Web dashboard is reachable, for the Connections hub.
pub fn served_via() -> Option<&'static str> {
    ServeMode::reachability(&read_app_file("serve.mode")?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TunnelTransport {
    Tailscale,
    Cloudflare,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportStatus {
    Ready,
    NotInstalled,
    /// Tailscale is logged in but the ACL doesn't grant Funnel.
    FunnelNotEnabled,
    /// A probe didn't answer in time, so the real state is unknown.
    TimedOut,
}

/// Transient message shown after a rejected keypress.
type Flash = Option<(String, Instant)>;

fn expire_flash(flash: &mut Flash) -> bool {
    let expired = flash.as_ref().is_some_and(|(_, t)| t.elapsed() > FLASH_TTL);
    if expired {
        *flash = None;
    }
    expired
}

enum ServeViewState {
    /// Waiting on the probe that decides between reattaching and the mode picker.
    Checking { attempt: u64 },
    ModePicker {
        selected: ServeMode,
        tunnel_available: bool,
        local_available: bool,
        flash: Flash,
    },
    /// Tunnel only: risk explanation plus the transport picker.
    Confirm {
        selected: TunnelTransport,
        tailscale: TransportStatus,
        cloudflare: TransportStatus,
        flash: Flash,
    },
    /// Polling `serve.url`; `transport` is None for Local and reattached daemons.
    Starting {
        mode: ServeMode,
        transport: Option<TunnelTransport>,
        passphrase: Option<String>,
        started_at: Instant,
        log_offset: u64,
    },
    Active {
        mode: ServeMode,
        transport: Option<TunnelTransport>,
        urls: Vec<ServeUrl>,
        url_index: usize,
        /// Known only when this TUI started the daemon or the server wrote it to disk.
        passphrase: Option<String>,
        /// Tailscale only: anything but `Ours` means the Funnel URL is withdrawn.
        funnel: FunnelReach,
        opened_at: Instant,
        log_offset: u64,
    },
    /// What failed, kept so a Tunnel failure can offer the other provider.
    Error {
        message: String,
        mode: ServeMode,
        transport: Option<TunnelTransport>,
    },
}

impl ServeViewState {
    fn mode_picker(cancel: &tokio_util::sync::CancellationToken) -> (Self, String) {
        let tunnel_available = crate::server::tunnel::tailscale_probe_sync(cancel)
            != crate::server::tunnel::TailscaleProbe::Unavailable
            || crate::server::tunnel::check_cloudflared(cancel).is_ok();
        let ips = crate::server::discover_tagged_ips();
        let local_available = !ips.is_empty();
        let primary = ips
            .first()
            .map(|(kind, ip)| match kind {
                crate::server::IpKind::Tailscale => format!("{ip} (Tailscale)"),
                crate::server::IpKind::Lan => format!("{ip} (LAN)"),
                crate::server::IpKind::Loopback => format!("{ip} (loopback)"),
            })
            .unwrap_or_else(|| "only localhost available".to_owned());
        // Prefer the last launched mode, falling back to whichever one is available.
        let last = read_last_mode().unwrap_or(ServeMode::Local);
        let selected = match (last, local_available, tunnel_available) {
            (ServeMode::Local, false, true) | (ServeMode::Tunnel, _, true) => ServeMode::Tunnel,
            _ => ServeMode::Local,
        };
        (
            ServeViewState::ModePicker {
                selected,
                tunnel_available,
                local_available,
                flash: None,
            },
            primary,
        )
    }

    /// The provider screen after a Tunnel failure: the provider that did not just fail is
    /// preselected when it is ready.
    fn provider_retry(
        failed: Option<TunnelTransport>,
        tailscale: TransportStatus,
        cloudflare: TransportStatus,
    ) -> Self {
        let other = match failed {
            Some(TunnelTransport::Tailscale) => Some((TunnelTransport::Cloudflare, cloudflare)),
            Some(TunnelTransport::Cloudflare) => Some((TunnelTransport::Tailscale, tailscale)),
            None => None,
        };
        let selected = match other {
            Some((transport, TransportStatus::Ready)) => transport,
            _ => default_transport(tailscale, cloudflare),
        };
        ServeViewState::Confirm {
            selected,
            tailscale,
            cloudflare,
            flash: None,
        }
    }

    fn start_failed_with(
        mode: ServeMode,
        transport: Option<TunnelTransport>,
        headline: &str,
        tail: LogContext,
    ) -> Self {
        ServeViewState::Error {
            message: format!("{headline}{}", last_log_lines(&tail)),
            mode,
            transport,
        }
    }

    /// Active once the daemon has published its URLs, Starting until then. The Funnel
    /// state goes through `shown_reach`, as every later re-read does.
    fn running(
        mode: ServeMode,
        transport: Option<TunnelTransport>,
        passphrase: Option<String>,
        urls: Vec<ServeUrl>,
        funnel: FunnelReach,
        log_offset: u64,
    ) -> Self {
        if urls.is_empty() {
            return ServeViewState::Starting {
                mode,
                transport,
                passphrase,
                started_at: Instant::now(),
                log_offset,
            };
        }
        ServeViewState::Active {
            mode,
            transport,
            funnel: shown_reach(mode, &urls, funnel),
            urls,
            url_index: 0,
            passphrase,
            opened_at: Instant::now(),
            log_offset,
        }
    }
}

/// What the last frame drew under the mouse, recorded through a `RefCell`
/// since rendering borrows the view immutably.
#[derive(Default)]
struct ServeMouse {
    /// Hints and cards, each standing for a key.
    keys: Vec<(KeyEvent, Rect)>,
    /// Values a click copies, keyed by `(label, value)`.
    copies: Vec<((&'static str, String), Rect)>,
    hover: HoverState,
}

impl ServeMouse {
    fn rects(&self) -> Vec<Rect> {
        let mut rects = target_rects(&self.keys);
        rects.extend(target_rects(&self.copies));
        rects
    }
}

/// What a restart does to the link a Device opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkChange {
    Same,
    /// The link changes, but the Device's cookies still let it in: another port (cookies are
    /// host-only, not per port), or a new token behind a passphrase sign-in.
    Moved,
    /// The Device's cookies no longer let it in: another host, which they are not sent to, or
    /// a new token that the `aoe_token` cookie of a token-only Device doesn't match.
    Replaced,
}

/// What a restart does to passphrase sign-ins on an unchanged host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Logins {
    /// No passphrase wall, or the sign-ins persist across the restart.
    Kept,
    /// The next start doesn't persist them, or the running daemon only held them in memory.
    Lost,
    /// A reattached daemon's login persistence is unknown.
    Unknown,
}

/// What a restart does to Devices. Agents keep running either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RestartEffect {
    link: LinkChange,
    logins: Logins,
    /// The next daemon puts Devices behind the passphrase login wall.
    passphrase: bool,
    /// The token is near expiry, so a standing help screen cannot say the link stays.
    may_change: bool,
    /// The Funnel URL is withdrawn and the restart takes the Funnel path, which gets the same
    /// link back only if no other server holds it.
    retakes_funnel: bool,
}

/// What the next start will do, read when R, G or help states it: the restarted daemon reads
/// all of it afresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RestartProbe {
    /// The restart takes the server's Funnel path (Tunnel only).
    on_funnel: bool,
    /// The daemon serves a `--tailnet` route, whose restart never takes the Funnel path.
    tailnet: bool,
    /// `auth.persist_sessions` as the next start reads it.
    persists: bool,
    /// The port a Local restart reuses; `None` means a fresh random one.
    port: Option<u16>,
    /// The hosts a Local restart publishes: this machine's addresses plus `localhost`.
    local_hosts: Vec<String>,
    /// The recorded named tunnel's host, which a Tunnel restart replays (Tunnel only).
    named_host: Option<String>,
    /// A Local restart inherits `AOE_SERVE_PASSPHRASE` from this process.
    local_passphrase: bool,
    /// Whether a Local restart mints a new access token.
    local_token: TokenWindow,
}

impl RestartProbe {
    fn now(
        mode: ServeMode,
        transport: Option<TunnelTransport>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Self {
        let recorded = crate::cli::serve::recorded_launch();
        match mode {
            ServeMode::Local => RestartProbe {
                on_funnel: false,
                tailnet: false,
                persists: persist_sessions(),
                port: crate::acp::client::autostart::saved_port(),
                local_hosts: crate::server::local_published_hosts()
                    .into_iter()
                    .map(|(_, host)| host)
                    .collect(),
                local_passphrase: std::env::var("AOE_SERVE_PASSPHRASE")
                    .is_ok_and(|pp| !pp.is_empty()),
                local_token: effective_token_window(recorded.as_ref(), token_window()),
                named_host: None,
            },
            ServeMode::Tunnel => RestartProbe {
                on_funnel: restart_on_funnel(transport, cancel),
                tailnet: crate::cli::serve::serving_tailnet(),
                persists: persist_sessions(),
                named_host: recorded
                    .and_then(|launch| launch.tunnel_name.and(launch.tunnel_url))
                    .and_then(|url| link_host(&url).map(str::to_owned)),
                ..RestartProbe::default()
            },
        }
    }
}

impl RestartEffect {
    /// A Tunnel keeps its host when the recorded named tunnel is replayed, or when it is on
    /// Funnel and the restart takes the Funnel path again; otherwise the server opens a fresh
    /// quick tunnel. A Local daemon republishes this machine's addresses on
    /// the reused or a random port, with a new token once the old one has aged out. Behind the
    /// passphrase wall, sign-ins then survive only if the running daemon wrote them to disk and
    /// the next start reads them back. A withdrawn Funnel URL is the one a Funnel restart takes
    /// back, so it counts as kept.
    fn of(
        mode: ServeMode,
        urls: &[ServeUrl],
        funnel: FunnelReach,
        probe: &RestartProbe,
        running_persists: Option<bool>,
    ) -> Self {
        let retakes_funnel = mode == ServeMode::Tunnel
            && !probe.tailnet
            && funnel != FunnelReach::Ours
            && probe.on_funnel
            && probe.named_host.is_none();
        let (link, passphrase) = match mode {
            ServeMode::Local => {
                let hosts_stay = urls.iter().all(|u| {
                    link_host(&u.url).is_some_and(|host| {
                        is_loopback_host(host) || probe.local_hosts.iter().any(|h| h == host)
                    })
                });
                let port_stays = probe
                    .port
                    .is_some_and(|port| urls.iter().all(|u| link_port(&u.url) == Some(port)));
                let renews = probe.local_token == TokenWindow::Renews;
                let link = if !hosts_stay || (renews && !probe.local_passphrase) {
                    LinkChange::Replaced
                } else if !port_stays || renews {
                    LinkChange::Moved
                } else {
                    LinkChange::Same
                };
                (link, probe.local_passphrase)
            }
            ServeMode::Tunnel => {
                let stays = match &probe.named_host {
                    Some(named) => urls
                        .iter()
                        .any(|u| link_host(&u.url).is_some_and(|host| host == named)),
                    // A tailnet restart replays its route, so only a `.ts.net` link stays.
                    None if probe.tailnet => urls.iter().any(|u| is_funnel_link(&u.url)),
                    None => {
                        retakes_funnel
                            || probe.on_funnel && urls.iter().any(|u| is_funnel_link(&u.url))
                    }
                };
                (
                    if stays {
                        LinkChange::Same
                    } else {
                        LinkChange::Replaced
                    },
                    true,
                )
            }
        };
        let logins = if !passphrase {
            Logins::Kept
        } else if !probe.persists {
            Logins::Lost
        } else {
            match running_persists {
                Some(true) => Logins::Kept,
                Some(false) => Logins::Lost,
                None => Logins::Unknown,
            }
        };
        RestartEffect {
            link,
            logins,
            passphrase,
            may_change: mode == ServeMode::Local && probe.local_token == TokenWindow::Boundary,
            retakes_funnel,
        }
    }
}

/// Only token auth puts a token in the link, and a restart replays the recorded auth mode.
fn effective_token_window(recorded: Option<&ServeLaunch>, window: TokenWindow) -> TokenWindow {
    let token_auth = recorded.is_none_or(|launch| launch.core_only || launch.uses_token_auth());
    if token_auth {
        window
    } else {
        TokenWindow::Reused
    }
}

fn persist_sessions() -> bool {
    crate::session::config::load_config()
        .ok()
        .flatten()
        .is_none_or(|config| config.auth.persist_sessions)
}

/// The server's choice: `--no-tailscale` for an explicit Cloudflare pick, otherwise Funnel
/// whenever `tailscale` is installed and logged in.
fn restart_on_funnel(
    transport: Option<TunnelTransport>,
    cancel: &tokio_util::sync::CancellationToken,
) -> bool {
    let no_tailscale = transport == Some(TunnelTransport::Cloudflare);
    !crate::server::tunnel::skips_tailscale(no_tailscale, None, None)
        && crate::server::tunnel::tailscale_probe_sync(cancel)
            == crate::server::tunnel::TailscaleProbe::Available
}

fn link_authority(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next()
}

fn link_host(url: &str) -> Option<&str> {
    let authority = link_authority(url)?;
    Some(
        authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    )
}

/// A Local restart binds 0.0.0.0, which keeps these reachable. IPv6 is not covered: it is not
/// bound, and `link_host` does not parse bracketed hosts.
fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The explicit port in a Local link such as `http://192.168.1.42:51234/?token=…`.
fn link_port(url: &str) -> Option<u16> {
    link_authority(url)?.rsplit_once(':')?.1.parse().ok()
}

/// The Funnel state the view shows. Only a Tunnel has one. `serve.funnel` and `serve.url` are
/// two writes, so a read between them can pair "ours" with the loopback-only URL; that is Unknown.
fn shown_reach(mode: ServeMode, urls: &[ServeUrl], read: FunnelReach) -> FunnelReach {
    if mode != ServeMode::Tunnel {
        return FunnelReach::Ours;
    }
    let loopback_only = urls
        .iter()
        .all(|url| link_host(&url.url).is_some_and(is_loopback_host));
    if matches!(read, FunnelReach::Ours | FunnelReach::Tailnet) && loopback_only {
        FunnelReach::Unknown
    } else {
        read
    }
}

/// Funnel serves the machine's stable `https://<host>.<tailnet>.ts.net` origin.
fn is_funnel_link(url: &str) -> bool {
    link_host(url).is_some_and(|host| host.ends_with(".ts.net"))
}

fn is_restart_key(code: KeyCode) -> bool {
    matches!(code, KeyCode::Char('r' | 'R'))
}

/// A key that may still be held down from before a boundary. The TUI gets no release events,
/// so a held key's repeats arrive as presses; it stays inert until a different key arrives.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HeldKey {
    /// The R that opened this screen from Connections.
    Restart,
    /// An Enter pressed during a restart check, or the Enter that confirmed one.
    Enter,
}

impl HeldKey {
    fn matches(self, code: KeyCode) -> bool {
        match self {
            Self::Restart => is_restart_key(code),
            Self::Enter => code == KeyCode::Enter,
        }
    }
}

/// Why a landed check shows its effects without asking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unasked {
    /// Enter was pressed during the first check.
    EarlyEnter,
    /// The check after a confirm found different effects.
    Changed,
}

fn funnel_reset_applies(mode: ServeMode, transport: Option<TunnelTransport>) -> bool {
    mode == ServeMode::Tunnel && transport == Some(TunnelTransport::Tailscale)
}

/// A destructive action its key armed, awaiting Enter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingConfirm {
    NewPassphrase,
    Restart,
}

enum RestartIntent {
    Confirm(PendingConfirm),
    Help,
}

enum PendingJob {
    Open,
    Passphrase,
    ErrorContext,
    RetryContext {
        failed: Option<TunnelTransport>,
    },
    ResetContext,
    Picker {
        selected: Option<ServeMode>,
    },
    Providers {
        selected: Option<TunnelTransport>,
        failed: Option<TunnelTransport>,
    },
    /// The provider screen's background re-check; any key drops it.
    ProvidersRefresh,
    Retry {
        failed: Option<TunnelTransport>,
        target: TuiControlTarget,
    },
    Reset,
    Restart {
        intent: RestartIntent,
        confirmed: Option<PendingConfirm>,
    },
    LaunchContext(ServeLaunchRequest),
    LaunchOutcome,
    Starting,
    Active,
    Access,
    Copy,
}

impl PendingJob {
    fn banner(&self) -> Option<&'static str> {
        match self {
            Self::Open => Some("Looking for a running daemon"),
            Self::RetryContext { .. } => Some("Checking Daemon identity for provider retry"),
            Self::ResetContext => Some("Checking Daemon identity for Funnel reset"),
            Self::Picker { .. } => Some("Checking access options"),
            Self::Providers { .. } => Some("Checking tunnel providers"),
            Self::Retry { .. } => Some("Stopping the observed daemon before provider retry"),
            Self::Reset => Some("Turning Funnel off; closing does not undo an admitted request"),
            _ => None,
        }
    }
}

struct PendingWork {
    attempt: u64,
    kind: PendingJob,
    mode: ServeMode,
    transport: Option<TunnelTransport>,
    ticket: Ticket,
}

pub struct ServeView {
    state: ServeViewState,
    pending_passphrase: String,
    pending_confirm: Option<(PendingConfirm, Instant)>,
    /// The error screen's Funnel reset, armed by R and awaiting Enter.
    funnel_reset_armed: Option<Instant>,
    held_key: Option<HeldKey>,
    /// A landed check that shows its effects without asking, until the next key.
    unasked: Option<(PendingConfirm, Unasked)>,
    show_help: bool,
    mouse: RefCell<ServeMouse>,
    copied: Option<(&'static str, Instant)>,
    running_persists: Option<bool>,
    restart_probe: RestartProbe,
    pending_launch: Option<ServeLaunchRequest>,
    launch_in_flight: bool,
    stop_requested: bool,
    submitter: Submitter,
    pending: Option<PendingWork>,
    /// When the provider screen last received provider statuses.
    providers_checked_at: Option<Instant>,
    last_attempt: u64,
    target: Option<crate::cli::serve::TuiControlTarget>,
    control_error: Option<String>,
    /// The last stop's warning, shown on the picker screens until the next launch.
    stop_note: Option<String>,
    local_primary: String,
    elapsed_second: Option<u64>,
    /// When Active last re-read the daemon's URLs and Funnel state.
    access_checked_at: Option<Instant>,
    /// The observed daemon serves a `--tailnet` route, so a private route is its healthy state.
    tailnet: bool,
    /// Held while a Tunnel's view is open.
    device_codes: Option<DeviceCodes>,
    device: DeviceStep,
}

impl ServeView {
    pub(crate) fn new(jobs: &mut ServeJobs) -> Self {
        let mut view = Self::with_state(ServeViewState::Checking { attempt: 0 }, jobs.submitter());
        view.request(Job::Open, PendingJob::Open);
        view.state = ServeViewState::Checking {
            attempt: view.last_attempt,
        };
        view
    }

    #[cfg(test)]
    pub(crate) fn settled(jobs: &mut ServeJobs) -> Self {
        let mut view = Self::new(jobs);
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(view.state, ServeViewState::Checking { .. }) {
            view.tick();
            assert!(Instant::now() < deadline, "Serve view never settled");
            std::thread::yield_now();
        }
        view
    }

    pub(crate) fn for_launch(launch: DashboardLaunch, jobs: &mut ServeJobs) -> Self {
        Self::for_launch_with(launch, jobs.submitter())
    }

    /// A launch view whose worker is already gone, so every job disconnects on the first tick.
    #[cfg(test)]
    pub(crate) fn for_launch_with_closed_worker(launch: DashboardLaunch) -> Self {
        Self::for_launch_with(launch, Submitter::closed_for_test())
    }

    fn for_launch_with(launch: DashboardLaunch, submitter: Submitter) -> Self {
        let (state, running, observed_target) = match launch {
            DashboardLaunch::Running { target, started_at } => (
                ServeViewState::Starting {
                    mode: target.mode,
                    transport: target.transport,
                    passphrase: target.passphrase,
                    started_at,
                    log_offset: 0,
                },
                true,
                target.observed_target,
            ),
            DashboardLaunch::Failed { target, failure } => (
                ServeViewState::start_failed_with(
                    target.mode,
                    target.transport,
                    &failure.message,
                    failure.log_tail,
                ),
                false,
                failure.target.or(target.observed_target),
            ),
        };
        let mut view = Self::with_state(state, submitter);
        view.launch_in_flight = running;
        view.target = observed_target;
        if running {
            view.request(Job::Passphrase, PendingJob::Passphrase);
        } else if view.target.is_none() {
            view.request(Job::ErrorContext, PendingJob::ErrorContext);
        }
        view
    }

    pub(crate) fn for_stop(stop: DashboardStop, jobs: &mut ServeJobs) -> Self {
        let mut view = Self::with_state(
            ServeViewState::Starting {
                mode: stop.mode,
                transport: stop.transport,
                passphrase: None,
                started_at: Instant::now(),
                log_offset: 0,
            },
            jobs.submitter(),
        );
        view.target = Some(stop.target);
        view.begin_stop();
        view
    }

    fn with_state(state: ServeViewState, submitter: Submitter) -> Self {
        Self {
            state,
            pending_passphrase: String::new(),
            pending_confirm: None,
            funnel_reset_armed: None,
            held_key: None,
            unasked: None,
            show_help: false,
            mouse: RefCell::default(),
            copied: None,
            running_persists: None,
            restart_probe: RestartProbe::default(),
            access_checked_at: None,
            tailnet: false,
            device_codes: None,
            device: DeviceStep::default(),
            pending_launch: None,
            launch_in_flight: false,
            stop_requested: false,
            submitter,
            pending: None,
            providers_checked_at: None,
            last_attempt: 0,
            target: None,
            control_error: None,
            stop_note: None,
            local_primary: String::new(),
            elapsed_second: None,
        }
    }

    #[cfg(test)]
    fn for_test(state: ServeViewState) -> Self {
        Self::with_state(state, Submitter::closed_for_test())
    }

    fn context(&self) -> (ServeMode, Option<TunnelTransport>) {
        match &self.state {
            ServeViewState::Checking { .. } => (ServeMode::Local, None),
            ServeViewState::ModePicker { selected, .. } => (*selected, None),
            ServeViewState::Confirm { selected, .. } => (ServeMode::Tunnel, Some(*selected)),
            ServeViewState::Starting {
                mode, transport, ..
            }
            | ServeViewState::Active {
                mode, transport, ..
            }
            | ServeViewState::Error {
                mode, transport, ..
            } => (*mode, *transport),
        }
    }

    fn request(&mut self, job: Job, kind: PendingJob) {
        self.pending = None;
        self.last_attempt += 1;
        let (mode, transport) = self.context();
        self.pending = Some(PendingWork {
            attempt: self.last_attempt,
            kind,
            mode,
            transport,
            ticket: self.submitter.request(self.last_attempt, job),
        });
    }

    fn request_picker(&mut self, selected: Option<ServeMode>) {
        self.request(Job::Picker, PendingJob::Picker { selected });
        self.state = ServeViewState::Checking {
            attempt: self.last_attempt,
        };
    }

    /// Hints and cards return their key; the URL, token and passphrase copy
    /// on click. Any click closes help, like any key.
    pub fn handle_click(&mut self, col: u16, row: u16) -> Option<KeyEvent> {
        if self.show_help {
            return Some(KeyEvent::from(KeyCode::Esc));
        }
        if self.copy_shown(|_, rect| contains(rect, col, row)) {
            return None;
        }
        hit(&self.mouse.get_mut().keys, col, row)
    }

    /// Copies the first drawn value that `wanted` picks by its label and place.
    fn copy_shown(&mut self, wanted: impl Fn(&str, Rect) -> bool) -> bool {
        let copies = &self.mouse.get_mut().copies;
        let Some(((label, value), _)) = copies
            .iter()
            .find(|(copy, rect)| wanted(copy.0, *rect))
            .cloned()
        else {
            return false;
        };
        self.request(Job::Copy(label, value), PendingJob::Copy);
        true
    }

    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        let mouse = self.mouse.get_mut();
        let rects = mouse.rects();
        mouse.hover.update(col, row, &rects)
    }

    /// Opened from Connections by `key`: when it was R, its hold may carry over.
    pub fn opened_by(&mut self, key: &KeyEvent) {
        self.held_key = is_restart_key(key.code).then_some(HeldKey::Restart);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ServeAction {
        self.handle_key_at(key, Instant::now())
    }

    /// [`Self::handle_key`] at `now`, the clock the confirm window is read against.
    fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> ServeAction {
        if self.held_key.is_some_and(|held| held.matches(key.code)) {
            return ServeAction::Continue;
        }
        self.held_key = None;
        self.unasked = None;
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) && !self.show_help {
            self.pending = None;
            self.pending_confirm = None;
            self.pending_launch = None;
            return ServeAction::Close;
        }
        if matches!(key.code, KeyCode::Char('s' | 'S'))
            && matches!(
                self.state,
                ServeViewState::Starting { .. }
                    | ServeViewState::Active { .. }
                    | ServeViewState::Error { .. }
            )
        {
            if self.stop_requested {
                return ServeAction::Continue;
            }
            let (mode, transport) = self.context();
            let request = match self.pending.take() {
                Some(PendingWork {
                    attempt,
                    kind: PendingJob::Retry { target, .. },
                    ticket,
                    ..
                }) => {
                    self.target = Some(target.clone());
                    let mut request = ServeStopRequest::new(target, mode, transport);
                    request.retry =
                        (!ticket.cancel_before_admission()).then_some((attempt, ticket));
                    request
                }
                _ if self.launch_in_flight || self.target.is_none() => {
                    return ServeAction::StopOwnedLaunch;
                }
                _ => ServeStopRequest::new(
                    self.target.clone().expect("observed stop target"),
                    mode,
                    transport,
                ),
            };
            self.begin_stop();
            return ServeAction::Stop(request);
        }
        if self.stop_requested {
            return if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
                ServeAction::Close
            } else {
                ServeAction::Continue
            };
        }
        if self.handle_pending_key(key.code) {
            return ServeAction::Continue;
        }
        match self.state {
            ServeViewState::Checking { .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => ServeAction::Close,
                _ => ServeAction::Continue,
            },
            ServeViewState::ModePicker { .. } => self.mode_picker_key(key.code),
            ServeViewState::Confirm { .. } => self.confirm_key(key.code),
            ServeViewState::Starting { .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => ServeAction::Close,
                _ => ServeAction::Continue,
            },
            ServeViewState::Active { .. } => self.active_key(key.code, now),
            ServeViewState::Error { .. } => self.error_key(key.code),
        }
    }

    fn handle_pending_key(&mut self, code: KeyCode) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        match &pending.kind {
            PendingJob::Providers { .. } => true,
            PendingJob::Picker { .. } => {
                let selected = match code {
                    KeyCode::Left | KeyCode::Char('h') => Some(ServeMode::Local),
                    KeyCode::Right | KeyCode::Char('l') => Some(ServeMode::Tunnel),
                    _ => return true,
                };
                self.request_picker(selected);
                true
            }
            // Only an Enter on a prompt counts, so one during either check neither confirms nor
            // cancels: a bounce can't undo a confirm.
            PendingJob::Restart { intent, .. } => {
                if code == KeyCode::Enter && matches!(intent, RestartIntent::Confirm(_)) {
                    self.held_key = Some(HeldKey::Enter);
                    return true;
                }
                let repeated = match intent {
                    RestartIntent::Confirm(PendingConfirm::Restart) => {
                        matches!(code, KeyCode::Char('r' | 'R'))
                    }
                    RestartIntent::Confirm(PendingConfirm::NewPassphrase) => {
                        matches!(code, KeyCode::Char('g' | 'G'))
                    }
                    RestartIntent::Help => code == KeyCode::Char('?'),
                };
                if repeated {
                    return true;
                }
                self.pending = None;
                false
            }
            PendingJob::Open
            | PendingJob::ErrorContext
            | PendingJob::RetryContext { .. }
            | PendingJob::ResetContext
            | PendingJob::Retry { .. }
            | PendingJob::Reset
            | PendingJob::LaunchContext(_)
            | PendingJob::LaunchOutcome => true,
            // A key restarts the interval, so typing never runs back-to-back checks.
            PendingJob::ProvidersRefresh => {
                self.pending = None;
                self.providers_checked_at = Some(Instant::now());
                false
            }
            PendingJob::Passphrase
            | PendingJob::Starting
            | PendingJob::Active
            | PendingJob::Copy => {
                self.pending = None;
                false
            }
            // A key restarts the interval, so typing never runs back-to-back reads.
            PendingJob::Access => {
                self.pending = None;
                self.access_checked_at = Some(Instant::now());
                false
            }
        }
    }

    fn mode_picker_key(&mut self, code: KeyCode) -> ServeAction {
        let ServeViewState::ModePicker {
            selected,
            tunnel_available,
            local_available,
            flash,
        } = &mut self.state
        else {
            return ServeAction::Continue;
        };
        expire_flash(flash);
        match code {
            KeyCode::Left | KeyCode::Char('h') => *selected = ServeMode::Local,
            KeyCode::Right | KeyCode::Char('l') if *tunnel_available => {
                *selected = ServeMode::Tunnel
            }
            KeyCode::Tab => {
                *selected = match *selected {
                    ServeMode::Local if *tunnel_available => ServeMode::Tunnel,
                    ServeMode::Tunnel if *local_available => ServeMode::Local,
                    other => other,
                }
            }
            KeyCode::Enter => return self.commit_mode(),
            KeyCode::Esc | KeyCode::Char('q') => return ServeAction::Close,
            _ => {}
        }
        ServeAction::Continue
    }

    fn commit_mode(&mut self) -> ServeAction {
        let ServeViewState::ModePicker {
            selected,
            tunnel_available,
            local_available,
            flash,
        } = &mut self.state
        else {
            return ServeAction::Continue;
        };
        let rejection = match *selected {
            ServeMode::Tunnel if !*tunnel_available => {
                "Install tailscale or cloudflared to enable Tunnel mode."
            }
            ServeMode::Local if !*local_available => "No non-loopback network interface available.",
            ServeMode::Tunnel => {
                self.request(
                    Job::Providers,
                    PendingJob::Providers {
                        selected: None,
                        failed: None,
                    },
                );
                return ServeAction::Continue;
            }
            ServeMode::Local => {
                self.spawn(ServeMode::Local, None);
                return ServeAction::Continue;
            }
        };
        *flash = Some((rejection.to_string(), Instant::now()));
        ServeAction::Continue
    }

    fn confirm_key(&mut self, code: KeyCode) -> ServeAction {
        let ServeViewState::Confirm {
            selected, flash, ..
        } = &mut self.state
        else {
            return ServeAction::Continue;
        };
        expire_flash(flash);
        match code {
            KeyCode::Left | KeyCode::Char('h') => *selected = TunnelTransport::Tailscale,
            KeyCode::Right | KeyCode::Char('l') => *selected = TunnelTransport::Cloudflare,
            KeyCode::Tab => {
                *selected = match *selected {
                    TunnelTransport::Tailscale => TunnelTransport::Cloudflare,
                    TunnelTransport::Cloudflare => TunnelTransport::Tailscale,
                }
            }
            KeyCode::Char('t' | 'T') => {
                *selected = TunnelTransport::Tailscale;
                return self.commit_transport();
            }
            KeyCode::Char('c' | 'C') => {
                *selected = TunnelTransport::Cloudflare;
                return self.commit_transport();
            }
            KeyCode::Enter => return self.commit_transport(),
            KeyCode::Esc | KeyCode::Char('q') => return ServeAction::Close,
            _ => {}
        }
        ServeAction::Continue
    }

    fn commit_transport(&mut self) -> ServeAction {
        let ServeViewState::Confirm {
            selected,
            tailscale,
            cloudflare,
            flash,
        } = &mut self.state
        else {
            return ServeAction::Continue;
        };
        let pick = *selected;
        let rejection = match (pick, *tailscale, *cloudflare) {
            (TunnelTransport::Tailscale, TransportStatus::Ready, _)
            | (TunnelTransport::Cloudflare, _, TransportStatus::Ready) => {
                self.spawn(ServeMode::Tunnel, Some(pick));
                return ServeAction::Continue;
            }
            (TunnelTransport::Tailscale, TransportStatus::FunnelNotEnabled, _) => {
                "Tailscale Funnel isn't enabled for this node; pick Cloudflare or update your ACL."
            }
            (TunnelTransport::Tailscale, TransportStatus::TimedOut, TransportStatus::Ready) => {
                "Tailscale didn't answer in time; checking again, or pick Cloudflare."
            }
            (TunnelTransport::Tailscale, TransportStatus::TimedOut, _) => {
                "Tailscale didn't answer in time; checking again."
            }
            (TunnelTransport::Tailscale, ..) => "Tailscale isn't installed; pick Cloudflare.",
            (TunnelTransport::Cloudflare, TransportStatus::TimedOut, _) => {
                "cloudflared isn't installed, and Tailscale didn't answer in time; checking again."
            }
            (TunnelTransport::Cloudflare, ..) => "cloudflared isn't installed; pick Tailscale.",
        };
        *flash = Some((rejection.to_string(), Instant::now()));
        ServeAction::Continue
    }

    fn spawn(&mut self, mode: ServeMode, transport: Option<TunnelTransport>) {
        let passphrase = (mode == ServeMode::Tunnel).then(|| self.pending_passphrase.clone());
        self.prepare_launch(ServeLaunchRequest {
            intent: LaunchIntent::Start(self.target.clone()),
            mode,
            transport,
            passphrase,
        });
    }

    fn prepare_launch(&mut self, request: ServeLaunchRequest) {
        self.unasked = None;
        self.pending_confirm = None;
        self.show_help = false;
        self.stop_note = None;
        self.launch_in_flight = true;
        self.state = ServeViewState::Starting {
            mode: request.mode,
            transport: request.transport,
            passphrase: request.passphrase.clone(),
            started_at: Instant::now(),
            log_offset: 0,
        };
        let needs_passphrase = matches!(&request.intent, LaunchIntent::Start(_))
            && request.mode == ServeMode::Tunnel
            && request.passphrase.as_ref().is_none_or(String::is_empty);
        self.request(
            Job::LaunchContext { needs_passphrase },
            PendingJob::LaunchContext(request),
        );
    }

    pub(crate) fn take_launch(&mut self) -> Option<ServeLaunchRequest> {
        self.pending_launch.take()
    }

    pub(crate) fn finish_launch(
        &mut self,
        result: Result<TuiControlTarget, ServeLaunchFailure>,
        observed_target: Option<TuiControlTarget>,
    ) {
        if self.stop_requested || !self.launch_in_flight {
            return;
        }
        let ServeViewState::Starting {
            mode,
            transport,
            passphrase,
            log_offset,
            ..
        } = &mut self.state
        else {
            return;
        };
        let (mode, transport) = (*mode, *transport);
        match result {
            Ok(target) => {
                self.launch_in_flight = false;
                self.target = Some(target.clone());
                let job = Job::LaunchOutcome {
                    target,
                    mode,
                    transport,
                    passphrase: passphrase.take(),
                    log_offset: *log_offset,
                };
                self.request(job, PendingJob::LaunchOutcome);
            }
            Err(failure) => {
                self.launch_in_flight = false;
                self.target = failure.target.or(observed_target);
                self.state = ServeViewState::start_failed_with(
                    mode,
                    transport,
                    &failure.message,
                    failure.log_tail,
                );
                if self.target.is_none() {
                    self.request(Job::ErrorContext, PendingJob::ErrorContext);
                }
            }
        }
    }

    pub(crate) fn refuse_stop(&mut self) {
        self.pending = None;
        self.funnel_reset_armed = None;
        self.stop_requested = false;
        let (mode, transport) = self.context();
        self.fail_work(
            mode,
            transport,
            "No verified Daemon identity or App-owned launch is available; Stop was not performed. Inspect `aoe serve --status` before retrying.".to_owned(),
        );
    }

    pub(crate) fn begin_stop(&mut self) {
        self.pending = None;
        self.unasked = None;
        self.pending_confirm = None;
        self.funnel_reset_armed = None;
        self.pending_launch = None;
        self.show_help = false;
        self.stop_requested = true;
        self.launch_in_flight = true;
    }

    pub(crate) fn resume_owned_stop(&mut self, launch_started_at: Instant) {
        if self.stop_requested || !self.launch_in_flight {
            return;
        }
        if matches!(
            self.state,
            ServeViewState::Starting { started_at, .. } if started_at == launch_started_at
        ) {
            self.begin_stop();
        }
    }

    pub(crate) fn bind_stop_target(&mut self, target: &TuiControlTarget) {
        if self.stop_requested {
            self.target = Some(target.clone());
        }
    }

    pub(crate) fn finish_stop(&mut self, result: Result<Option<String>, String>) {
        if !self.stop_requested {
            return;
        }
        self.stop_requested = false;
        self.launch_in_flight = false;
        let (mode, transport) = self.context();
        match result {
            Ok(note) => {
                self.stop_note = note;
                self.request_picker(None);
            }
            Err(message) => {
                self.state = ServeViewState::Error {
                    message,
                    mode,
                    transport,
                };
                if self.target.is_none() {
                    self.control_error = None;
                    self.request(Job::ErrorContext, PendingJob::ErrorContext);
                }
            }
        }
    }

    fn active_key(&mut self, code: KeyCode, now: Instant) -> ServeAction {
        if std::mem::take(&mut self.show_help) {
            return ServeAction::Continue;
        }
        // Any key ends an armed confirm; only Enter carries it out, so a held key never does.
        let armed = self
            .pending_confirm
            .take()
            .filter(|(_, when)| now.saturating_duration_since(*when) <= CONFIRM_TTL)
            .map(|(action, _)| action);
        if let (DeviceStep::Asking { id, .. }, Some(codes)) = (&self.device, &self.device_codes) {
            let allow = match code {
                _ if armed.is_some() => None,
                KeyCode::Char('a' | 'A') => Some(true),
                KeyCode::Char('n' | 'N') => Some(false),
                _ => None,
            };
            if let Some(allow) = allow {
                codes.answer(id, allow);
                self.device = codes.step();
                return ServeAction::Continue;
            }
        }
        let (mode, transport) = self.context();
        let mut confirmed = None;
        let intent = match code {
            KeyCode::Enter => {
                confirmed = armed;
                if armed.is_some() {
                    self.held_key = Some(HeldKey::Enter);
                }
                armed.map(RestartIntent::Confirm)
            }
            KeyCode::Char('g' | 'G') if mode == ServeMode::Tunnel => {
                Some(RestartIntent::Confirm(PendingConfirm::NewPassphrase))
            }
            code if is_restart_key(code) => Some(RestartIntent::Confirm(PendingConfirm::Restart)),
            KeyCode::Char('?') => Some(RestartIntent::Help),
            KeyCode::Char('c' | 'C') => {
                self.copy_shown(|label, rect| label == "Link" && !rect.is_empty());
                None
            }
            KeyCode::Tab => {
                if let ServeViewState::Active {
                    urls, url_index, ..
                } = &mut self.state
                {
                    if urls.len() > 1 {
                        *url_index = (*url_index + 1) % urls.len();
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(intent) = intent {
            self.request(
                Job::Restart(mode, transport),
                PendingJob::Restart { intent, confirmed },
            );
        }
        ServeAction::Continue
    }

    fn request_provider_retry(&mut self, failed: Option<TunnelTransport>) {
        match self.target.take() {
            Some(target) => self.request(
                Job::Retry(target.clone()),
                PendingJob::Retry { failed, target },
            ),
            None => self.request(Job::ErrorContext, PendingJob::RetryContext { failed }),
        }
    }

    fn request_funnel_reset(&mut self) {
        match &self.target {
            Some(target) => self.request(Job::Reset(target.clone()), PendingJob::Reset),
            None => self.request(Job::ErrorContext, PendingJob::ResetContext),
        }
    }

    fn error_key(&mut self, code: KeyCode) -> ServeAction {
        let ServeViewState::Error {
            mode, transport, ..
        } = &self.state
        else {
            return ServeAction::Continue;
        };
        let reset = funnel_reset_applies(*mode, *transport);
        let failed = *transport;
        let armed = self
            .funnel_reset_armed
            .take()
            .is_some_and(|when| when.elapsed() <= CONFIRM_TTL);
        match code {
            KeyCode::Char('p' | 'P') if *mode == ServeMode::Tunnel => {
                self.request_provider_retry(failed);
            }
            code if reset && is_restart_key(code) => self.funnel_reset_armed = Some(Instant::now()),
            KeyCode::Enter if reset && armed => self.request_funnel_reset(),
            KeyCode::Enter | KeyCode::Char(' ') => return ServeAction::Close,
            _ => {}
        }
        ServeAction::Continue
    }

    fn apply_restart(
        &mut self,
        fresh: RestartProbe,
        intent: RestartIntent,
        confirmed: Option<PendingConfirm>,
        now: Instant,
    ) {
        let ServeViewState::Active {
            mode,
            transport,
            urls,
            funnel,
            ..
        } = &self.state
        else {
            return;
        };
        let (mode, transport, funnel) = (*mode, *transport, *funnel);
        let RestartIntent::Confirm(action) = intent else {
            self.restart_probe = fresh;
            self.show_help = true;
            return;
        };
        let repeated = confirmed == Some(action);
        let unchanged = action == PendingConfirm::NewPassphrase
            || RestartEffect::of(mode, urls, funnel, &fresh, self.running_persists)
                == RestartEffect::of(
                    mode,
                    urls,
                    funnel,
                    &self.restart_probe,
                    self.running_persists,
                );
        if repeated && unchanged {
            let Some(target) = self.target.clone() else {
                self.fail_work(
                    mode,
                    transport,
                    "Restart requires a verified Daemon identity. Reopen the dashboard before retrying.".to_owned(),
                );
                return;
            };
            let passphrase = if action == PendingConfirm::NewPassphrase {
                self.pending_passphrase = generate_passphrase();
                Some(self.pending_passphrase.clone())
            } else {
                None
            };
            self.prepare_launch(ServeLaunchRequest {
                intent: LaunchIntent::Restart(target),
                mode,
                transport,
                passphrase,
            });
        } else {
            self.restart_probe = fresh;
            if self.held_key == Some(HeldKey::Enter) {
                // That Enter may still be held, so asking now could take its repeat as a
                // confirm. An R or G ends the repeat and checks again.
                let why = if repeated {
                    Unasked::Changed
                } else {
                    Unasked::EarlyEnter
                };
                self.unasked = Some((action, why));
            } else {
                // The prompt shows now, so its window starts now.
                self.pending_confirm = Some((action, now));
            }
        }
    }

    /// Drain one bounded result and expire UI clocks. No process or filesystem work.
    pub fn tick(&mut self) -> bool {
        let changed = self.tick_at(Instant::now());
        self.watch_devices() || changed
    }

    /// Keeps a one-time code going while a running Tunnel's view is open, and none otherwise.
    fn watch_devices(&mut self) -> bool {
        let wanted = cfg!(feature = "web")
            && self.target.is_some()
            && !self.stop_requested
            && matches!(
                self.state,
                ServeViewState::Active {
                    mode: ServeMode::Tunnel,
                    ..
                }
            );
        if !wanted {
            self.device_codes = None;
        } else if self.device_codes.is_none() {
            self.device_codes = Some(DeviceCodes::open());
        }
        let step = self
            .device_codes
            .as_ref()
            .map(DeviceCodes::step)
            .unwrap_or_default();
        let changed = step != self.device;
        self.device = step;
        changed
    }

    /// [`Self::tick`] at `now`, which arms and expires the confirm window.
    fn tick_at(&mut self, now: Instant) -> bool {
        use std::sync::mpsc::TryRecvError;
        let mut changed = false;
        if let Some(pending) = &mut self.pending {
            let result = pending.ticket.try_recv();
            match result {
                Ok((attempt, result)) if attempt == pending.attempt => {
                    let pending = self.pending.take().expect("pending result");
                    changed = self.apply_result(pending, result, now);
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    let pending = self.pending.take().expect("closed pending worker");
                    self.fail_pending(
                        pending.kind,
                        pending.mode,
                        pending.transport,
                        "The background Serve worker stopped. An admitted operation may have changed state; inspect `aoe serve --status` before retrying.".to_owned(),
                    );
                    changed = true;
                }
            }
        }
        if self
            .pending_confirm
            .is_some_and(|(_, when)| now.saturating_duration_since(when) > CONFIRM_TTL)
        {
            self.pending_confirm = None;
            changed = true;
        }
        if self
            .funnel_reset_armed
            .is_some_and(|when| when.elapsed() > CONFIRM_TTL)
        {
            self.funnel_reset_armed = None;
            changed = true;
        }
        if self
            .copied
            .is_some_and(|(_, when)| when.elapsed() > FLASH_TTL)
        {
            self.copied = None;
            changed = true;
        }
        match &mut self.state {
            ServeViewState::ModePicker { flash, .. } | ServeViewState::Confirm { flash, .. } => {
                changed |= expire_flash(flash);
            }
            _ => {}
        }
        if self.pending.is_none() && !self.launch_in_flight && !self.stop_requested {
            match self.state {
                ServeViewState::Confirm { .. }
                    if self
                        .providers_checked_at
                        .is_none_or(|at| at.elapsed() >= PROVIDER_REFRESH) =>
                {
                    self.request(Job::Providers, PendingJob::ProvidersRefresh);
                }
                ServeViewState::Starting {
                    mode, transport, ..
                } => {
                    if let Some(target) = self.target.clone() {
                        self.request(Job::ObserveStarting(target), PendingJob::Starting);
                    } else {
                        self.fail_work(
                            mode,
                            transport,
                            "The starting Daemon has no verified identity; reopen Remote Access before retrying."
                                .to_owned(),
                        );
                        changed = true;
                    }
                }
                ServeViewState::Active {
                    mode,
                    ref passphrase,
                    opened_at,
                    ..
                } => {
                    let access_due = self
                        .access_checked_at
                        .map_or(opened_at, |checked| checked.max(opened_at))
                        .elapsed()
                        >= ACCESS_REFRESH;
                    match self.target.clone() {
                        Some(target) if access_due => {
                            self.request(Job::RefreshAccess(target), PendingJob::Access)
                        }
                        target => {
                            let target = target
                                .filter(|_| mode == ServeMode::Tunnel && passphrase.is_none());
                            self.request(Job::ObserveActive(target), PendingJob::Active)
                        }
                    }
                }
                _ => {}
            }
        }
        let elapsed = match &self.state {
            ServeViewState::Starting { started_at, .. }
                if !self.stop_requested
                    && self
                        .pending
                        .as_ref()
                        .is_none_or(|pending| pending.kind.banner().is_none()) =>
            {
                Some(started_at.elapsed().as_secs())
            }
            _ => None,
        };
        changed |= self.elapsed_second != elapsed;
        self.elapsed_second = elapsed;
        changed
    }

    fn fail_pending(
        &mut self,
        kind: PendingJob,
        mode: ServeMode,
        transport: Option<TunnelTransport>,
        message: String,
    ) {
        // A background re-check that fails leaves the screen as it is and tries again later.
        if matches!(kind, PendingJob::ProvidersRefresh) {
            self.providers_checked_at = Some(Instant::now());
            return;
        }
        if let PendingJob::Retry { target, .. } = kind {
            self.target = Some(target);
            self.fail_work(mode, transport, message);
            return;
        }
        if matches!(
            kind,
            PendingJob::ErrorContext | PendingJob::RetryContext { .. } | PendingJob::ResetContext
        ) && matches!(self.state, ServeViewState::Error { .. })
        {
            self.target = None;
            self.control_error = Some(message);
        } else {
            self.fail_work(mode, transport, message);
        }
    }

    fn fail_work(&mut self, mode: ServeMode, transport: Option<TunnelTransport>, message: String) {
        self.unasked = None;
        self.pending_confirm = None;
        self.pending_launch = None;
        self.launch_in_flight = false;
        self.show_help = false;
        self.control_error = None;
        self.state = ServeViewState::Error {
            message,
            mode,
            transport,
        };
    }

    /// Applies a re-read of the running daemon's URLs and Funnel state. The selected URL stays
    /// selected by its label when the list changes, as a rotated token changes every URL.
    fn apply_access(&mut self, observation: StartingObservation) -> bool {
        let ServeViewState::Active {
            mode,
            urls,
            url_index,
            funnel,
            ..
        } = &mut self.state
        else {
            return false;
        };
        if !observation.running || observation.urls.is_empty() {
            return false;
        }
        let next = shown_reach(*mode, &observation.urls, observation.funnel);
        let mut changed = std::mem::replace(funnel, next) != next;
        changed |= std::mem::replace(&mut self.tailnet, observation.tailnet) != observation.tailnet;
        if observation.urls != *urls {
            let label = urls.get(*url_index).map(|url| url.label.clone());
            *url_index = label
                .and_then(|label| observation.urls.iter().position(|url| url.label == label))
                .unwrap_or(0);
            *urls = observation.urls;
            changed = true;
        }
        changed
    }

    fn apply_result(&mut self, pending: PendingWork, result: JobResult, now: Instant) -> bool {
        match (pending.kind, result) {
            (kind, JobResult::Failed(message)) => {
                self.fail_pending(kind, pending.mode, pending.transport, message)
            }
            (
                kind @ (PendingJob::Open | PendingJob::Picker { .. } | PendingJob::LaunchOutcome),
                JobResult::Snapshot(snapshot),
            ) => {
                if matches!(&kind, PendingJob::Open | PendingJob::Picker { .. })
                    && !matches!(self.state, ServeViewState::Checking { attempt } if attempt == pending.attempt)
                {
                    return false;
                }
                self.state = snapshot.state;
                if let PendingJob::Picker {
                    selected: Some(want),
                } = kind
                {
                    if let ServeViewState::ModePicker { selected, .. } = &mut self.state {
                        *selected = want;
                    }
                }
                self.target = Some(snapshot.target);
                self.tailnet = snapshot.tailnet;
                self.control_error = None;
                if let Some(passphrase) = snapshot.passphrase {
                    self.pending_passphrase = passphrase;
                }
                if let Some(primary) = snapshot.local_primary {
                    self.local_primary = primary;
                }
                self.launch_in_flight = false;
            }
            (
                kind @ (PendingJob::ErrorContext
                | PendingJob::RetryContext { .. }
                | PendingJob::ResetContext),
                JobResult::ErrorContext(target),
            ) => {
                self.target = Some(target);
                self.control_error = None;
                match kind {
                    PendingJob::RetryContext { failed } => self.request_provider_retry(failed),
                    PendingJob::ResetContext => self.request_funnel_reset(),
                    _ => {}
                }
            }
            (PendingJob::Passphrase, JobResult::Passphrase(passphrase)) => {
                self.pending_passphrase = passphrase
            }
            (
                PendingJob::Providers { selected, failed },
                JobResult::Providers(tailscale, cloudflare),
            ) => {
                self.state = ServeViewState::provider_retry(failed, tailscale, cloudflare);
                self.providers_checked_at = Some(Instant::now());
                if let (
                    ServeViewState::Confirm {
                        selected: current, ..
                    },
                    Some(selected),
                ) = (&mut self.state, selected)
                {
                    *current = selected;
                }
            }
            (
                PendingJob::ProvidersRefresh,
                JobResult::Providers(fresh_tailscale, fresh_cloudflare),
            ) => {
                if let ServeViewState::Confirm {
                    tailscale,
                    cloudflare,
                    ..
                } = &mut self.state
                {
                    *tailscale = fresh_tailscale;
                    *cloudflare = fresh_cloudflare;
                    self.providers_checked_at = Some(Instant::now());
                }
            }
            (
                PendingJob::Retry { failed, .. },
                JobResult::Retried {
                    tailscale,
                    cloudflare,
                    target,
                    note,
                },
            ) => {
                self.target = Some(target);
                self.stop_note = note;
                self.state = ServeViewState::provider_retry(failed, tailscale, cloudflare);
                self.providers_checked_at = Some(Instant::now());
            }
            (PendingJob::Reset, JobResult::Reset { port, result }) => {
                let command = port.map_or_else(
                    || "tailscale funnel off".to_owned(),
                    crate::server::tunnel::funnel_off_command,
                );
                let message = match result {
                    Ok(()) => format!("Ran `{command}`. Funnel on that port is off; other ports are untouched.\n\nPress P to pick a provider and start again."),
                    Err(error) => format!("`{command}` did not complete: {error}\n\nInspect Funnel state before retrying, then press P to pick a provider."),
                };
                self.state = ServeViewState::Error {
                    message,
                    mode: pending.mode,
                    transport: pending.transport,
                };
            }
            (PendingJob::Restart { intent, confirmed }, JobResult::Restart(fresh)) => {
                self.apply_restart(fresh, intent, confirmed, now)
            }
            (
                PendingJob::LaunchContext(mut request),
                JobResult::LaunchContext {
                    persists,
                    log_offset,
                    passphrase,
                },
            ) => {
                if let Some(passphrase) = passphrase {
                    self.pending_passphrase = passphrase;
                    request.passphrase = Some(self.pending_passphrase.clone());
                    if let ServeViewState::Starting {
                        passphrase: current,
                        ..
                    } = &mut self.state
                    {
                        *current = request.passphrase.clone();
                    }
                }
                self.running_persists = Some(persists);
                if let ServeViewState::Starting {
                    log_offset: current,
                    ..
                } = &mut self.state
                {
                    *current = log_offset;
                }
                self.pending_launch = Some(request);
            }
            (
                PendingJob::Starting | PendingJob::LaunchOutcome,
                JobResult::Starting(observation),
            ) => {
                self.launch_in_flight = false;
                self.target = Some(observation.target);
                let ServeViewState::Starting {
                    mode,
                    transport,
                    passphrase,
                    log_offset,
                    ..
                } = &mut self.state
                else {
                    return false;
                };
                let grew = *log_offset != observation.log_offset;
                *log_offset = observation.log_offset;
                if !observation.urls.is_empty() {
                    let passphrase = passphrase.take().or_else(|| {
                        (*mode == ServeMode::Tunnel)
                            .then_some(observation.passphrase)
                            .flatten()
                    });
                    let funnel = shown_reach(*mode, &observation.urls, observation.funnel);
                    self.tailnet = observation.tailnet;
                    self.state = ServeViewState::Active {
                        mode: *mode,
                        transport: *transport,
                        urls: observation.urls,
                        url_index: 0,
                        passphrase,
                        funnel,
                        opened_at: Instant::now(),
                        log_offset: observation.log_offset,
                    };
                } else if !observation.running {
                    let headline = match mode {
                        ServeMode::Tunnel => {
                            "`aoe serve --remote` exited before the tunnel came up."
                        }
                        ServeMode::Local => "`aoe serve` exited before the server started.",
                    };
                    self.state = ServeViewState::start_failed_with(
                        *mode,
                        *transport,
                        headline,
                        observation.tail,
                    );
                } else {
                    return grew;
                }
            }
            (
                PendingJob::Active,
                JobResult::Active {
                    log_offset: offset,
                    passphrase: observed_passphrase,
                },
            ) => {
                if let ServeViewState::Active {
                    mode,
                    passphrase,
                    log_offset,
                    ..
                } = &mut self.state
                {
                    let grew = *log_offset != offset;
                    *log_offset = offset;
                    let recovered = *mode == ServeMode::Tunnel
                        && passphrase.is_none()
                        && observed_passphrase.is_some();
                    if recovered {
                        *passphrase = observed_passphrase;
                    }
                    return grew || recovered;
                }
                return false;
            }
            (PendingJob::Access, JobResult::Access(observation)) => {
                self.access_checked_at = Some(Instant::now());
                return observation.is_some_and(|observation| self.apply_access(observation));
            }
            (PendingJob::Copy, JobResult::Copied(label)) => {
                self.copied = Some((label, Instant::now()))
            }
            (kind, _) => self.fail_pending(
                kind,
                pending.mode,
                pending.transport,
                "Unexpected Serve worker result; reopen the view before retrying.".to_owned(),
            ),
        }
        true
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        render::render(self, frame, area, theme);
    }
}

#[cfg(test)]
mod tests;
