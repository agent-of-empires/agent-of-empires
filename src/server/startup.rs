//! Bringing the server up: auth mode, fd limits, the listener, and the
//! background loops it owns.

use crate::file_watch::FileWatchService;
use crate::server::push::{PushState, STATUS_CHANNEL_CAPACITY};
use crate::server::rate_limit::RateLimiter;
use crate::server::tunnel::FunnelReach;
use anyhow::Context;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::access::{
    authority_from_url, evaluate_access, is_wildcard_bind, norm_host, norm_origin,
    resolve_access_policy, AccessDecision,
};
use super::acp_events::{acp_event_listener, seed_acp_statuses};
use super::disk_watch::{disk_watcher_consumer, init_disk_watch_subscriptions};
use super::exposure_auth::AuthMode;
use super::ip_discovery::{classify_host, local_published_hosts, IpKind};
use super::reload::load_all_instances;
use super::router::build_router;
use super::serve_snapshot::{
    spawn_serve_snapshot_loop, FormFactorCounters, StructuredTelemetryCounters,
};
use super::startup_recovery::{daemon_startup_recovery_cascade, daemon_startup_recovery_mark};
use super::state::{
    AppState, CleanupDefaultsCache, ACP_CHANNEL_CAPACITY, CLEANUP_DEFAULTS_TTL,
    PENDING_ATTACHMENT_TTL,
};
use super::status_poll::{maintenance_loop, status_poll_loop};
use super::token::{
    load_or_generate_token, test_token_grace_override, test_token_lifetime_override,
    write_secret_file, TokenManager, DEFAULT_TOKEN_GRACE,
};
use crate::server::{api, callback, login, plugin_status, push, session_service, tunnel};

/// Build the owner-only `serve.url` contents for a remotely exposed daemon.
/// The public tunnel stays first for backwards-compatible display/QR consumers,
/// while the loopback alternate lets same-host clients (notably the TUI) use the
/// auth middleware's filesystem-trusted loopback bypass instead of round-tripping
/// through the tunnel and getting challenged for a browser passphrase session.
pub(super) fn remote_serve_url_contents(
    remote_base_url: &str,
    local_port: u16,
    token: Option<&str>,
) -> String {
    let with_token = |base_url: &str| {
        let base_url = base_url.trim_end_matches('/');
        match token {
            Some(token) => format!("{base_url}/?token={token}"),
            None => format!("{base_url}/"),
        }
    };

    let remote_url = with_token(remote_base_url);
    let loopback_url = with_token(&format!("http://127.0.0.1:{local_port}"));
    format!("{remote_url}\nlocalhost\t{loopback_url}\n")
}

fn https_base_of_host(entry: &str) -> Option<String> {
    let name = norm_host(entry);
    let is_address = name.parse::<std::net::IpAddr>().is_ok() || is_wildcard_bind(&name);
    if name.is_empty() || name == "localhost" || name.ends_with(".localhost") || is_address {
        return None;
    }
    let port = entry
        .trim()
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .filter(|port| *port != 443);
    Some(match port {
        Some(port) => format!("https://{name}:{port}"),
        None => format!("https://{name}"),
    })
}

fn mcp_callback_base(
    tunnel_url: Option<&str>,
    allowed_origins: &[String],
    allowed_hosts: &[String],
    host: &str,
    local_port: Option<u16>,
    behind_proxy: bool,
) -> Option<String> {
    let https = |url: &str| {
        url.starts_with("https://")
            .then(|| url.trim_end_matches('/').to_string())
    };
    if let Some(base) = tunnel_url.and_then(https) {
        return Some(base);
    }
    let (gate_hosts, _) =
        resolve_access_policy(host, local_port.unwrap_or(0), allowed_hosts, &[], None);
    let passes_host_gate = |base: &String| {
        behind_proxy
            || authority_from_url(base).is_some_and(|authority| {
                evaluate_access(Some(&authority), None, &gate_hosts, &[]) == AccessDecision::Allow
            })
    };
    if let Some(base) = allowed_origins
        .iter()
        .filter_map(|origin| https(&norm_origin(origin)))
        .find(passes_host_gate)
    {
        return Some(base);
    }
    if behind_proxy {
        return allowed_hosts
            .iter()
            .find_map(|entry| https_base_of_host(entry));
    }
    let loopback = match norm_host(host).as_str() {
        "::1" => "[::1]",
        "localhost" | "127.0.0.1" => "127.0.0.1",
        _ if is_wildcard_bind(host) => "127.0.0.1",
        _ => return None,
    };
    local_port.map(|port| format!("http://{loopback}:{port}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublishStep {
    Marker,
    Url,
}

/// Back to `healthy`, the public URL goes first and the old marker still says it isn't; any
/// other change marks first and then drops the public URL.
fn publish_order(reach: FunnelReach, healthy: FunnelReach) -> [PublishStep; 2] {
    if reach == healthy {
        [PublishStep::Url, PublishStep::Marker]
    } else {
        [PublishStep::Marker, PublishStep::Url]
    }
}

/// Whether the `.ts.net` URL is written: it works on the tailnet even when the Funnel is off.
/// `Public` is a `--tailnet` route that Funnel exposed to the internet, so its URL is withdrawn.
fn advertises_url(reach: FunnelReach) -> bool {
    matches!(reach, FunnelReach::Ours | FunnelReach::Tailnet)
}

/// The remote daemon's `serve.url`. Token rotation and a Funnel takeover both rewrite it, one at a
/// time and from the current token, so neither restores the other's stale contents.
pub(super) struct RemoteServeUrl {
    base_url: String,
    local_port: u16,
    /// Tailscale and Tailnet: any reach but the healthy one drops the public URL.
    reach: Option<tokio::sync::watch::Receiver<FunnelReach>>,
    /// The reach of a healthy route, and of a daemon nothing watches: `Tailnet` for `--tailnet`,
    /// `Ours` otherwise.
    healthy: FunnelReach,
    write: tokio::sync::Mutex<()>,
}

impl RemoteServeUrl {
    fn new(
        base_url: String,
        local_port: u16,
        reach: Option<tokio::sync::watch::Receiver<FunnelReach>>,
        healthy: FunnelReach,
    ) -> Self {
        Self {
            base_url,
            local_port,
            reach,
            healthy,
            write: tokio::sync::Mutex::new(()),
        }
    }

    fn reach(&self) -> FunnelReach {
        self.reach
            .as_ref()
            .map_or(self.healthy, |reach| *reach.borrow())
    }

    /// The public URL without the token, while other devices can open it.
    pub(super) fn advertised(&self) -> Option<&str> {
        advertises_url(self.reach()).then_some(self.base_url.as_str())
    }

    fn contents(&self, reach: FunnelReach, token: Option<&str>) -> String {
        if advertises_url(reach) {
            return remote_serve_url_contents(&self.base_url, self.local_port, token);
        }
        let base = format!("http://127.0.0.1:{}", self.local_port);
        match token {
            Some(token) => format!("{base}/?token={token}\n"),
            None => format!("{base}/\n"),
        }
    }

    /// Writes `serve.funnel` (absent while the Funnel is ours) and `serve.url` in
    /// `publish_order`, so a read between the two writes never shows a loopback-only URL
    /// without the marker that says why.
    async fn publish(&self, tokens: &TokenManager) {
        let _write = self.write.lock().await;
        let token = tokens.url_token().await;
        let reach = self.reach();
        let Ok(app_dir) = crate::session::get_app_dir() else {
            return;
        };
        for step in publish_order(reach, self.healthy) {
            match step {
                PublishStep::Marker => {
                    let marker = app_dir.join("serve.funnel");
                    match reach.marker() {
                        Some(contents) => write_secret_file(&marker, contents).await,
                        None => match tokio::fs::remove_file(&marker).await {
                            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                                tracing::debug!(target: "serve.tunnel", %error, "failed to remove serve.funnel");
                            }
                            _ => {}
                        },
                    }
                }
                PublishStep::Url => {
                    write_secret_file(
                        &app_dir.join("serve.url"),
                        &self.contents(reach, token.as_deref()),
                    )
                    .await
                }
            }
        }
    }

    /// Rewrites `serve.url` each time the Funnel's reach changes, until shutdown.
    async fn follow_funnel(
        self: Arc<Self>,
        tokens: Arc<TokenManager>,
        shutdown: CancellationToken,
    ) {
        let Some(mut reach) = self.reach.clone() else {
            return;
        };
        loop {
            tokio::select! {
                changed = reach.changed() => if changed.is_err() { return },
                _ = shutdown.cancelled() => return,
            }
            self.publish(&tokens).await;
        }
    }
}

/// Sleep until the retention sweep started at `swept_at` is due again, waking
/// at least every [`SWEEP_RECHECK`](crate::session::trash::SWEEP_RECHECK) to
/// re-read `interval`: a shortened window comes from the TUI or a hand edit as
/// often as from this daemon. False on shutdown.
async fn wait_for_trash_sweep<F, Fut>(
    swept_at: tokio::time::Instant,
    mut interval: F,
    shutdown: &CancellationToken,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Duration>,
{
    let mut due = swept_at + interval().await;
    loop {
        let recheck = tokio::time::Instant::now() + crate::session::trash::SWEEP_RECHECK;
        tokio::select! {
            _ = tokio::time::sleep_until(due.min(recheck)) => {}
            _ = shutdown.cancelled() => return false,
        }
        due = swept_at + interval().await;
        if tokio::time::Instant::now() >= due {
            return true;
        }
    }
}

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// How long a start may take to notice a signal. Leaves the tunnel its cleanup time before a
/// launcher kills this process, `UNREADY_DAEMON_GRACE` after its SIGTERM.
const STARTUP_STOP_GRACE: Duration = Duration::from_secs(3);

/// Ends a start that a signal cannot reach, because one of its steps blocks. A step that owns
/// the tunnel holds `tunnel`, so its own cleanup finishes first. `tunnel` is weak because a
/// start that fails removes its route by dropping the handle. Returns only if the normal shutdown
/// takes over, `serving`, before the grace ends.
async fn force_startup_exit(
    terminated: CancellationToken,
    serving: CancellationToken,
    tunnel: std::sync::Weak<tokio::sync::Mutex<Option<tunnel::TunnelHandle>>>,
    plugin_host: Arc<std::sync::OnceLock<Arc<crate::plugin::host::PluginHost>>>,
) {
    let overdue = async {
        terminated.cancelled().await;
        tokio::time::sleep(STARTUP_STOP_GRACE).await;
    };
    tokio::select! {
        biased;
        () = serving.cancelled() => return,
        () = overdue => {}
    }
    tracing::warn!(target: "serve.shutdown", "startup did not stop within the grace window, forcing exit");
    let reap_plugins = async {
        if let Some(host) = plugin_host.get() {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE * 4 / 5, host.shutdown()).await;
        }
    };
    let remove_tunnel = async {
        let Some(tunnel) = tunnel.upgrade() else {
            return;
        };
        let tunnel = tokio::time::timeout(2 * tunnel::FUNNEL_OFF_TIMEOUT, tunnel.lock()).await;
        // Its route outlives this process, and the next start refuses a port that has one.
        if let Some(handle) = tunnel.ok().and_then(|mut tunnel| tunnel.take()) {
            handle.shutdown().await;
        }
    };
    tokio::join!(reap_plugins, remove_tunnel);
    if let Ok(app_dir) = crate::session::get_app_dir() {
        remove_passphrase_file(&app_dir.join("serve.passphrase")).await;
    }
    std::process::exit(0);
}

/// How long a stop that reached this start may take to signal it: the service manager answers
/// it first, and takes an earlier exit for a failure.
const STOP_SIGNAL_LIMIT: Duration = Duration::from_secs(15);

/// Sends READY, then drops `held` to let waiting Clients in. Returns `held` if a signal or a stop
/// of the start `attempt` came first: they must wait for the next Daemon, and the service manager
/// must not see this one as ready.
async fn hand_off<T>(
    termination: &Termination,
    attempt: &str,
    held: T,
    mut try_ready: impl FnMut() -> std::io::Result<()>,
) -> Option<T> {
    let mut ready_deadline = None;
    loop {
        let stopped = {
            // A signal counts either before the check or after the release. Nothing here waits, so
            // a signal never waits long for this lock.
            let _ordered = termination.order();
            if termination.token.is_cancelled() {
                return Some(held);
            }
            match crate::daemon::lifecycle::try_admit(attempt) {
                None => false,
                Some(None) => true,
                Some(Some(_admission)) => match try_ready() {
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && tokio::time::Instant::now()
                                < *ready_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + READY_SEND_LIMIT
                                }) =>
                    {
                        false
                    }
                    sent => {
                        drop(held);
                        if let Err(error) = sent {
                            tracing::warn!(target: "serve.lifecycle", %error, "sd_notify READY failed");
                        }
                        return None;
                    }
                },
            }
        };
        if !stopped {
            tokio::time::sleep(Duration::from_millis(10)).await;
        } else if tokio::time::timeout(STOP_SIGNAL_LIMIT, termination.token.cancelled())
            .await
            .is_err()
        {
            termination.signal();
        }
    }
}

/// Schedule trash reconciliation and the subsequent retention sweep only after the same handoff
/// that releases waiting Clients.
async fn hand_off_and_schedule_trash<T>(
    state: &Arc<AppState>,
    termination: &Termination,
    attempt: &str,
    held: T,
    try_ready: impl FnMut() -> std::io::Result<()>,
    sweep: impl Future<Output = ()> + Send + 'static,
) -> Option<T> {
    let retained = hand_off(termination, attempt, held, try_ready).await;
    if retained.is_none() && !state.read_only {
        let state = state.clone();
        let work = state.runtime.work.clone();
        work.spawn(
            "server.trash_retention_sweep",
            Box::pin(async move {
                // Before the first purge, which needs to know where each checkout is.
                crate::server::api::reconcile_trashed_worktrees(&state).await;
                sweep.await;
            }),
        );
    }
    retained
}

/// How long a service manager that reads nothing can delay a start.
const READY_SEND_LIMIT: Duration = Duration::from_secs(1);

/// Post-signal shutdown: cancel the shared token, arm the force-exit
/// deadline, then reap plugin workers within four fifths of the window,
/// leaving the rest for the caller's own cleanup.
///
/// A worker that never terminates therefore cannot keep the daemon alive.
/// It is not free: a reap cut short can leave a worker group SIGTERMed
/// without the SIGKILL escalation, and a forced exit skips the
/// post-`axum::serve` cleanup entirely (acp detach, tunnel SIGTERM of
/// cloudflared, removal of serve.passphrase). The PID file is swept by
/// `daemon_pid`'s stale-PID check on the next start.
async fn run_shutdown_sequence<R, F>(
    shutdown: &CancellationToken,
    grace: Duration,
    reap: R,
    force_exit: F,
) where
    R: Future<Output = ()>,
    F: FnOnce() + Send + 'static,
{
    shutdown.cancel();
    // Build the timer here, not inside the task.
    let deadline = tokio::time::sleep(grace);
    tokio::spawn(async move {
        deadline.await;
        tracing::warn!(
            target: "shutdown",
            grace_secs = grace.as_secs(),
            "graceful shutdown exceeded grace window, forcing exit"
        );
        force_exit();
    });
    if tokio::time::timeout(grace * 4 / 5, reap).await.is_err() {
        tracing::warn!(
            target: "shutdown",
            "plugin worker reap did not finish in time, continuing shutdown"
        );
    }
}

/// The daemon's profile and every session, whose shared credential files may have login
/// helpers.
async fn login_helper_scopes(state: &AppState) -> Vec<super::sandbox_login::LoginScope> {
    use super::sandbox_login::LoginScope;
    let instances = state.instances.read().await;
    std::iter::once(LoginScope::profile(state.served_profile().clone()))
        .chain(instances.iter().flat_map(LoginScope::of_session))
        .collect()
}

/// Raise the soft `RLIMIT_NOFILE` so the server can sustain many WS
/// terminals at once. macOS's default soft cap of 256 is exhausted
/// quickly: each WS terminal consumes ~3 file descriptors (PTY master +
/// cloned reader + writer) plus tokio plumbing, so a handful of mobile
/// reconnect bursts leaves `openpty` and the child-spawn `dup` calls
/// failing with EMFILE.
///
/// Targets the smaller of 8192 and the hard limit. Setting soft = hard
/// directly is unreliable on macOS where the hard limit reports as
/// `RLIM_INFINITY` but the kernel caps allocation at
/// `kern.maxfilesperproc`; clamping to a known-good value avoids the
/// `setrlimit` rejection.
#[cfg(unix)]
pub(super) fn raise_fd_limit() {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};
    match getrlimit(Resource::RLIMIT_NOFILE) {
        Ok((soft, hard)) => {
            // `rlim_t` is u64 on Linux/macOS but i64 on the BSDs, so derive the
            // 8192 ceiling in the limits' own type rather than a hardcoded u64;
            // this keeps the arithmetic and the setrlimit call below portable.
            let target = hard.min(8192).max(soft);
            if target > soft {
                if let Err(e) = setrlimit(Resource::RLIMIT_NOFILE, target, hard) {
                    tracing::warn!(target: "http.middleware", "Failed to raise RLIMIT_NOFILE to {}: {}", target, e);
                } else {
                    info!(
                        "Raised RLIMIT_NOFILE soft limit from {} to {}",
                        soft, target
                    );
                }
            }
        }
        Err(e) => tracing::warn!(target: "http.middleware", "Failed to read RLIMIT_NOFILE: {}", e),
    }
}

#[cfg(not(unix))]
pub(super) fn raise_fd_limit() {}

pub(crate) struct ServerConfig<'a> {
    pub profile: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub core_only: bool,
    pub read_acquisition: bool,
    /// Auth mode the operator asked for. Carried whole rather than
    /// flattened to a "no token" bool so `start_server` can tell
    /// `--auth=passphrase` (token off, passphrase wall on) apart from
    /// `--auth=none` (no gate) and refuse to bind when the requested
    /// mode's gate is missing. See #3843.
    pub auth_mode: AuthMode,
    pub host_token: Option<String>,
    pub read_only: bool,
    pub remote: bool,
    pub tunnel_name: Option<&'a str>,
    pub tunnel_url: Option<&'a str>,
    pub no_tailscale: bool,
    /// The public HTTPS port a Tailscale Funnel listens on.
    pub funnel_port: u16,
    /// Serve through a private `tailscale serve` route instead of a public tunnel.
    pub tailnet: bool,
    pub is_daemon: bool,
    pub passphrase: Option<&'a str>,
    /// True when the server sits behind an external reverse proxy
    /// that terminates TLS. Forces cookies to `; Secure` and trusts
    /// `X-Forwarded-For` / `cf-connecting-ip` from loopback peers,
    /// same surface as `remote`, without spawning a tunnel.
    pub behind_proxy: bool,
    /// Per-bind opt-out of the 426 plaintext-remote gate.
    pub allow_plaintext_remote: bool,
    pub open_browser: bool,
    /// Operator-supplied `--allowed-host` entries, merged with the derived
    /// loopback/bind/tunnel set by `resolve_access_policy`. See #2735.
    pub extra_allowed_hosts: Vec<String>,
    /// Operator-supplied `--allowed-origin` entries (normalized to the browser
    /// `Origin` form), for reverse proxies on nonstandard ports. See #2735.
    pub extra_allowed_origins: Vec<String>,
    /// Plugin sources from the startup CityHall bundle, provisioned as a tracked plugin job
    /// after readiness so a slow first install does not block startup.
    pub cityhall_plugins: Vec<crate::session::cityhall_bundle::BundlePlugin>,
}

/// Resolve the coarse auth-mode label the same way `/api/about` reports it, so
/// the value is derived once from a single place. Token auth wins over a
/// passphrase second factor when both are configured.
pub(crate) async fn resolve_auth_mode(
    token_manager: &TokenManager,
    login_manager: &login::LoginManager,
) -> &'static str {
    if !token_manager.is_no_auth().await {
        "token"
    } else if login_manager.is_enabled() {
        "passphrase"
    } else {
        "none"
    }
}

/// Refuse to bind when the requested [`AuthMode`] has no live gate.
///
/// Each mode names one thing that must exist: `token` a URL token,
/// `passphrase` the login wall. Exposure policy has already validated `none`.
/// An unwired requested gate fails startup rather than opening a port. See #3843.
fn check_auth_gate(
    auth_mode: AuthMode,
    token_gate: bool,
    passphrase_wall: bool,
) -> anyhow::Result<()> {
    let installed = match auth_mode {
        AuthMode::Token => token_gate,
        AuthMode::Passphrase => passphrase_wall,
        AuthMode::None => true,
    };
    if installed {
        return Ok(());
    }
    anyhow::bail!(
        "--auth={} was requested but its gate did not come up; refusing to serve \
         unauthenticated. Use --auth=none if an unauthenticated port is intended.",
        auth_mode.as_str()
    )
}

/// A daemon started without a passphrase must not inherit a dead predecessor's.
async fn sync_passphrase_file(path: &std::path::Path, passphrase: Option<&str>) {
    match passphrase {
        Some(pp) => write_secret_file(path, pp).await,
        None => remove_passphrase_file(path).await,
    }
}

/// Absent is the normal case for a daemon that ran without a passphrase.
async fn remove_passphrase_file(path: &std::path::Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            target: "auth.passphrase",
            %error,
            "could not remove serve.passphrase"
        ),
    }
}

/// systemd `Type=notify` readiness. No-op unless `NOTIFY_SOCKET` is set.
#[cfg(unix)]
fn try_notify_ready() -> std::io::Result<()> {
    crate::process::systemd::notify::try_send(b"READY=1\nSTATUS=listening on daemon ready\n")
}

#[cfg(not(unix))]
fn try_notify_ready() -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
async fn notify_stopping() {
    let _ = crate::process::systemd::notify::send(b"STOPPING=1\n").await;
}

#[cfg(not(unix))]
async fn notify_stopping() {}

/// Bounds a remote start from the moment the Daemon starts, so a Tunnel that never comes up
/// stops on its own even when nothing is waiting on it. Longer than one 60 s Tailscale step,
/// so first-time HTTPS cert provisioning still fits.
pub(crate) const TUNNEL_STARTUP_DEADLINE: Duration = Duration::from_secs(90);

async fn within_tunnel_deadline<T>(
    deadline: tokio::time::Instant,
    start: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout_at(deadline, start)
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "The HTTPS tunnel did not come up within {}s, so the daemon stopped.\n\n\
                 Most likely cause: Tailscale Funnel needs HTTPS certs or ACL approval, or \
                 cloudflared is rate-limited or offline. Re-run with AGENT_OF_EMPIRES_DEBUG=1 \
                 and check debug.log for details.",
                TUNNEL_STARTUP_DEADLINE.as_secs()
            ))
        })
}

/// Drops `start` on a signal so its guards run their cleanup.
async fn until_terminated<T>(
    terminated: &CancellationToken,
    start: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        biased;
        _ = terminated.cancelled() => anyhow::bail!("Stopped by a signal before startup finished"),
        result = start => result,
    }
}

/// The first SIGINT, SIGTERM or SIGHUP cancels `token`.
#[derive(Clone, Default)]
pub(crate) struct Termination {
    pub(crate) token: CancellationToken,
    handoff: Arc<std::sync::Mutex<()>>,
}

impl Termination {
    /// Held by whichever of the signal and the readiness handoff comes first.
    fn order(&self) -> std::sync::MutexGuard<'_, ()> {
        self.handoff
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn signal(&self) {
        let _ordered = self.order();
        self.token.cancel();
    }
}

/// Registered up front so a signal during startup stops it, rather than killing the process with
/// no `Drop` run and a status that makes a service manager start it again.
pub(crate) fn watch_termination_signals() -> Termination {
    let termination = Termination::default();
    let cancel = termination.clone();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let register = |kind: SignalKind, name: &str| {
            signal(kind)
                .inspect_err(|error| {
                    tracing::warn!(target: "serve.shutdown", signal = name, %error, "could not register signal handler");
                })
                .ok()
        };
        let mut sigint = register(SignalKind::interrupt(), "SIGINT");
        let mut sigterm = register(SignalKind::terminate(), "SIGTERM");
        let mut sighup = register(SignalKind::hangup(), "SIGHUP");
        tokio::spawn(async move {
            tokio::select! {
                _ = async { match sigint { Some(ref mut s) => { s.recv().await; } None => std::future::pending().await } } => {
                    tracing::info!(target: "serve.shutdown", signal = "SIGINT", "received signal, shutting down");
                }
                _ = async { match sigterm { Some(ref mut s) => { s.recv().await; } None => std::future::pending().await } } => {
                    tracing::info!(target: "serve.shutdown", signal = "SIGTERM", "received signal, shutting down");
                }
                _ = async { match sighup { Some(ref mut s) => { s.recv().await; } None => std::future::pending().await } } => {
                    tracing::info!(target: "serve.shutdown", signal = "SIGHUP", "received signal, shutting down");
                }
            }
            cancel.signal();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        tracing::info!(target: "serve.shutdown", "received ctrl-c, shutting down");
        cancel.signal();
    });
    termination
}

type RecoveryInputs = (
    crate::session::recovery::RecoveryLock,
    Vec<crate::session::Instance>,
);

/// Repairs the stored sessions that serving depends on. `None` once a signal ends the start.
async fn prepare_sessions(
    state: &Arc<AppState>,
) -> Option<(Option<Vec<(String, String)>>, Option<RecoveryInputs>)> {
    let next = || {
        crate::daemon::lifecycle::startup_row();
        (!state.shutdown.is_cancelled()).then_some(())
    };
    next()?;
    // Seed structured sessions' status before workers start; quiet sessions
    // without a usable checkpoint finish in the background, then the connect
    // seeds warm, so the boot fold of a session is not repeated.
    let boot_seed = seed_acp_statuses(state.clone()).await;
    next()?;
    crate::task_util::spawn_supervised(
        "acp.warm_connect_seeds",
        crate::task_util::PanicPolicy::Log,
        {
            let state = state.clone();
            async move {
                let _ = boot_seed.await;
                super::acp_ws::warm_connect_seeds(state).await;
            }
        },
    );
    let mut pending_tool_retirements = super::pane::initial_tool_retirement_inventory(state).await;
    let mut failed_repairs = std::collections::HashSet::new();
    if !state.read_only {
        if pending_tool_retirements.is_some() {
            crate::server::api::sessions::recover_pending_purges(state).await;
            next()?;
            super::attach_project::recover_pending_moves(state).await;
            next()?;
            failed_repairs = crate::server::api::reconcile_worktree_paths(state).await;
            next()?;
            crate::server::api::recover_pending_terminal_handoffs(
                state,
                crate::server::api::HandoffRecovery::Startup,
            )
            .await;
            next()?;
            pending_tool_retirements = super::pane::initial_tool_retirement_inventory(state).await;
        }
        super::startup_recovery::publish_startup_identity(state).await;
    }
    next()?;
    // Mark recovery before status polling can observe missing recovering panes.
    let recovery_inputs = daemon_startup_recovery_mark(state.clone(), &failed_repairs).await;
    next()?;
    Some((pending_tool_retirements, recovery_inputs))
}

/// Retain lifecycle ownership until runtime publication, then release it before
/// processing configuration mutations that need the same transaction.
pub(crate) async fn start_server(
    config: ServerConfig<'_>,
    transaction: crate::daemon::lifecycle::Transaction,
    progress: crate::daemon::lifecycle::StartupProgress,
    termination: Termination,
) -> anyhow::Result<()> {
    // A start that ends early keeps the lock until the process exits, so that a waiting Client does
    // not take the stopping Daemon for a running one.
    let transaction = std::mem::ManuallyDrop::new(transaction);
    let terminated = termination.token.clone();
    let tunnel_handle = Arc::new(tokio::sync::Mutex::new(None));
    let serving = CancellationToken::new();
    let started_plugin_host = Arc::new(std::sync::OnceLock::new());
    let forced_exit = tokio::spawn(force_startup_exit(
        terminated.clone(),
        serving.clone(),
        Arc::downgrade(&tunnel_handle),
        started_plugin_host.clone(),
    ));
    progress.step();
    let tunnel_deadline = tokio::time::Instant::now() + TUNNEL_STARTUP_DEADLINE;
    let ServerConfig {
        profile,
        host,
        port,
        core_only,
        read_acquisition,
        auth_mode,
        host_token,
        read_only,
        remote,
        tunnel_name,
        tunnel_url,
        no_tailscale,
        funnel_port,
        tailnet,
        is_daemon,
        passphrase,
        behind_proxy,
        allow_plaintext_remote,
        open_browser,
        extra_allowed_hosts,
        extra_allowed_origins,
        cityhall_plugins,
    } = config;

    // Before anything can create a session scope.
    crate::process::systemd::mark_daemon();
    raise_fd_limit();

    if !read_only {
        if let Err(error) = crate::plugin::install::recover_stale_publication() {
            tracing::warn!(target: "plugin.install", %error, "plugin publication recovery is fenced");
        }
    }

    // Single live `FileWatchService` per daemon. The token is the one
    // `state.shutdown.cancel()` fires, created here so the dispatcher can
    // watch it before `SessionService` exists.
    // A termination signal cancels it too, so a startup loop needs only this token.
    let shutdown = terminated.child_token();
    let file_watch = FileWatchService::new_with_shutdown(shutdown.clone()).unwrap_or_else(|e| {
        tracing::warn!(
            target: "server.file_watch",
            error = %e,
            "FileWatchService::new failed; falling back to noop"
        );
        FileWatchService::noop()
    });

    let ownership_repair = if !read_only && std::env::var_os("AOE_CITYHALL_MODE").is_none() {
        if crate::session::list_profiles().is_ok_and(|profiles| profiles.is_empty()) {
            let stale_default = read_acquisition && {
                let configured_default =
                    crate::session::config::Config::load_or_warn().default_profile;
                !configured_default.is_empty()
                    && (profile.is_empty() || profile == configured_default)
            };
            if !stale_default {
                crate::session::Storage::new(profile, file_watch.clone())?;
            }
        }
        super::startup_recovery::repair_startup_profile_ownership(&file_watch)
    } else {
        Ok(())
    };
    progress.step();
    let (loaded, metadata) = super::reload::load_profiles_for_reload(&file_watch);
    progress.step();
    let metadata = metadata.and_then(|metadata| {
        ownership_repair
            .map(|()| metadata)
            .map_err(|source| super::reload::ReloadFailure {
                health: crate::daemon::RuntimeHealth::Degraded {
                    code: crate::daemon::ReloadFailureCode::ProfileData,
                    profiles: Vec::new(),
                },
                source,
            })
    });
    let (canonical_metadata, canonical_health, canonical_diagnostics) = match metadata {
        Ok(metadata) => (metadata, crate::daemon::RuntimeHealth::Healthy, Vec::new()),
        Err(error) => {
            tracing::warn!(target: "server.runtime", %error, "native runtime unavailable; healthy CLI components remain readable");
            let diagnostics = error.owner_diagnostics();
            (
                super::reload::CanonicalMetadata::default(),
                error.health,
                diagnostics,
            )
        }
    };

    if matches!(auth_mode, AuthMode::None) && !core_only {
        eprintln!(
            "WARNING: Running without authentication. \
         Anyone with network access to this port can control your agent sessions."
        );
    }

    let test_lifetime = test_token_lifetime_override();
    let token_lifetime = test_lifetime.unwrap_or_else(|| dashboard_token_lifetime(remote, tailnet));
    let token_grace = test_token_grace_override().unwrap_or(DEFAULT_TOKEN_GRACE);
    let pinned = matches!(auth_mode, AuthMode::Token) && host_token.is_some();
    let token_manager = Arc::new(match (auth_mode, host_token) {
        (AuthMode::Token, Some(token)) => TokenManager::pinned(token, token_lifetime, token_grace),
        (AuthMode::Token, None) => TokenManager::with_grace(
            Some(load_or_generate_token().await?),
            token_lifetime,
            token_grace,
        ),
        (AuthMode::Passphrase | AuthMode::None, _) => {
            TokenManager::with_grace(None, token_lifetime, token_grace)
        }
    });
    let token_gate = !token_manager.is_no_auth().await;
    let url_token = token_manager.url_token().await;
    super::token::register_daemon_tokens(Arc::clone(&token_manager));
    let config = crate::session::config::profile_config::resolve_config_or_warn(profile);
    // Feed the unread-feature gate from this daemon's resolved config.
    crate::session::set_unread_enabled(config.session.unread_indicator);

    // Login sessions persist across daemon restarts by default so signed-in devices are not
    // re-prompted for the passphrase on every bounce.
    let login_manager = Arc::new(if config.auth.persist_sessions {
        match crate::session::get_app_dir() {
            Ok(app_dir) => login::LoginManager::with_persistence(passphrase, &app_dir),
            Err(e) => {
                tracing::warn!(
                    target: "auth.passphrase",
                    error = %e,
                    "auth.persist_sessions is on but the app dir is unavailable; \
                     login sessions will be in-memory only and will not survive a restart"
                );
                login::LoginManager::new(passphrase)
            }
        }
    } else {
        login::LoginManager::new(passphrase)
    });
    let passkey_manager = Arc::new(match crate::session::get_app_dir() {
        Ok(app_dir) => super::passkeys::PasskeyManager::with_persistence(&app_dir, passphrase),
        Err(_) => super::passkeys::PasskeyManager::in_memory(),
    });
    let rate_limiter = Arc::new(RateLimiter::new());

    // Fail closed before anything binds.
    check_auth_gate(auth_mode, token_gate, login_manager.is_enabled())?;

    if matches!(auth_mode, AuthMode::Passphrase) {
        eprintln!(
            "Passphrase authentication: no URL token is issued. Callers reaching \
         this port sign in with the passphrase."
        );
    }

    if login_manager.is_enabled() {
        info!("Passphrase login enabled (second-factor authentication)");
    }

    // Persist the plaintext passphrase so the TUI can display it on reopen, including after
    // a TUI restart or when the daemon was started from the CLI.
    if let Ok(app_dir) = crate::session::get_app_dir() {
        sync_passphrase_file(&app_dir.join("serve.passphrase"), passphrase).await;
    }

    // Push notifications.
    let push_enabled = config.web.notifications_enabled;
    let push_state = if push_enabled {
        match crate::session::get_app_dir() {
            Ok(dir) => match PushState::init(&dir) {
                Ok(mut s) => {
                    s.expo.shutdown = shutdown.clone();
                    Some(Arc::new(s))
                }
                Err(e) => {
                    tracing::warn!(target: "http.middleware",
                        "Push notifications disabled: failed to init VAPID/state: {}",
                        e
                    );
                    None
                }
            },
            Err(e) => {
                tracing::warn!(target: "http.middleware", "Push notifications disabled: app_dir unavailable: {}", e);
                None
            }
        }
    } else {
        info!("Push notifications disabled by web.notifications_enabled=false");
        None
    };

    let plugin_endpoints =
        mcp_endpoints_wanted(config.mcp.enabled, crate::plugin::registry().all());
    let crate::server::session_credential::McpSecrets {
        session: mcp_session_secret,
        oauth_proxy: mcp_oauth_proxy_secret,
    } = crate::server::session_credential::McpSecrets::load(
        crate::session::get_app_dir(),
        plugin_endpoints,
    );

    let acp_events_tx = broadcast::channel(ACP_CHANNEL_CAPACITY).0;
    let acp_event_store = {
        let app_dir = crate::session::get_app_dir().context("acp event store: resolve app dir")?;
        let db_path = app_dir.join("acp_events.db");
        Arc::new(
            crate::acp::event_store::EventStore::open(
                &db_path,
                config.acp.replay_events as usize,
                Default::default(),
            )
            .context("acp event store: open")?,
        )
    };
    let acp_control_cache = Arc::clone(acp_event_store.control_cache());
    let acp_supervisor = {
        // Approval pushes are dispatched from `acp_event_listener`, which subscribes to the
        // broadcast that ChannelSink::publish feeds and has `Arc<AppState>` in scope
        // without a closure dance through the supervisor.
        let sink = std::sync::Arc::new(crate::acp::supervisor::ChannelSink::new(
            acp_events_tx.clone(),
            acp_event_store.clone(),
        ));
        let supervisor = std::sync::Arc::new(
            crate::acp::supervisor::Supervisor::with_capacity(
                sink,
                config.acp.max_concurrent_workers,
            )
            .with_native_admission(),
        );
        supervisor.hydrate_seqs(acp_event_store.all_session_seqs()?);
        supervisor
    };
    let cityhall_mode = std::env::var_os("AOE_CITYHALL_MODE").is_some();
    let status_tx = broadcast::channel(STATUS_CHANNEL_CAPACITY).0;
    // The Tier 1 plugin worker host.
    let instances = Arc::new(RwLock::new(loaded.instances));
    let instance_locks = Arc::new(RwLock::new(std::collections::HashMap::new()));
    let idempotency_locks = Arc::new(RwLock::new(std::collections::HashMap::new()));
    let telemetry_session_creates = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mutation_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let session_service = Arc::new(session_service::SessionService::new(
        Arc::clone(&instances),
        Arc::clone(&instance_locks),
        Arc::clone(&file_watch),
        Arc::clone(&telemetry_session_creates),
        Arc::clone(&mutation_epoch),
        session_service::AcpDeps {
            supervisor: acp_supervisor.clone(),
            event_store: acp_event_store.clone(),
            control_cache: acp_control_cache.clone(),
        },
        shutdown,
    ));
    // Before any producer of a hold (plugin workers, the reconcilers) can run.
    let login_notices = session_service.sandbox_login.subscribe();

    // the daemon serves fine without plugin workers.
    // The host API includes mutating session.meta.set/cas, so a read-only
    // daemon must not run plugin workers at all: gate the host on !read_only.
    let plugin_host = if read_only {
        tracing::info!(target: "plugin.host", "plugin host disabled in read-only serve mode");
        None
    } else {
        match crate::session::get_app_dir() {
            Ok(app_dir) => {
                // Session RPCs need the automation-policy ledger and the message key
                // store; if either cannot open, workers still run but session RPCs
                // answer service_unavailable (fail closed on limits, not open).
                let plugin_db = app_dir.join("plugin_events.db");
                let session_rpc: Option<Arc<dyn crate::plugin::session_rpc::SessionRpc>> =
                    match crate::plugin::automation_policy::AutomationPolicy::open(&plugin_db)
                        .context("automation policy store")
                        .and_then(|policy| {
                            Ok((
                                policy,
                                crate::plugin::message_keys::MessageKeys::open(&plugin_db)
                                    .context("message key store")?,
                            ))
                        }) {
                        Ok((policy, message_keys)) => Some(Arc::new(
                            crate::server::plugin_session_api::SessionRpcDeps {
                                session_service: Arc::clone(&session_service),
                                policy: Arc::new(policy),
                                message_keys,
                                profile: profile.to_string(),
                                cityhall_mode,
                                acp_events_tx: acp_events_tx.clone(),
                            },
                        )),
                        Err(e) => {
                            tracing::warn!(
                                target: "plugin.host",
                                "plugin session RPCs disabled: {e:#}"
                            );
                            None
                        }
                    };
                match crate::plugin::host::PluginHost::new(
                    &app_dir,
                    profile,
                    session_rpc,
                    session_service.work.clone(),
                ) {
                    Ok(host) => Some(host),
                    Err(e) => {
                        tracing::warn!(target: "plugin.host", "plugin host disabled: {e:#}");
                        None
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "plugin.host", "plugin host disabled: {e:#}");
                None
            }
        }
    };

    install_mcp_rewriter(plugin_host.clone());
    progress.step();

    // Telemetry (opt-in, no-op otherwise).
    crate::telemetry::spawn_process_start(crate::telemetry::Surface::Serve);

    // Resolve the coarse auth mode once at launch; `/api/about` and the
    // telemetry snapshot both read this single value.
    let auth_mode = resolve_auth_mode(&token_manager, &login_manager).await;

    let listener = if core_only {
        None
    } else {
        Some(tokio::net::TcpListener::bind((host, port)).await?)
    };
    let local_port = listener
        .as_ref()
        .map(|listener| listener.local_addr().map(|addr| addr.port()))
        .transpose()?
        .unwrap_or(0);
    let socket_path = crate::daemon::host_transport::local_socket_path()?;
    let (unix_listener, _socket_lease) = super::peer::bind_private(&socket_path).await?;

    let mut remote_serve_url: Option<Arc<RemoteServeUrl>> = None;
    if remote || tailnet {
        let mut started_tunnel = tunnel_handle.lock().await;
        // Choosing and starting the tunnel is the part that can hang, so it shares one deadline.
        let handle = until_terminated(&terminated, within_tunnel_deadline(tunnel_deadline, async {
            if tailnet {
                info!("Serving privately inside the tailnet with `tailscale serve`");
                return tunnel::TunnelHandle::spawn_tailnet(local_port).await;
            }
            let tailscale_ok = if tunnel::skips_tailscale(no_tailscale, tunnel_name, tunnel_url) {
                tracing::debug!(target: "http.middleware", "tunnel: --no-tailscale or a named tunnel, skipping Tailscale auto-detection");
                false
            } else {
                let probe = tunnel::tailscale_probe().await;
                tracing::debug!(target: "http.middleware",
                    ?probe,
                    "tunnel: choosing transport"
                );
                probe.use_funnel()?
            };
            anyhow::Ok(if let (Some(name), Some(url)) = (tunnel_name, tunnel_url) {
                tunnel::TunnelHandle::spawn_named(name, url, local_port).await?
            } else if tailscale_ok {
                info!("Tailscale detected; using Tailscale Funnel for stable HTTPS origin");
                // Do NOT fall back to Cloudflare on Tailscale failure.
                tunnel::TunnelHandle::spawn_tailscale(local_port, funnel_port)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Tailscale Funnel setup failed: {e}\n\n\
                             aoe detected a logged-in Tailscale on this host and did not \
                             fall back to Cloudflare, because doing so silently would \
                             give you a rotating URL that breaks installed PWAs (the \
                             reason Tailscale is the preferred transport).\n\n\
                             Ways to move forward:\n  \
                             - Fix the Tailscale issue above and re-run `aoe serve --remote`.\n  \
                             - Re-run with `aoe serve --remote --no-tailscale` to use \
                             Cloudflare intentionally (quick-tunnel URL rotates on restart).\n  \
                             - Re-run with `--tunnel-name <name> --tunnel-url <host>` \
                             to use a named Cloudflare tunnel."
                        )
                    })?
            } else {
                tunnel::TunnelHandle::spawn_quick(local_port).await?
            })
        }))
        .await?;

        let url = handle.url.clone();
        let mode_label = handle.mode_label();
        let stable_origin = handle.is_stable_origin();
        let funnel_reach = handle.funnel_reach();
        handle.spawn_health_monitor();
        // Give the exit watcher custody before publishing the route.
        *started_tunnel = Some(handle);
        drop(started_tunnel);
        if !is_daemon {
            eprintln!(
                "Remote access via {} (URL is {}).",
                match mode_label {
                    "tailscale" => "Tailscale Funnel",
                    "tailnet" => "Tailscale Serve (tailnet only)",
                    "tunnel" => "Cloudflare tunnel",
                    other => other,
                },
                if stable_origin {
                    "stable across restarts"
                } else {
                    "temporary; rotates on restart"
                }
            );
            if let Some(token) = url_token.as_deref() {
                tunnel::print_qr_code(&format!("{url}/?token={token}"));
            } else {
                tunnel::print_qr_code(&url);
            }
            if !stable_origin {
                eprintln!(
                    "\nNote: this Cloudflare quick tunnel URL changes on every restart.\n\
                 Installed PWAs (home-screen apps) break when the URL changes.\n\
                 For a stable installable dashboard, install Tailscale and run\n\
                 `tailscale up` on this host before `aoe serve --remote`, or use\n\
                 a named Cloudflare tunnel via --tunnel-name/--tunnel-url.\n"
                );
            }
        }

        if let Ok(app_dir) = crate::session::get_app_dir() {
            // Written before the first publish so `--status` words its notice for this mode.
            // serve.mode lets the TUI reattach to a running daemon and render the right
            // transport label.
            let mode = format!("{}\n", mode_label);
            if let Err(e) = tokio::fs::write(app_dir.join("serve.mode"), mode).await {
                tracing::debug!(target: "http.middleware", "Failed to write serve.mode: {e}");
            }
        }

        // Keep the public tunnel URL first for backwards-compatible consumers,
        // plus a loopback alternate so same-host clients do not round-trip
        // through the tunnel and hit the passphrase wall.
        let serve_url = Arc::new(RemoteServeUrl::new(
            url.clone(),
            local_port,
            funnel_reach,
            if mode_label == "tailnet" {
                FunnelReach::Tailnet
            } else {
                FunnelReach::Ours
            },
        ));
        serve_url.publish(&token_manager).await;
        remote_serve_url = Some(serve_url);
    } else if core_only {
        println!("aoe core daemon listening on {}", socket_path.display());
        let app_dir = crate::session::get_app_dir()?;
        tokio::fs::write(app_dir.join("serve.mode"), "core\n").await?;
        match tokio::fs::remove_file(app_dir.join("serve.url")).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        let make_url = |h: &str| dashboard_url(h, local_port, url_token.as_deref());

        // Collect labeled URLs in preference order (Tailscale > LAN > localhost).
        // When bound to 0.0.0.0 we're reachable on all three; on a specific
        // host we just surface that one.
        let labeled_urls: Vec<(IpKind, String)> = if host == "0.0.0.0" {
            local_published_hosts()
                .into_iter()
                .map(|(kind, host)| (kind, make_url(&host)))
                .collect()
        } else {
            vec![(classify_host(host), make_url(host))]
        };

        // The daemon child's stdout is the log file, which must never hold the token.
        if !is_daemon {
            // A build without the dashboard bundle still serves the API, so the
            // banner must not promise a page that is not there.
            if cfg!(feature = "web") {
                println!("aoe web dashboard running at:");
            } else {
                println!("aoe daemon running at (API only, no dashboard bundle):");
            }
            for (_, u) in &labeled_urls {
                println!("  {}", u);
            }
            if url_token.is_some() && cfg!(feature = "web") {
                println!();
                if allow_plaintext_remote {
                    println!(
                        "Open any URL above in a browser. Share it to access from other devices on your network."
                    );
                } else {
                    println!(
                        "Open the localhost URL in a browser. Other devices are refused until you front aoe with HTTPS, or pass --dangerously-allow-plaintext-remote."
                    );
                }
            }
        }

        let gates = OpenGates {
            requested: open_browser,
            is_daemon,
            has_dashboard: cfg!(feature = "web"),
        };
        if let Some(url) = browser_url(gates, allow_plaintext_remote, &labeled_urls) {
            // A text browser from `BROWSER` blocks until it exits, and its request
            // waits on the serve loop started below.
            let url = url.to_owned();
            std::thread::spawn(move || {
                if let Err(e) = crate::util::open_url::open_url(&url) {
                    tracing::info!(target: "http.middleware", "browser open skipped: {e}");
                }
            });
        }

        // serve.url: primary URL on line 1 (unlabeled, backward-compatible with any `head
        // -1 serve.url` consumer).
        if let Ok(app_dir) = crate::session::get_app_dir() {
            let mut contents = String::new();
            if let Some((_, primary)) = labeled_urls.first() {
                contents.push_str(primary);
                contents.push('\n');
            }
            for (kind, url) in labeled_urls.iter().skip(1) {
                contents.push_str(kind.label());
                contents.push('\t');
                contents.push_str(url);
                contents.push('\n');
            }
            write_secret_file(&app_dir.join("serve.url"), &contents).await;
            if let Err(e) = tokio::fs::write(app_dir.join("serve.mode"), "local\n").await {
                tracing::debug!(target: "http.middleware", "Failed to write serve.mode: {e}");
            }
        }
    }

    // Coarse exposure label for telemetry, read straight from the resolved transport so it
    // cannot drift from what was actually spawned.
    let started_tunnel = tunnel_handle.lock().await;
    let serve_mode: &'static str = started_tunnel
        .as_ref()
        .map(|h| h.mode_label())
        .unwrap_or("local");

    // DNS-rebinding gate.
    let tunnel_host: Option<String> = started_tunnel
        .as_ref()
        .and_then(|h| authority_from_url(&h.url));
    let trust_cf_header = started_tunnel
        .as_ref()
        .is_some_and(tunnel::TunnelHandle::sets_cf_connecting_ip);
    let tunnel_url = started_tunnel.as_ref().map(|handle| handle.url.clone());
    drop(started_tunnel);
    let (allowed_hosts, allowed_origins) = resolve_access_policy(
        host,
        local_port,
        &extra_allowed_hosts,
        &extra_allowed_origins,
        tunnel_host.as_deref(),
    );
    tracing::info!(
        target: "http.access",
        ?allowed_hosts,
        ?allowed_origins,
        "resolved DNS-rebinding allowlist"
    );
    if allow_plaintext_remote {
        tracing::warn!(
            target: "http.access",
            "DANGEROUS: plaintext HTTP from non-loopback peers is allowed by \
             --dangerously-allow-plaintext-remote"
        );
    } else {
        tracing::info!(
            target: "http.access",
            "plaintext HTTP from non-loopback peers is rejected with 426"
        );
    }
    // A core-only daemon has no TCP listener, so no endpoint plugin entries could point at.
    // CityHall denies plugin endpoints, so sessions get no entries for them.
    let plugin_listener = listener.as_ref().filter(|_| !cityhall_mode);
    let plugin_socket =
        bind_plugin_socket(mcp_oauth_proxy_secret.is_some() && plugin_listener.is_some());
    if let Some(listener) = plugin_listener {
        record_daemon_endpoint(
            listener.local_addr()?,
            &allowed_hosts,
            allow_plaintext_remote,
            plugin_socket_probe(plugin_socket.is_some()),
            mcp_oauth_proxy_secret.clone(),
            EndpointServes {
                mcp: config.mcp.enabled,
                plugin_endpoints: mcp_session_secret.is_some(),
                oauth_local_only: login_manager.is_enabled(),
            },
        );
    }

    let runtime_namespace = socket_path
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::to_str)
        .context("daemon namespace is not UTF-8")?
        .to_owned();
    let runtime_tmux_socket = tokio::task::spawn_blocking(crate::tmux::native_socket_locator)
        .await?
        .and_then(|path| path.to_str().map(str::to_owned));
    let shutdown = session_service.work.shutdown.clone();
    let mcp_auth = Arc::new(super::mcp_auth::LoginManager::new(
        &crate::session::get_app_dir()?,
        plugin_host
            .clone()
            .map(|host| host as Arc<dyn super::mcp_auth::LoginNotifier>),
    )?);
    let state = Arc::new(AppState {
        profile: if profile.is_empty() {
            canonical_metadata.default_profile.clone()
        } else {
            profile.to_owned()
        }
        .into(),
        core_only,
        read_only,
        cityhall_mode,
        instances,
        profile_namespace: Arc::new(RwLock::new(())),
        profile_retirements: Default::default(),
        aliased_worker_stores: Default::default(),
        publication: Arc::new(RwLock::new(())),
        reload_lane: tokio::sync::Mutex::new(()),
        sidebar_view_lane: Arc::new(tokio::sync::Mutex::new(())),
        web_plugin_sort: std::sync::Mutex::new(None),
        replaced_binary: Default::default(),
        canonical_metadata: RwLock::new(canonical_metadata),
        canonical_health: RwLock::new(canonical_health),
        canonical_diagnostics: std::sync::RwLock::new(canonical_diagnostics),
        runtime: super::runtime::NativeRuntime::new(
            runtime_namespace,
            runtime_tmux_socket,
            session_service.work.clone(),
        ),
        runtime_read_cache: std::sync::RwLock::new(loaded.cache),
        session_service,
        token_manager: Arc::clone(&token_manager),
        login_manager: Arc::clone(&login_manager),
        mcp_session_secret,
        mcp_oauth_proxy_secret,
        passkey_manager,
        rate_limiter: Arc::clone(&rate_limiter),
        behind_tunnel: remote || tailnet || behind_proxy,
        trust_cf_header,
        allow_plaintext_remote,
        auth_mode,
        serve_mode,
        allowed_hosts,
        allowed_origins,
        instance_locks,
        idempotency_locks,
        access_requests: Default::default(),
        plugin_prompts: Default::default(),
        create_progress: Default::default(),
        pane_approvals: match crate::session::get_app_dir() {
            Ok(dir) => super::api::PaneApprovals::with_store(dir.join("pane_approvals.json")),
            Err(_) => Default::default(),
        },
        list_sessions_resolver_misses: std::sync::atomic::AtomicUsize::new(0),
        session_cfg_store: Default::default(),
        smart_rename_inflight: std::sync::Mutex::new(std::collections::HashSet::new()),
        smart_rename_attempted: std::sync::Mutex::new(std::collections::HashSet::new()),
        smart_rename_semaphore: tokio::sync::Semaphore::new(
            crate::session::smart_rename::MAX_CONCURRENT,
        ),
        summary_inflight: std::sync::Mutex::new(std::collections::HashSet::new()),
        retry_starting: std::sync::Mutex::new(std::collections::HashMap::new()),
        boot_seeds: std::sync::Mutex::new(std::collections::HashMap::new()),
        summary_semaphore: tokio::sync::Semaphore::new(
            crate::session::conversation_summary::MAX_CONCURRENT,
        ),
        runtime_read_semaphore: Arc::new(tokio::sync::Semaphore::new(
            crate::server::runtime_ws::RUNTIME_READ_CONCURRENCY,
        )),
        recently_restarted: crate::session::recovery::new_recently_restarted(),
        mutation_epoch: Arc::clone(&mutation_epoch),
        recovery_pending: crate::session::recovery::new_recovery_pending(),
        metrics_sampler: tokio::sync::Mutex::new(Default::default()),
        cleanup_defaults_cache: RwLock::new(CleanupDefaultsCache {
            // Seed with an already-stale timestamp so the first request
            // forces a fresh resolve instead of handing out an empty map.
            refreshed_at: std::time::Instant::now() - CLEANUP_DEFAULTS_TTL,
            entries: std::collections::HashMap::new(),
        }),
        remote_owner_cache: RwLock::new(std::collections::HashMap::new()),
        changed_files_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
        status_tx,
        lifecycle: crate::server::lifecycle_feed::LifecycleFeed::new(),
        acp_events_tx: acp_events_tx.clone(),
        acp_event_store: acp_event_store.clone(),
        acp_control_cache: acp_control_cache.clone(),
        acp_supervisor: acp_supervisor.clone(),
        plugin_host: plugin_host.clone(),
        mcp_auth,
        mcp_callback_base: mcp_callback_base(
            tunnel_url.as_deref(),
            &extra_allowed_origins,
            &extra_allowed_hosts,
            host,
            listener.as_ref().map(|_| local_port),
            behind_proxy,
        ),
        remote_serve_url: remote_serve_url.clone(),
        plugin_jobs: Arc::new(api::plugins::PluginJobRegistry::new()),
        push: push_state,
        push_login_gate: tokio::sync::Mutex::new(()),
        push_enabled,
        web_config: config.web.clone(),
        mcp_config: config.mcp.clone(),
        web_presence: std::sync::Mutex::new(std::collections::HashMap::new()),
        unused: Default::default(),
        sleep_inhibit_snapshot: std::sync::atomic::AtomicU8::new(0),
        telemetry_usage_seen: crate::telemetry::usage_signals::UsageSeenCounters::new(),
        telemetry_web_clients: FormFactorCounters::default(),
        telemetry_structured_clients: FormFactorCounters::default(),
        telemetry_session_creates,
        telemetry_structured: StructuredTelemetryCounters::default(),
        telemetry_last_reported: std::sync::Mutex::new(None),
        acp_worker_retirements: std::sync::Mutex::new(std::collections::HashSet::new()),
        shutdown,
        file_watch: Arc::clone(&file_watch),
        disk_changed: Arc::new(tokio::sync::Notify::new()),
        disk_watch_handles: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
    });
    state.session_service.bind_native_state(&state);
    if let Some(host) = &plugin_host {
        host.set_suggestions_rpc(Arc::new(api::SuggestionRpc::new(Arc::downgrade(&state))));
    }

    let app = build_router(state.clone());

    // Maintenance starts persisted ACP workers, including later CLI additions.

    let Some((pending_tool_retirements, recovery_inputs)) =
        progress.rows(prepare_sessions(&state)).await
    else {
        // No worker or listener runs yet; the tunnel and the passphrase are all there is to undo.
        if let Some(handle) = tunnel_handle.lock().await.take() {
            handle.shutdown().await;
        }
        if let Ok(app_dir) = crate::session::get_app_dir() {
            remove_passphrase_file(&app_dir.join("serve.passphrase")).await;
        }
        state.runtime.work.drain().await;
        tracing::info!(target: "serve.shutdown", "stopped by a signal before startup finished");
        return Ok(());
    };
    super::pane::seed_initial_observations(&state, pending_tool_retirements.as_deref()).await?;
    state.runtime.publish(&state).await?;
    {
        let runtime_state = state.clone();
        state
            .runtime
            .work
            .spawn("server.runtime_publisher", async move {
                super::runtime::publish_loop(runtime_state).await;
            });
    }

    progress.step();
    spawn_serve_snapshot_loop(state.clone()).await;
    let plugin_socket = serve_plugin_socket(&state, plugin_socket);

    // GC the recently_restarted suppression map periodically; the TTL check on read filters
    // but does not remove entries.
    {
        let gc_map = state.recently_restarted.clone();
        let shutdown = state.shutdown.clone();
        state
            .runtime
            .work
            .spawn("server.gc.recently_restarted", async move {
                let mut interval =
                    tokio::time::interval(crate::session::recovery::RECENTLY_RESTARTED_GC_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            crate::session::recovery::gc_recently_restarted(&gc_map);
                        }
                        _ = shutdown.cancelled() => break,
                    }
                }
            });
    }

    if !state.read_only {
        let work = &state.runtime.work;
        work.spawn("server.unused", super::unused::watch(state.clone()));
        work.spawn("server.dead_worker_logs", async {
            let removed =
                tokio::task::spawn_blocking(crate::process::worker_registry::remove_dead_logs)
                    .await
                    .unwrap_or_else(|error| Err(error.into()));
            match removed {
                Ok(0) => {}
                Ok(removed) => {
                    tracing::info!(target: "acp.registry", removed, "deleted logs of deleted sessions");
                }
                Err(error) => {
                    tracing::warn!(target: "acp.registry", "failed to delete logs of deleted sessions: {error:#}");
                }
            }
        });
    }

    if let Some((lock, candidates)) = recovery_inputs {
        // Background mark-refresher.
        {
            let pending = state.recovery_pending.clone();
            let recently = state.recently_restarted.clone();
            let shutdown = state.shutdown.clone();
            state
                .runtime
                .work
                .spawn("server.startup_recovery_refresher", async move {
                    let mut interval =
                        tokio::time::interval(crate::session::recovery::RECENTLY_RESTARTED_TTL / 2);
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    // First tick fires immediately; skip past it so we don't
                    // redundantly re-stamp the marks Phase A just wrote.
                    interval.tick().await;
                    loop {
                        tokio::select! {
                            _ = interval.tick() => {
                                if !crate::session::recovery::refresh_recovery_pending(
                                    &pending, &recently,
                                ) {
                                    break;
                                }
                            }
                            _ = shutdown.cancelled() => break,
                        }
                    }
                });
        }

        let cascade_state = state.clone();
        state
            .runtime
            .work
            .spawn("server.startup_recovery_cascade", async move {
                daemon_startup_recovery_cascade(cascade_state, lock, candidates).await;
            });
    }

    // Spawn background tasks
    let (sandbox_health_tx, sandbox_health_rx) =
        tokio::sync::watch::channel(Arc::new(std::collections::HashMap::new()));
    let poll_state = state.clone();
    state
        .runtime
        .work
        .spawn("server.status_poll_loop", async move {
            status_poll_loop(poll_state, sandbox_health_rx).await;
        });

    super::systemd_reconcile::spawn(state.clone());

    // Created before the maintenance loop, whose reconciler publishes statuses the listener applies.
    let acp_event_listener = acp_event_listener(state.clone());

    let maintenance_state = state.clone();
    state
        .runtime
        .work
        .spawn("server.maintenance_loop", async move {
            maintenance_loop(maintenance_state, sandbox_health_tx).await;
        });

    // Per-call-site counts of event-store reads, logged once a minute. Diagnostic only.
    let read_stats_shutdown = state.shutdown.clone();
    state
        .runtime
        .work
        .spawn("server.event_store_read_stats", async move {
            crate::acp::event_store::read_stats::report_every(
                std::time::Duration::from_secs(60),
                read_stats_shutdown,
            )
            .await;
        });

    // File-watch wire-up: register the initial per-profile subscriptions
    // BEFORE the server starts serving requests so cold-start writes do not
    // rely solely on the 2s polling fallback. Per-profile subscribe errors
    // are still logged and skipped; polling stays canonical when a watch
    // cannot be installed.
    progress.step();
    init_disk_watch_subscriptions(state.clone()).await;
    if let Ok(app_dir) = crate::session::get_app_dir() {
        let file_watch = state.file_watch.clone();
        let shutdown = state.shutdown.clone();
        state
            .runtime
            .work
            .spawn("server.log_filter_watcher", async move {
                tokio::select! {
                    _ = crate::logging::watch_runtime_filter(file_watch, app_dir) => {}
                    _ = shutdown.cancelled() => {}
                }
            });
    }
    {
        let consumer_state = state.clone();
        state
            .runtime
            .work
            .spawn("server.disk_watcher_consumer", async move {
                disk_watcher_consumer(consumer_state).await;
            });
    }

    // Acp broadcast listener.
    state
        .runtime
        .work
        .spawn("server.acp_event_listener", acp_event_listener);

    push::spawn_consumer(state.clone()).await;
    push::spawn_login_required_consumer(state.clone(), login_notices).await;
    super::plugin_push::spawn_consumer(state.clone());
    super::push_expo::spawn_receipts(state.clone());
    {
        let profile = state.served_profile().clone();
        let scopes = login_helper_scopes(&state).await;
        state
            .runtime
            .work
            .spawn("server.sandbox_login_sweep", async move {
                super::sandbox_login::log_login_status(profile).await;
                super::sandbox_login::sweep_stale_login_helpers(scopes).await;
            });
    }
    callback::spawn_consumer(state.clone()).await;
    super::sound_cues::spawn_host_player(state.clone());

    // Report this process's own session commits exactly; the disk consumer covers the rest.
    // Held for the server's lifetime, and only worth running when a plugin host consumes it.
    let _lifecycle_observer = state
        .plugin_host
        .as_ref()
        .map(|_| state.lifecycle.install_commit_observer());

    if let Some(host) = state.plugin_host.clone() {
        // Record the sessions on disk before a worker can list them, so a change made after
        // its list is reported against that baseline instead of being absorbed into it.
        let (feed, file_watch) = (state.lifecycle.clone(), state.file_watch.clone());
        let baseline = feed
            .establish_baseline(move || load_all_instances(&file_watch))
            .await;
        if !baseline {
            tracing::warn!(
                target: "server.lifecycle",
                "no lifecycle baseline could be read; workers start anyway and session.lifecycle.changed may miss changes made before the next disk reload"
            );
        }
        // Subscribe before any worker can register, or a transition published meanwhile has no
        // forwarder to carry it.
        plugin_status::spawn_forwarder(state.clone(), host);
        progress.step();
    }
    // Launch plugin workers for every active plugin that declares a runtime.
    // Non-blocking: each worker runs in its own supervised task. A daemon with
    // no community plugin workers (the common case) does nothing here.
    if let Some(host) = &state.plugin_host {
        let _ = started_plugin_host.set(host.clone());
        host.start(&crate::plugin::registry()).await;
        api::spawn_auto_start(&state);
    }

    // Opt-in clean-only plugin auto-update sweep (off by default).
    // Signal completion so bundle provisioning can wait out the sweep before taking the
    // plugin storage lock.
    let (auto_update_complete_tx, auto_update_complete_rx) = tokio::sync::oneshot::channel::<()>();
    let update_notifier = state
        .plugin_host
        .clone()
        .map(|h| h as std::sync::Arc<dyn crate::plugin::auto_update::UpdateNotifier>);
    state
        .runtime
        .work
        .spawn("server.plugin_auto_update", async move {
            let _ = crate::plugin::auto_update::run_if_enabled(
                &crate::session::Config::load_or_warn(),
                update_notifier,
            )
            .await;
            let _ = auto_update_complete_tx.send(());
        });

    rate_limiter.spawn_cleanup_task(state.shutdown.clone());
    login_manager.spawn_cleanup_task(state.shutdown.clone());

    if remote || tailnet {
        if let Some(serve_url) = remote_serve_url.clone() {
            state.runtime.work.spawn(
                "server.funnel_reach",
                serve_url.follow_funnel(state.token_manager.clone(), state.shutdown.clone()),
            );
        }
        if !pinned && dashboard_token_rotates(remote, tailnet) {
            state.runtime.work.spawn(
                "server.token_rotation",
                remote_rotation_loop(
                    state.token_manager.clone(),
                    state.shutdown.clone(),
                    remote_serve_url,
                ),
            );
        }
    } else if !pinned && test_lifetime.is_some() && token_gate {
        // Debug-build test path.
        token_manager.spawn_rotation_task();
    }

    let signal_tunnel = Arc::clone(&tunnel_handle);
    // Both listeners drain on the same cancellation signal and deadline.
    let shutdown_state = state.clone();
    let (handed_off, handoff) = tokio::sync::oneshot::channel::<()>();
    let shutdown_signal = async move {
        shutdown_state.shutdown.cancelled().await;
        // So that STOPPING does not overtake READY. The handoff ends at once after a signal.
        let _ = handoff.await;
        notify_stopping().await;
        let plugin_host = shutdown_state.plugin_host.clone();
        let sandbox_login = shutdown_state.session_service.sandbox_login.clone();
        run_shutdown_sequence(
            &shutdown_state.shutdown,
            SHUTDOWN_GRACE,
            async move {
                let reap_plugins = async {
                    if let Some(host) = plugin_host {
                        host.shutdown().await;
                    }
                };
                // The route is persistent, so remove it inside the grace window, before a
                // forced exit can skip the final cleanup.
                let remove_tailnet_route = async {
                    let mut slot = signal_tunnel.lock().await;
                    if slot.as_ref().is_some_and(tunnel::TunnelHandle::is_tailnet) {
                        if let Some(handle) = slot.take() {
                            handle.shutdown().await;
                        }
                    }
                };
                tokio::join!(reap_plugins, sandbox_login.shutdown(), remove_tailnet_route);
            },
            || std::process::exit(0),
        )
        .await;
    };

    let signal_task = tokio::spawn(shutdown_signal);
    serving.cancel();
    // A forced exit that has already begun finishes its cleanup and ends the process here, so
    // nothing below can announce a Daemon that never serves.
    let _ = forced_exit.await;
    // After a signal this Daemon answers no Client and keeps the lock through its shutdown, so a
    // waiting Client selects the next one.
    // In this order, so the report is gone before the next Daemon can write its own.
    let transaction = std::mem::ManuallyDrop::into_inner(transaction);
    let sweep_state = state.clone();
    let shutdown = state.shutdown.clone();
    let trash_maintenance = async move {
        while !shutdown.is_cancelled() {
            let swept_at = tokio::time::Instant::now();
            crate::server::api::purge_expired_trash(&sweep_state).await;
            // Q5: reclaim attachment bytes buffered for a queued prompt that
            // never drained. Removal/clear/drain/session-delete drop these
            // already, so this only catches the stranded tail.
            let store = sweep_state.acp_event_store.clone();
            let pruned = tokio::task::spawn_blocking(move || {
                store.prune_pending_attachments_older_than(PENDING_ATTACHMENT_TTL)
            })
            .await
            .unwrap_or(0);
            if pruned > 0 {
                tracing::info!(target: "acp.queue", pruned, "pruned stale queued-prompt attachments past TTL");
            }
            // The cadence follows the configured retention, so a sub-hour
            // window is honoured instead of waiting out a fixed hour.
            let interval = || async {
                tokio::task::spawn_blocking(crate::server::api::trash_sweep_interval)
                    .await
                    .unwrap_or(Duration::from_secs(60 * 60))
            };
            if !wait_for_trash_sweep(swept_at, interval, &shutdown).await {
                break;
            }
        }
    };
    let attempt = progress.attempt().to_owned();
    let retained = hand_off_and_schedule_trash(
        &state,
        &termination,
        &attempt,
        (progress, transaction),
        try_notify_ready,
        trash_maintenance,
    )
    .await
    .map(|(progress, transaction)| {
        // Only the process exit releases it, after the PID file is gone.
        std::mem::forget(transaction);
        progress
    });
    let _ = handed_off.send(());
    if retained.is_none() {
        tracing::info!(
            target: "serve.lifecycle",
            host,
            port = local_port,
            socket = %socket_path.display(),
            auth_mode = ?auth_mode,
            remote,
            core_only,
            "daemon ready"
        );
        // Provision startup-bundle plugins after readiness, under the plugin lifecycle admission, so a
        // slow first install never holds the readiness deadline. The job waits out the auto-update
        // sweep itself, so the daemon is not blocked while plugins download/build.
        if !cityhall_plugins.is_empty() {
            let started = super::api::plugins::start_bundle_plugins_job(
                state.clone(),
                cityhall_plugins,
                crate::session::cityhall_bundle::PluginApproval::Publisher,
                crate::session::cityhall_bundle::ApplyReport::default(),
                None,
                Some(auto_update_complete_rx),
            );
            if !started {
                tracing::warn!(
                    target: "serve.cityhall",
                    "another plugin operation is running; CityHall bundle plugins were not provisioned"
                );
            }
        }
        // Publish counts after readiness so its initial status cannot overwrite them.
        // Its send can wait, and Clients can connect from here on.
        let status_state = state.clone();
        state
            .runtime
            .work
            .spawn("server.systemd_status", async move {
                super::systemd_reconcile::push_status(&status_state).await;
            });
    }
    let unix_shutdown = state.shutdown.clone();
    let tcp_shutdown = state.shutdown.clone();
    let tcp_app = app.clone();
    let serve = async {
        tokio::try_join!(
            async {
                axum::serve(
                    unix_listener,
                    app.into_make_service_with_connect_info::<super::peer::ConnectionPeer>(),
                )
                .with_graceful_shutdown(unix_shutdown.cancelled_owned())
                .await
            },
            async {
                if let Some(listener) = listener {
                    axum::serve(
                        listener,
                        tcp_app.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(tcp_shutdown.cancelled_owned())
                    .await
                } else {
                    tcp_shutdown.cancelled().await;
                    Ok(())
                }
            }
        )
    };
    let serve_result = if retained.is_some() {
        // Closes the listeners, and with them a readiness probe that already waits there.
        drop(serve);
        Ok(((), ()))
    } else {
        serve.await
    };
    let shutdown_started = std::time::Instant::now();
    state.shutdown.cancel();
    if let Err(error) = signal_task.await {
        tracing::error!(target: "serve.shutdown", %error, "shutdown task failed");
    }
    state.runtime.work.drain().await;
    // Removes the plugin socket; its directory stays mounted in sandboxes.
    if let Some(plugin_socket) = plugin_socket {
        let _ = plugin_socket.await;
    }

    // ACP runners outlive the daemon; detach only their control sockets.
    acp_supervisor.detach_all().await;

    // Clean up tunnel (cancels health monitor, then sends SIGTERM to cloudflared)
    if let Some(handle) = tunnel_handle.lock().await.take() {
        handle.shutdown().await;
    }

    if let Ok(app_dir) = crate::session::get_app_dir() {
        remove_passphrase_file(&app_dir.join("serve.passphrase")).await;
    }
    tracing::info!(
        target: "serve.shutdown",
        elapsed_ms = shutdown_started.elapsed().as_millis() as u64,
        "daemon shutdown complete"
    );

    serve_result.map(|_| ()).map_err(Into::into)
}

/// The sandbox plugin socket, bound before the endpoint is recorded so launches see it.
#[cfg(target_os = "linux")]
fn bind_plugin_socket(served: bool) -> Option<super::plugin_mcp_socket::PluginSocket> {
    if !served {
        return None;
    }
    match super::plugin_mcp_socket::bind() {
        Ok(Some(socket)) => Some(socket),
        Ok(None) => {
            tracing::warn!(target: "plugin.mcp",
                "another process answers on the plugin MCP socket; sandboxes use the fallback route");
            None
        }
        Err(error) => {
            tracing::warn!(target: "plugin.mcp", error = %format_args!("{error:#}"),
                "plugin MCP socket not bound; sandboxes use the fallback route");
            None
        }
    }
}
#[cfg(not(target_os = "linux"))]
fn bind_plugin_socket(_: bool) -> Option<std::convert::Infallible> {
    None
}

#[cfg(target_os = "linux")]
fn plugin_socket_probe(
    bound: bool,
) -> Option<fn(&str) -> crate::server::daemon_endpoint::SandboxSocket> {
    bound.then_some(
        super::plugin_mcp_socket::sandbox_socket
            as fn(&str) -> crate::server::daemon_endpoint::SandboxSocket,
    )
}
#[cfg(not(target_os = "linux"))]
fn plugin_socket_probe(
    _: bool,
) -> Option<fn(&str) -> crate::server::daemon_endpoint::SandboxSocket> {
    None
}

#[cfg(target_os = "linux")]
fn serve_plugin_socket(
    state: &Arc<AppState>,
    socket: Option<super::plugin_mcp_socket::PluginSocket>,
) -> Option<tokio::task::JoinHandle<()>> {
    let socket = socket?;
    let state = state.clone();
    Some(crate::task_util::spawn_supervised(
        "plugin.mcp.socket",
        crate::task_util::PanicPolicy::Log,
        super::plugin_mcp_socket::serve(state, socket),
    ))
}
#[cfg(not(target_os = "linux"))]
fn serve_plugin_socket(
    _: &Arc<AppState>,
    _: Option<std::convert::Infallible>,
) -> Option<tokio::task::JoinHandle<()>> {
    None
}

/// A dashboard URL on the bound port, bracketing an IPv6 literal host.
fn dashboard_url(host: &str, port: u16, token: Option<&str>) -> String {
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match token {
        Some(token) => format!("http://{host}:{port}/?token={token}"),
        None => format!("http://{host}:{port}/"),
    }
}

/// Whether this startup may open a browser at all.
#[derive(Clone, Copy)]
struct OpenGates {
    requested: bool,
    is_daemon: bool,
    has_dashboard: bool,
}

/// The startup URL to open, if any. An API-only build would land on a 404,
/// and the gate refuses plaintext LAN and tailnet URLs, so only loopback opens
/// unless plaintext remote is allowed.
fn browser_url(
    gates: OpenGates,
    allow_plaintext_remote: bool,
    urls: &[(IpKind, String)],
) -> Option<&str> {
    if !gates.requested || gates.is_daemon || !gates.has_dashboard {
        return None;
    }
    let mut candidates = urls.iter();
    let chosen = if allow_plaintext_remote {
        candidates.next()
    } else {
        candidates.find(|(kind, _)| *kind == IpKind::Loopback)
    };
    chosen.map(|(_, url)| url.as_str())
}

/// Only `--remote` rotates: tailnet-only serving is not public exposure and
/// reuses its token across restarts while its file is fresh.
fn dashboard_token_rotates(remote: bool, tailnet: bool) -> bool {
    remote && !tailnet
}

fn dashboard_token_lifetime(remote: bool, tailnet: bool) -> Duration {
    if dashboard_token_rotates(remote, tailnet) {
        Duration::from_secs(4 * 60 * 60)
    } else {
        Duration::from_secs(24 * 60 * 60)
    }
}

/// The `--remote` token rotation loop: wait one lifetime, rotate, then wait out
/// the grace window before clearing the previous token.
///
/// Runs here rather than in `TokenManager::spawn_rotation_task` so rotation can
/// also refresh `serve.url`. The deadline comes from the manager, so the previous
/// token cannot outlive the window `validate` accepts it in.
async fn remote_rotation_loop(
    token_manager: Arc<TokenManager>,
    shutdown: CancellationToken,
    serve_url: Option<Arc<RemoteServeUrl>>,
) {
    loop {
        let lifetime = token_manager.lifetime_secs().await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(lifetime)) => {}
            _ = shutdown.cancelled() => break,
        }

        let Some(grace_expires) = token_manager.rotate().await else {
            break;
        };

        // Refresh `serve.url` so the TUI display and the QR-code URL stay in sync with the
        // rotated token.
        if let Some(serve_url) = serve_url.as_ref() {
            serve_url.publish(&token_manager).await;
        }

        tokio::select! {
            // The deadline `validate` enforces, not a fresh grace after the
            // work above.
            _ = tokio::time::sleep_until(grace_expires) => {}
            _ = shutdown.cancelled() => break,
        }
        token_manager.clear_previous().await;
    }
}

/// Always installed, read-only serve included: it still resumes and respawns agents, and with no
/// host a rewriter fails closed for sessions a hook applies to.
fn install_mcp_rewriter(plugin_host: Option<std::sync::Arc<crate::plugin::host::PluginHost>>) {
    crate::acp::mcp_rewrite::set_rewriter(Some(std::sync::Arc::new(
        crate::plugin::mcp_rewrite::PluginMcpRewriter::new(plugin_host),
    )));
}

/// Whether the daemon serves the plugin endpoints: with `/mcp`, or when any installed plugin,
/// active or not, holds `mcp.serve`.
fn mcp_endpoints_wanted(mcp_enabled: bool, plugins: &[crate::plugin::LoadedPlugin]) -> bool {
    mcp_enabled
        || plugins.iter().any(|p| {
            p.manifest
                .capabilities
                .iter()
                .any(|c| c.as_str() == aoe_plugin_api::MCP_SERVE_CAPABILITY)
        })
}

#[derive(Clone, Copy)]
struct EndpointServes {
    mcp: bool,
    plugin_endpoints: bool,
    oauth_local_only: bool,
}

/// No endpoint without the secret; plugin entries also need `plugin_endpoints`. Sandboxes use
/// the plugin socket when bound, else the sandbox URL, which needs a wildcard bind,
/// `host.containers.internal` in `allowed_hosts` (the list the DNS-rebinding gate enforces)
/// and `allow_plaintext_remote`: a URL the plaintext gate would reject is not published.
fn record_daemon_endpoint(
    addr: SocketAddr,
    allowed_hosts: &[String],
    allow_plaintext_remote: bool,
    sandbox_socket: Option<fn(&str) -> crate::server::daemon_endpoint::SandboxSocket>,
    secret: Option<Arc<crate::server::session_credential::McpSessionSecret>>,
    serves: EndpointServes,
) {
    use crate::server::daemon_endpoint::{
        host_url_for, sandbox_url_for, set_daemon_endpoint, DaemonEndpoint,
    };
    let EndpointServes {
        mcp,
        plugin_endpoints,
        oauth_local_only,
    } = serves;
    set_daemon_endpoint(secret.map(|secret| DaemonEndpoint {
        host_url: host_url_for(addr, allow_plaintext_remote),
        sandbox_url: sandbox_url_for(addr, allowed_hosts, allow_plaintext_remote),
        sandbox_socket,
        mcp,
        secret,
        plugin_endpoints,
        oauth_local_only,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn startup_does_not_wait_for_trash_maintenance() -> anyhow::Result<()> {
        use crate::daemon::lifecycle::Transaction;
        use std::os::unix::net::UnixDatagram;

        let _guard = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir()?.canonicalize()?;
        let notify_path = app_dir.join("notify.sock");
        let systemd = UnixDatagram::bind(&notify_path)?;
        systemd.set_nonblocking(true)?;
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "NOTIFY_SOCKET",
            notify_path.as_os_str(),
        )]);
        crate::tmux::tool_retirement::initialize(&app_dir)?;
        crate::session::purge_owners::initialize(&app_dir)?;
        let main_repo = app_dir.join("main");
        let repo = git2::Repository::init(&main_repo)?;
        let signature = git2::Signature::now("Test", "test@example.com")?;
        let tree = repo.find_tree(repo.index()?.write_tree()?)?;
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])?;
        let checkout = app_dir.join("checkout");
        crate::git::GitWorktree::new(main_repo.clone())?
            .create_worktree("trashed", &checkout, true, None)?;
        let mut row = crate::session::Instance::new("trashed", &checkout.to_string_lossy());
        row.source_profile = "test".into();
        row.worktree_info = Some(crate::session::WorktreeInfo {
            branch: "trashed".into(),
            main_repo_path: main_repo.to_string_lossy().into_owned(),
            managed_by_aoe: true,
            created_at: crate::time::Timestamp::now(),
            base_branch: None,
        });
        crate::session::trash::mark_and_trash(&mut row);
        // Model a completed move whose updated pointer was not saved. Reconciliation only heals
        // that pointer, so neither the fixture nor maintenance needs to probe a tmux server.
        let holding = crate::session::trash::trash_holding_path(&checkout, &row.id).unwrap();
        std::fs::create_dir_all(holding.parent().unwrap())?;
        crate::git::GitWorktree::new(main_repo)?.move_worktree(&checkout, &holding)?;
        let id = row.id.clone();
        let due =
            crate::session::trash::rows_needing_reconcile(std::slice::from_ref(&row), || false);
        assert_eq!(due, std::slice::from_ref(&id));
        let state = crate::server::test_support::build_native_test_app_state(vec![row]).await;
        let storage = crate::session::Storage::new_unwatched("test")?;
        // Recovery is unrelated and would try to warm a tmux server.
        let _recovery = crate::session::recovery::try_acquire_recovery_lock()?.unwrap();
        let lock = state.instance_lock(&id).await;
        let busy = lock.lock().await;
        let termination = Termination::default();
        let transaction = Transaction::try_acquire()?;
        let (completed, mut maintenance_done) = tokio::sync::oneshot::channel();
        let startup = async {
            let (inventory, _) = prepare_sessions(&state)
                .await
                .expect("startup was cancelled");
            assert!(inventory.is_some(), "startup skipped session repairs");
            hand_off_and_schedule_trash(
                &state,
                &termination,
                "",
                transaction,
                try_notify_ready,
                async move {
                    let _ = completed.send(());
                },
            )
            .await
        };
        assert!(tokio::time::timeout(Duration::from_secs(30), startup)
            .await
            .expect("readiness waited for the held trash row")
            .is_none());
        let mut buf = [0; 128];
        let bytes = systemd.recv(&mut buf)?;
        assert!(buf[..bytes].starts_with(b"READY=1\n"));
        // Waiting clients can now take the lifecycle lock while reconciliation still can't finish.
        drop(Transaction::try_acquire()?);
        assert!(matches!(
            maintenance_done.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(busy);
        tokio::time::timeout(Duration::from_secs(30), maintenance_done)
            .await
            .expect("maintenance did not finish after releasing the trash row")?;
        let repaired = storage
            .load()?
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(std::path::Path::new(&repaired.project_path), holding);
        assert_eq!(
            repaired.pre_trash_project_path.as_deref(),
            checkout.to_str()
        );

        state.shutdown.cancel();
        assert!(prepare_sessions(&state).await.is_none());
        state.runtime.work.drain().await;
        Ok(())
    }

    /// Neither systemd nor a waiting client may take a daemon that got a signal for a ready one.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_signal_before_ready_is_delivered_withholds_it_and_keeps_the_lock() {
        use crate::daemon::lifecycle::Transaction;
        use std::os::unix::net::UnixDatagram;
        let _home = crate::session::test_support::isolate_app_dir();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.sock");
        let systemd = UnixDatagram::bind(&path).unwrap();
        systemd.set_nonblocking(true).unwrap();
        let _env =
            crate::session::test_support::EnvGuard::set(&[("NOTIFY_SOCKET", path.as_os_str())]);
        for signalled in [true, false] {
            while crate::process::systemd::notify::try_send(b"occupied").is_ok() {}
            let termination = Termination::default();
            let transaction = Transaction::try_acquire().unwrap();
            let mut client = tokio::spawn(Transaction::acquire());
            let (tried, mut full) = tokio::sync::mpsc::unbounded_channel();
            let signal = termination.clone();
            let handoff = tokio::spawn(async move {
                let try_ready = || try_notify_ready().inspect_err(|_| tried.send(()).unwrap());
                hand_off(&termination, "", transaction, try_ready).await
            });
            full.recv().await.unwrap();
            if signalled {
                signal.signal();
            }
            let mut buf = [0; 64];
            while systemd.recv(&mut buf).is_ok() {}
            let retained = handoff.await.unwrap();
            assert_eq!(retained.is_some(), signalled);
            assert_eq!(systemd.recv(&mut buf).is_err(), signalled);
            if signalled {
                let waited = tokio::time::timeout(Duration::from_millis(200), &mut client).await;
                assert!(waited.is_err(), "a client got in before the daemon exited");
                assert!(
                    systemd.recv(&mut buf).is_err(),
                    "READY came after the signal"
                );
            }
            drop(retained);
            client.await.unwrap().unwrap();
        }
    }

    /// The signal of `--stop` can come after the start is ready to say so.
    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn a_stop_that_has_not_signalled_yet_withholds_ready() {
        let _home = crate::session::test_support::isolate_app_dir();
        let progress = crate::daemon::lifecycle::StartupProgress::begin();
        assert!(crate::daemon::lifecycle::stop_starting_process().is_some());
        let termination = Termination::default();
        let attempt = progress.attempt().to_owned();
        let retained = hand_off(&termination, &attempt, progress, || {
            panic!("READY after the stop")
        })
        .await;
        assert!(retained.is_some());
        assert!(termination.token.is_cancelled());
    }

    /// A signal on another thread must not land between the check and the lock release.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_signal_cannot_count_between_the_ready_attempt_and_the_release() {
        let _home = crate::session::test_support::isolate_app_dir();
        struct Held(Termination);
        impl Drop for Held {
            fn drop(&mut self) {
                assert!(self.0.handoff.try_lock().is_err(), "released out of order");
            }
        }
        let termination = Termination::default();
        let retained = hand_off(&termination, "", Held(termination.clone()), || {
            assert!(termination.handoff.try_lock().is_err(), "sent out of order");
            Ok(())
        })
        .await;
        assert!(retained.is_none());
    }

    /// A suspended `--stop` can hold the start report for as long as it likes.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_held_start_report_does_not_keep_a_signal_from_the_handoff() {
        let _home = crate::session::test_support::isolate_app_dir();
        // Creates the lock file.
        drop(crate::daemon::lifecycle::try_admit(""));
        let socket = crate::daemon::host_transport::local_socket_path().unwrap();
        let lock = std::fs::File::open(socket.with_file_name("startup.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        // Bounds the failure: a handoff that blocks on the lock gets it and sends READY.
        let (done, released) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _ = released.recv_timeout(Duration::from_secs(10));
            drop(lock);
        });
        let termination = Termination::default();
        let (retained, ()) = tokio::join!(
            hand_off(&termination, "", (), || panic!(
                "READY while the report is held"
            )),
            async { termination.signal() },
        );
        assert!(retained.is_some());
        drop(done);
        holder.join().unwrap();
    }

    #[test]
    fn dashboard_url_brackets_ipv6_hosts() {
        for (host, token, want) in [
            ("127.0.0.1", Some("t"), "http://127.0.0.1:9/?token=t"),
            ("localhost", None, "http://localhost:9/"),
            ("::1", Some("t"), "http://[::1]:9/?token=t"),
            ("fd00::1", None, "http://[fd00::1]:9/"),
        ] {
            assert_eq!(dashboard_url(host, 9, token), want, "{host}");
        }
    }

    #[test]
    fn browser_url_opens_only_a_reachable_dashboard_url() {
        let all = [
            (IpKind::Tailscale, "http://ts/".to_string()),
            (IpKind::Lan, "http://lan/".to_string()),
            (IpKind::Loopback, "http://lo/".to_string()),
        ];
        let lan = [(IpKind::Lan, "http://lan/".to_string())];
        let on = OpenGates {
            requested: true,
            is_daemon: false,
            has_dashboard: true,
        };
        let no_open = OpenGates {
            requested: false,
            ..on
        };
        let daemon = OpenGates {
            is_daemon: true,
            ..on
        };
        let no_bundle = OpenGates {
            has_dashboard: false,
            ..on
        };
        type Case<'a> = (
            &'a str,
            OpenGates,
            bool,
            &'a [(IpKind, String)],
            Option<&'a str>,
        );
        let cases: [Case; 7] = [
            ("loopback", on, false, &all, Some("http://lo/")),
            ("plaintext remote", on, true, &all, Some("http://ts/")),
            ("--no-open", no_open, false, &all, None),
            ("daemon child", daemon, false, &all, None),
            ("no bundle", no_bundle, false, &all, None),
            ("no loopback url", on, false, &lan, None),
            ("no urls", on, true, &[], None),
        ];
        for (case, gates, plaintext, urls, want) in cases {
            assert_eq!(browser_url(gates, plaintext, urls), want, "{case}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_tunnel_start_is_bounded_from_the_daemon_start_not_from_the_wait() {
        let started = tokio::time::Instant::now();
        let deadline = started + TUNNEL_STARTUP_DEADLINE;
        // Startup work before the tunnel uses up part of the budget.
        tokio::time::advance(Duration::from_secs(80)).await;
        let err = within_tunnel_deadline(deadline, std::future::pending::<anyhow::Result<()>>())
            .await
            .unwrap_err();
        assert_eq!(started.elapsed(), TUNNEL_STARTUP_DEADLINE);
        assert!(err.to_string().contains("within 90s"), "{err}");

        let deadline = tokio::time::Instant::now() + TUNNEL_STARTUP_DEADLINE;
        assert_eq!(
            within_tunnel_deadline(deadline, async { Ok(7) })
                .await
                .unwrap(),
            7
        );
    }

    #[tokio::test]
    async fn a_signal_drops_a_start_in_flight_so_its_guards_run() {
        struct Guard(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let (dropped_tx, dropped) = tokio::sync::oneshot::channel();
        let terminated = CancellationToken::new();
        let (running_tx, running) = tokio::sync::oneshot::channel();
        let start = {
            let terminated = terminated.clone();
            tokio::spawn(async move {
                until_terminated(&terminated, async move {
                    let _guard = Guard(Some(dropped_tx));
                    running_tx.send(()).unwrap();
                    std::future::pending::<anyhow::Result<()>>().await
                })
                .await
            })
        };
        running.await.unwrap();
        terminated.cancel();
        assert!(start.await.unwrap().is_err());
        dropped.await.expect("the guard must drop on the signal");
    }

    #[test]
    #[serial_test::serial]
    fn daemon_endpoint_is_recorded_only_with_a_session_secret() {
        use crate::server::daemon_endpoint::{daemon_endpoint, test_support::EndpointGuard};

        let _guard = EndpointGuard::clear_on_drop();
        let dir = tempfile::tempdir().unwrap();
        let secret = Arc::new(
            crate::server::session_credential::McpSessionSecret::load_or_generate(
                &dir.path().join("secret"),
            )
            .unwrap(),
        );
        let allowed = vec!["host.containers.internal".to_string()];
        let all = EndpointServes {
            mcp: true,
            plugin_endpoints: true,
            oauth_local_only: false,
        };
        record_daemon_endpoint(
            "0.0.0.0:8123".parse().unwrap(),
            &allowed,
            true,
            None,
            Some(secret.clone()),
            all,
        );
        let endpoint = daemon_endpoint().expect("recorded");
        assert!(endpoint.plugin_endpoints);
        assert!(endpoint.mcp);
        assert_eq!(endpoint.host_url.as_deref(), Some("http://127.0.0.1:8123"));
        assert_eq!(
            endpoint.sandbox_url.as_deref(),
            Some("http://host.containers.internal:8123")
        );

        // Plaintext remote access off: the gate would answer a sandbox with 426, so no
        // sandbox URL is published; a specific-interface bind has no host URL either.
        record_daemon_endpoint(
            "0.0.0.0:8123".parse().unwrap(),
            &allowed,
            false,
            None,
            Some(secret.clone()),
            all,
        );
        let endpoint = daemon_endpoint().expect("recorded");
        assert_eq!(endpoint.host_url.as_deref(), Some("http://127.0.0.1:8123"));
        assert_eq!(endpoint.sandbox_url, None);
        record_daemon_endpoint(
            "192.0.2.7:8123".parse().unwrap(),
            &allowed,
            false,
            None,
            Some(secret.clone()),
            all,
        );
        let endpoint = daemon_endpoint().expect("recorded");
        assert_eq!(endpoint.host_url, None);
        assert_eq!(endpoint.sandbox_url, None);

        record_daemon_endpoint(
            "127.0.0.1:8123".parse().unwrap(),
            &allowed,
            true,
            None,
            Some(secret),
            EndpointServes {
                mcp: false,
                plugin_endpoints: false,
                oauth_local_only: true,
            },
        );
        let endpoint = daemon_endpoint().expect("an OAuth-only daemon still records its URL");
        assert!(!endpoint.plugin_endpoints);
        assert!(!endpoint.mcp);
        assert!(endpoint.oauth_local_only);
        assert_eq!(endpoint.host_url.as_deref(), Some("http://127.0.0.1:8123"));

        record_daemon_endpoint(
            "127.0.0.1:8123".parse().unwrap(),
            &allowed,
            true,
            None,
            None,
            all,
        );
        assert!(daemon_endpoint().is_none(), "no secret clears the endpoint");
    }

    #[test]
    fn the_session_secret_is_always_created_but_plugin_endpoints_only_when_served() {
        let manifest = |caps: &str| {
            aoe_plugin_api::PluginManifest::from_toml_str(&format!(
                "id = \"acme.p\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 26\ncapabilities = [{caps}]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n"
            ))
            .unwrap()
        };
        let plugin = |caps: &str, enabled: bool| crate::plugin::LoadedPlugin {
            manifest: manifest(caps),
            enabled,
            trust: aoe_plugin_api::TrustLevel::Builtin,
            validation: crate::plugin::registry::ValidationState::Builtin,
            source: None,
            dir: None,
            manifest_hash: String::new(),
            granted: false,
        };
        let serving = || plugin("\"runtime.worker\", \"mcp.serve\"", false);
        let plain = || plugin("\"runtime.worker\"", true);
        // (case, mcp_enabled, installed plugins, wanted)
        let cases = [
            ("nothing", false, vec![plain()], false),
            ("mcp enabled", true, vec![plain()], true),
            (
                "an installed serving plugin",
                false,
                vec![plain(), serving()],
                true,
            ),
        ];
        for (case, mcp_enabled, plugins, wanted) in cases {
            assert_eq!(
                mcp_endpoints_wanted(mcp_enabled, &plugins),
                wanted,
                "{case}"
            );
            let dir = tempfile::tempdir().unwrap();
            let secrets = crate::server::session_credential::McpSecrets::load(
                Ok(dir.path().to_path_buf()),
                wanted,
            );
            let file = dir.path().join("mcp_session_secret");
            assert_eq!(secrets.session.is_some(), wanted, "{case}");
            assert!(secrets.oauth_proxy.is_some(), "{case}");
            assert!(
                file.exists(),
                "{case}: the OAuth proxy always needs the file"
            );
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{case}");
        }
        let failed = crate::server::session_credential::McpSecrets::load(
            Err(anyhow::anyhow!("no app dir")),
            true,
        );
        assert!(failed.session.is_none() && failed.oauth_proxy.is_none());
    }

    #[tokio::test]
    async fn passphraseless_start_retires_a_predecessors_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serve.passphrase");

        sync_passphrase_file(&path, Some("hunter2")).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hunter2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        sync_passphrase_file(&path, None).await;
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::parallel]
    async fn notifications_send_ready_status_and_stopping_to_notify_socket() {
        use std::os::unix::net::UnixDatagram;
        let _exclusion = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.sock");
        let destinations = vec![(
            path.clone().into_os_string(),
            UnixDatagram::bind(&path).unwrap(),
        )];
        #[cfg(target_os = "linux")]
        let destinations = {
            use std::os::linux::net::SocketAddrExt;
            let mut destinations = destinations;
            let name = format!("aoe-notify-{}", uuid::Uuid::new_v4());
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
            destinations.push((
                std::ffi::OsString::from(format!("@{name}")),
                UnixDatagram::bind_addr(&addr).unwrap(),
            ));
            destinations
        };
        for (destination, socket) in destinations {
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _env = crate::session::test_support::EnvGuard::set(&[(
                "NOTIFY_SOCKET",
                destination.as_os_str(),
            )]);
            try_notify_ready().unwrap();
            let mut buf = [0u8; 256];
            let n = socket.recv(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"READY=1\nSTATUS=listening on daemon ready\n");
            notify_stopping().await;
            let n = socket.recv(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"STOPPING=1\n");
        }
    }

    #[test]
    #[serial_test::serial]
    fn install_mcp_rewriter_sets_the_slot_without_a_plugin_host() {
        use crate::acp::mcp_rewrite::test_support::{slot_is_set, SlotGuard};

        let _slot = SlotGuard::clear_on_drop();
        assert!(!slot_is_set());
        install_mcp_rewriter(None);
        assert!(slot_is_set());
    }

    /// The sweep fires at its interval, not the next recheck, and a window
    /// shortened mid-wait applies at the next recheck.
    #[tokio::test(start_paused = true)]
    async fn trash_sweep_wakes_at_the_interval_or_the_next_recheck() {
        let secs = Duration::from_secs;
        // (case, interval on each read, expected wait)
        let cases: [(&str, &[u64], Duration); 3] = [
            ("15-minute window", &[90], secs(90)),
            ("shortened mid-wait", &[3600, 60], secs(60)),
            ("shortened below elapsed", &[3600, 3600, 90], secs(120)),
        ];
        for (case, reads, expected) in cases {
            let shutdown = CancellationToken::new();
            let mut reads = reads.iter().copied().map(secs);
            let mut last = secs(0);
            let start = tokio::time::Instant::now();
            let interval = || {
                last = reads.next().unwrap_or(last);
                std::future::ready(last)
            };
            assert!(
                wait_for_trash_sweep(start, interval, &shutdown).await,
                "{case}"
            );
            assert_eq!(start.elapsed(), expected, "{case}");
        }

        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let never = || std::future::ready(secs(3600));
        assert!(!wait_for_trash_sweep(tokio::time::Instant::now(), never, &shutdown).await);
    }

    // Every arm of the mode -> gate mapping, including the two that
    // were never the reported bug: a mode may only start when the gate
    // it names is live. #3843 was `passphrase` resolving to an open
    // port, so the passphrase row is the load-bearing one, but the
    // token row guards the same class of mistake.
    #[test]
    fn check_auth_gate_requires_the_gate_each_mode_names() {
        let cases = [
            (AuthMode::Token, true, false, true),
            (AuthMode::Token, true, true, true),
            (AuthMode::Token, false, true, false),
            (AuthMode::Passphrase, false, true, true),
            (AuthMode::Passphrase, false, false, false),
            (AuthMode::Passphrase, true, false, false),
            (AuthMode::None, false, false, true),
        ];
        for (mode, token_gate, wall, expected_ok) in cases {
            let got = check_auth_gate(mode, token_gate, wall);
            assert_eq!(
                got.is_ok(),
                expected_ok,
                "mode={mode:?} token_gate={token_gate} wall={wall} gave {got:?}"
            );
        }
    }

    #[test]
    fn remote_serve_url_contents_keeps_public_primary_and_loopback_alternate() {
        assert_eq!(
            remote_serve_url_contents("https://aoe.example.test", 8080, Some("secret")),
            "https://aoe.example.test/?token=secret\n\
             localhost\thttp://127.0.0.1:8080/?token=secret\n"
        );
    }

    #[test]
    fn mcp_callback_base_comes_only_from_the_daemons_own_addresses() {
        let proxy = vec![
            "http://proxy.example.test".to_string(),
            "HTTPS://Proxy.Example.Test:443/".to_string(),
        ];
        let cases: [(Option<&str>, &[String], &str, Option<u16>, Option<&str>); 9] = [
            (
                Some("https://aoe.ts.example/"),
                &proxy,
                "127.0.0.1",
                Some(8080),
                Some("https://aoe.ts.example"),
            ),
            (
                Some("http://tunnel.example.test"),
                &[],
                "192.0.2.4",
                Some(8080),
                None,
            ),
            (None, &proxy, "192.0.2.4", Some(8080), None),
            (
                None,
                &[],
                "127.0.0.1",
                Some(8080),
                Some("http://127.0.0.1:8080"),
            ),
            (
                None,
                &[],
                "localhost",
                Some(8080),
                Some("http://127.0.0.1:8080"),
            ),
            (None, &[], "::1", Some(8080), Some("http://[::1]:8080")),
            (
                None,
                &[],
                "0.0.0.0",
                Some(8080),
                Some("http://127.0.0.1:8080"),
            ),
            (None, &[], "192.0.2.4", Some(8080), None),
            (None, &[], "127.0.0.1", None, None),
        ];
        for (tunnel, origins, host, port, expected) in cases {
            assert_eq!(
                mcp_callback_base(tunnel, origins, &[], host, port, false).as_deref(),
                expected,
                "{tunnel:?} {origins:?} {host} {port:?}"
            );
        }
        let names = |hosts: &[&str]| hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>();
        for (origins, hosts, host, expected) in [
            (
                &proxy,
                names(&[]),
                "0.0.0.0",
                Some("https://proxy.example.test"),
            ),
            (
                &proxy,
                names(&[]),
                "127.0.0.1",
                Some("https://proxy.example.test"),
            ),
            (
                &proxy,
                names(&["agent.example.test"]),
                "127.0.0.1",
                Some("https://proxy.example.test"),
            ),
            (&Vec::new(), names(&[]), "0.0.0.0", None),
            (&Vec::new(), names(&[]), "127.0.0.1", None),
            (
                &Vec::new(),
                names(&["agent.example.test"]),
                "127.0.0.1",
                Some("https://agent.example.test"),
            ),
            (
                &Vec::new(),
                names(&["Agent.Example.Test."]),
                "0.0.0.0",
                Some("https://agent.example.test"),
            ),
            (
                &Vec::new(),
                names(&["agent.example.test:8443"]),
                "127.0.0.1",
                Some("https://agent.example.test:8443"),
            ),
            (
                &Vec::new(),
                names(&["agent.example.test:443"]),
                "127.0.0.1",
                Some("https://agent.example.test"),
            ),
            (
                &Vec::new(),
                names(&[
                    "localhost",
                    "127.0.0.1",
                    "192.0.2.4",
                    "[::1]:8080",
                    "::",
                    "0.0.0.0:80",
                ]),
                "127.0.0.1",
                None,
            ),
            (
                &Vec::new(),
                names(&[
                    "localhost",
                    "192.0.2.4",
                    "first.example.test",
                    "second.example.test",
                ]),
                "127.0.0.1",
                Some("https://first.example.test"),
            ),
        ] {
            assert_eq!(
                mcp_callback_base(None, origins, &hosts, host, Some(8080), true).as_deref(),
                expected,
                "behind a proxy: {origins:?} {hosts:?} {host}"
            );
        }
        let gated = mcp_callback_base(
            None,
            &proxy,
            &names(&["proxy.example.test"]),
            "192.0.2.4",
            Some(8080),
            false,
        );
        assert_eq!(gated.as_deref(), Some("https://proxy.example.test"));
        let (hosts, _) = resolve_access_policy(
            "192.0.2.4",
            8080,
            &names(&["proxy.example.test"]),
            &[],
            None,
        );
        assert_eq!(
            evaluate_access(Some("proxy.example.test"), None, &hosts, &[]),
            AccessDecision::Allow,
            "the advertised callback host passes the host gate"
        );
        assert_eq!(
            mcp_callback_base(
                None,
                &proxy,
                &names(&["other.example.test"]),
                "127.0.0.1",
                Some(8080),
                false
            )
            .as_deref(),
            Some("http://127.0.0.1:8080"),
            "an origin whose host the gate would deny is not advertised"
        );
        assert_eq!(
            mcp_callback_base(
                None,
                &[],
                &names(&["agent.example.test"]),
                "192.0.2.4",
                Some(8080),
                false
            ),
            None,
            "a directly bound daemon does not guess https from a host name"
        );
        assert_eq!(
            mcp_callback_base(
                None,
                &[],
                &names(&["agent.example.test"]),
                "127.0.0.1",
                Some(8080),
                false
            )
            .as_deref(),
            Some("http://127.0.0.1:8080")
        );
    }

    #[test]
    fn remote_serve_url_contents_handles_trailing_slash_and_no_auth() {
        assert_eq!(
            remote_serve_url_contents("https://aoe.example.test/", 8080, None),
            "https://aoe.example.test/\nlocalhost\thttp://127.0.0.1:8080/\n"
        );
    }

    /// Between the two writes of any change, a reader never finds the loopback-only URL with
    /// no marker, the pair Remote Access can only show as unknown.
    #[test]
    fn no_write_order_leaves_a_loopback_url_without_its_marker() {
        let funnel = [
            FunnelReach::Ours,
            FunnelReach::Tailnet,
            FunnelReach::Lost,
            FunnelReach::Unknown,
        ];
        let tailnet = [
            FunnelReach::Tailnet,
            FunnelReach::Public,
            FunnelReach::Lost,
            FunnelReach::Unknown,
        ];
        // (marker present, URL public) once `step` of a publish for `to` has landed.
        let after = |(marker, public): (bool, bool), to: FunnelReach, step| match step {
            PublishStep::Marker => (to.marker().is_some(), public),
            PublishStep::Url => (marker, advertises_url(to)),
        };
        // A Funnel is healthy as `Ours`, a `--tailnet` route as `Tailnet`, and each has
        // states the other never reports.
        for (healthy, all) in [(FunnelReach::Ours, funnel), (FunnelReach::Tailnet, tailnet)] {
            for from in all {
                for to in all {
                    let mut files = (from.marker().is_some(), advertises_url(from));
                    for step in publish_order(to, healthy) {
                        files = after(files, to, step);
                        assert_ne!(
                            files,
                            (false, false),
                            "{healthy:?}: {from:?} -> {to:?} after {step:?}"
                        );
                    }
                }
            }
        }
    }

    /// A Funnel takeover drops the public line, rotation keeps it dropped, and a returned route
    /// restores it, each from the current token.
    #[tokio::test]
    async fn serve_url_advertises_the_funnel_only_while_it_routes_here() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let read = || {
            std::fs::read_to_string(crate::session::get_app_dir().unwrap().join("serve.url"))
                .unwrap_or_default()
        };
        let tokens = Arc::new(TokenManager::new(
            Some("t1".to_string()),
            Duration::from_secs(3600),
        ));
        let marker = || {
            std::fs::read_to_string(crate::session::get_app_dir().unwrap().join("serve.funnel"))
                .ok()
        };
        // A crashed daemon's marker is gone after the next start's first publish.
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("serve.funnel"),
            "lost\n",
        )
        .unwrap();
        let (reach, rx) = tokio::sync::watch::channel(FunnelReach::Ours);
        let url = Arc::new(RemoteServeUrl::new(
            "https://node.ts.net".to_string(),
            8080,
            Some(rx),
            FunnelReach::Ours,
        ));
        url.publish(&tokens).await;
        assert_eq!(
            read(),
            "https://node.ts.net/?token=t1\nlocalhost\thttp://127.0.0.1:8080/?token=t1\n"
        );
        assert_eq!(marker(), None);

        let shutdown = CancellationToken::new();
        let follow = tokio::spawn(url.clone().follow_funnel(tokens.clone(), shutdown.clone()));
        let wait_for = |want: &'static str| async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !read().starts_with(want) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("serve.url never started with {want}: {:?}", read()));
        };
        reach.send_replace(FunnelReach::Lost);
        wait_for("http://127.0.0.1:8080/?token=t1").await;
        assert!(!read().contains("ts.net"), "{}", read());
        assert_eq!(marker().as_deref(), Some("lost\n"));

        tokens.rotate().await.unwrap();
        url.publish(&tokens).await;
        assert!(!read().contains("ts.net"), "{}", read());
        let rotated = tokens.current_token().await.unwrap();
        assert_eq!(read(), format!("http://127.0.0.1:8080/?token={rotated}\n"));

        reach.send_replace(FunnelReach::Tailnet);
        wait_for("https://node.ts.net/?token=").await;
        assert_eq!(marker().as_deref(), Some("tailnet\n"));

        reach.send_replace(FunnelReach::Unknown);
        tokio::time::timeout(Duration::from_secs(10), async {
            while marker().as_deref() != Some("unknown\n") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("an unanswered status is marked");
        // The marker lands before the URL for a reach that is not ours (`publish_order`).
        wait_for("http://127.0.0.1:8080/?token=").await;
        assert!(!read().contains("ts.net"), "{}", read());

        reach.send_replace(FunnelReach::Ours);
        wait_for("https://node.ts.net/?token=").await;
        assert!(read().contains(&rotated), "{}", read());
        // Back to ours the URL lands before the marker goes (`publish_order`).
        tokio::time::timeout(Duration::from_secs(10), async {
            while marker().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the marker is removed once the Funnel is back");

        shutdown.cancel();
        follow.await.unwrap();
    }

    /// `--tailnet` has no watcher, yet its URL is labeled tailnet-only from the first publish.
    #[tokio::test]
    async fn an_unwatched_tailnet_route_publishes_its_url_with_the_tailnet_marker() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let tokens = TokenManager::new(Some("t1".to_string()), Duration::from_secs(3600));
        let url = RemoteServeUrl::new(
            "https://node.ts.net".to_string(),
            8080,
            None,
            FunnelReach::Tailnet,
        );
        url.publish(&tokens).await;
        let app_dir = crate::session::get_app_dir().unwrap();
        assert_eq!(
            std::fs::read_to_string(app_dir.join("serve.url")).unwrap(),
            "https://node.ts.net/?token=t1\nlocalhost\thttp://127.0.0.1:8080/?token=t1\n"
        );
        assert_eq!(
            std::fs::read_to_string(app_dir.join("serve.funnel")).unwrap(),
            "tailnet\n"
        );
    }

    #[test]
    fn tailnet_never_rotates_the_dashboard_token() {
        assert!(!dashboard_token_rotates(false, true));
        assert!(!dashboard_token_rotates(true, true));
        assert_eq!(
            dashboard_token_lifetime(false, true),
            Duration::from_secs(24 * 60 * 60)
        );
        assert!(dashboard_token_rotates(true, false));
        assert_eq!(
            dashboard_token_lifetime(true, false),
            Duration::from_secs(4 * 60 * 60)
        );
    }

    #[tokio::test]
    async fn resolve_auth_mode_matches_about_precedence() {
        let token = TokenManager::new(Some("abc123".to_string()), Duration::from_secs(3600));
        let no_token = TokenManager::new(None, Duration::from_secs(3600));
        let passphrase = login::LoginManager::new(Some("hunter2"));
        let no_passphrase = login::LoginManager::new(None);

        // A token wins over a passphrase second factor when both are set.
        assert_eq!(resolve_auth_mode(&token, &passphrase).await, "token");
        assert_eq!(resolve_auth_mode(&token, &no_passphrase).await, "token");
        // No token but a passphrase reports passphrase auth.
        assert_eq!(
            resolve_auth_mode(&no_token, &passphrase).await,
            "passphrase"
        );
        // Neither configured is the security-relevant fully-open mode.
        assert_eq!(resolve_auth_mode(&no_token, &no_passphrase).await, "none");
    }

    #[tokio::test(start_paused = true)]
    async fn pinned_token_stays_accepted_and_unpublished_past_rotation() {
        let _home = crate::session::test_support::isolate_app_dir();
        let app = crate::session::get_app_dir().unwrap();
        let token = "a".repeat(64);
        let lifetime = Duration::from_secs(60);
        let grace = Duration::from_secs(8);
        let manager = Arc::new(TokenManager::pinned(token.clone(), lifetime, grace));
        let url = Arc::new(RemoteServeUrl::new(
            "https://aoe.example.test".to_owned(),
            8080,
            None,
            FunnelReach::Ours,
        ));
        url.publish(&manager).await;
        tokio::time::timeout(
            lifetime + grace,
            remote_rotation_loop(manager.clone(), CancellationToken::new(), Some(url)),
        )
        .await
        .expect("rotation must stop without replacing the host bearer");
        assert_eq!(manager.accepted_tokens().await, [token]);
        assert!(!app.join("serve.token").exists());
        assert_eq!(
            std::fs::read_to_string(app.join("serve.url")).unwrap(),
            "https://aoe.example.test/\nlocalhost\thttp://127.0.0.1:8080/\n"
        );
    }

    /// Post-rotation cleanup runs at the deadline `rotate()` set, the one
    /// `validate` enforces: on the configured grace rather than a default, and
    /// however long the work after rotating takes (#3731).
    #[tokio::test(start_paused = true)]
    async fn rotation_cleanup_runs_at_the_validation_deadline() {
        let _app_dir = crate::session::test_support::isolate_app_dir();
        let lifetime = Duration::from_secs(60);
        let grace = Duration::from_secs(8);
        let stall = grace / 2;
        let manager = Arc::new(TokenManager::with_grace(
            Some("old_token".to_string()),
            lifetime,
            grace,
        ));

        // Stands in for a slow write of `serve.url`.
        let base_url = "https://aoe.example.test".to_string();
        let url = RemoteServeUrl::new(base_url, 8080, None, FunnelReach::Ours);
        let url = Arc::new(url);
        let slow_write = url.write.lock().await;
        let deadline = tokio::time::Instant::now() + lifetime + grace;
        let shutdown = CancellationToken::new();
        let rotation = tokio::spawn(remote_rotation_loop(
            manager.clone(),
            shutdown.clone(),
            Some(url.clone()),
        ));

        tokio::time::sleep(lifetime + stall).await;
        assert!(manager.holds_previous().await, "rotation has happened");
        drop(slow_write);

        // Just before the deadline.
        tokio::time::sleep_until(deadline - Duration::from_secs(1)).await;
        assert!(manager.validate("old_token").await.0);
        assert!(manager.holds_previous().await);

        // Validation and cleanup agree.
        tokio::time::timeout_at(deadline + stall / 2, async {
            while manager.holds_previous().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("previous-token cleanup must run at the validation deadline");
        assert!(!manager.validate("old_token").await.0);

        shutdown.cancel();
        rotation
            .await
            .expect("rotation loop stops before app guard drops");
    }

    #[tokio::test]
    async fn shutdown_sequence_bounds_a_plugin_reap_that_never_finishes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const GRACE: Duration = Duration::from_millis(100);

        // Arming the deadline first must not skip the plugin teardown.
        let shutdown = CancellationToken::new();
        let reaped = Arc::new(AtomicBool::new(false));
        let flag = reaped.clone();
        run_shutdown_sequence(
            &shutdown,
            GRACE,
            async move { flag.store(true, Ordering::SeqCst) },
            || {},
        )
        .await;
        assert!(shutdown.is_cancelled());
        assert!(reaped.load(Ordering::SeqCst));

        // A reap that never finishes is bounded, so the caller still reaches
        // its own cleanup, and the deadline still forces the exit.
        let shutdown = CancellationToken::new();
        let forced = Arc::new(AtomicBool::new(false));
        let flag = forced.clone();
        tokio::time::timeout(
            GRACE * 10,
            run_shutdown_sequence(&shutdown, GRACE, std::future::pending::<()>(), move || {
                flag.store(true, Ordering::SeqCst)
            }),
        )
        .await
        .expect("a hung reap must not block the shutdown sequence");

        for _ in 0..200 {
            if forced.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(forced.load(Ordering::SeqCst));
    }

    /// Advancing before the reap yields delays the watchdog's first poll,
    /// but must not restart the grace window from that poll.
    #[tokio::test(start_paused = true)]
    async fn shutdown_deadline_runs_from_the_cancel_not_the_watchdog_poll() {
        const GRACE: Duration = Duration::from_millis(100);

        let shutdown = CancellationToken::new();
        let (forced_tx, forced_rx) = tokio::sync::oneshot::channel();
        run_shutdown_sequence(
            &shutdown,
            GRACE,
            async { tokio::time::advance(GRACE * 2).await },
            move || {
                let _ = forced_tx.send(());
            },
        )
        .await;
        assert!(shutdown.is_cancelled());
        tokio::time::timeout(GRACE / 2, forced_rx)
            .await
            .expect("watchdog must not start a fresh grace period at its first poll")
            .expect("watchdog must force exit");
    }
}
