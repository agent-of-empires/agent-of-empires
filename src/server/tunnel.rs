//! Public-HTTPS tunnel integration for secure remote access.

use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Manages a public-HTTPS tunnel.
pub struct TunnelHandle {
    /// None for Tailscale (no child process to supervise).
    child: Option<Arc<Mutex<Child>>>,
    pub url: String,
    port: u16,
    kind: TunnelKind,
    cancel: CancellationToken,
    /// Tailscale and Tailnet: whether `/` on the watched port still routes to this daemon.
    funnel: Option<FunnelRoute>,
    /// Tailnet only: removes the route if the handle is dropped without `shutdown`.
    tailnet_route: Option<TailnetRouteGuard>,
}

struct FunnelRoute {
    program: std::ffi::OsString,
    /// The advertised `<machine>.<tailnet>.ts.net`, whose vhost on `https_port` the watcher reads.
    host: String,
    https_port: u16,
    reach: tokio::sync::watch::Sender<FunnelReach>,
}

/// Whether the watched route's `/` still routes to this daemon, as the watcher last read it.
/// A Funnel's healthy state is `Ours`, a `--tailnet` route's is `Tailnet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunnelReach {
    Ours,
    /// `/` routes here but the vhost is not on the public Funnel, so only the tailnet reaches it.
    Tailnet,
    /// A `--tailnet` route that routes here but has Funnel switched on, so the internet reaches it.
    Public,
    /// `/` routes to another server.
    Lost,
    /// The Tailscale status was unreadable 3 times in a row.
    Unknown,
}

impl FunnelReach {
    /// The `serve.funnel` contents, or None when the file is absent (the Funnel is ours).
    pub fn marker(self) -> Option<&'static str> {
        match self {
            Self::Ours => None,
            Self::Tailnet => Some("tailnet\n"),
            Self::Public => Some("public\n"),
            Self::Lost => Some("lost\n"),
            Self::Unknown => Some("unknown\n"),
        }
    }

    /// Reads `serve.funnel`. Only an absent file means ours; one caught mid-write (empty) or
    /// holding anything else is Unknown.
    pub fn from_marker(contents: Option<&str>) -> Self {
        match contents.map(str::trim) {
            None => Self::Ours,
            Some("tailnet") => Self::Tailnet,
            Some("public") => Self::Public,
            Some("lost") => Self::Lost,
            Some(_) => Self::Unknown,
        }
    }
}

#[derive(Clone)]
enum TunnelKind {
    Quick,
    Named {
        tunnel_name: String,
    },
    Tailscale,
    /// A private `tailscale serve` route on :443, removed on shutdown.
    Tailnet,
}

impl TunnelKind {
    /// Cloudflare tunnels set `cf-connecting-ip`; Tailscale Funnel and Serve rewrite
    /// `x-forwarded-for` but pass a caller's `cf-connecting-ip` through.
    fn sets_cf_connecting_ip(&self) -> bool {
        !matches!(self, Self::Tailscale | Self::Tailnet)
    }

    /// Short label for `serve.mode` and the TUI status bar.
    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::Quick | Self::Named { .. } => "tunnel",
            Self::Tailscale => "tailscale",
            Self::Tailnet => "tailnet",
        }
    }
}

impl TunnelHandle {
    pub fn sets_cf_connecting_ip(&self) -> bool {
        self.kind.sets_cf_connecting_ip()
    }

    pub fn mode_label(&self) -> &'static str {
        self.kind.mode_label()
    }

    pub fn is_tailnet(&self) -> bool {
        matches!(self.kind, TunnelKind::Tailnet)
    }

    /// Tailscale and Tailnet: whether `/` on the watched port routes to this daemon, so its URL may be advertised.
    pub fn funnel_reach(&self) -> Option<tokio::sync::watch::Receiver<FunnelReach>> {
        self.funnel.as_ref().map(|route| route.reach.subscribe())
    }

    pub fn is_stable_origin(&self) -> bool {
        // Quick CF tunnels rotate; named CF and Tailscale are stable.
        !matches!(self.kind, TunnelKind::Quick)
    }
}

impl TunnelHandle {
    /// Spawn a quick tunnel (zero-config, random subdomain, no account needed).
    pub async fn spawn_quick(local_port: u16) -> anyhow::Result<Self> {
        let mut child = Command::new("cloudflared")
            .args([
                "tunnel",
                "--url",
                &format!("http://localhost:{}", local_port),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to start cloudflared: {}.\n\
                     Install it: https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/",
                    e
                )
            })?;

        let stderr = child.stderr.take().expect("stderr was piped");
        let mut reader = BufReader::new(stderr).lines();

        let url = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while let Some(line) = reader.next_line().await? {
                if let Some(url) = extract_tunnel_url(&line) {
                    return Ok::<String, anyhow::Error>(url);
                }
            }
            anyhow::bail!("cloudflared exited without providing a tunnel URL")
        })
        .await
        .map_err(|_| anyhow::anyhow!("Timed out waiting for cloudflared tunnel URL (30s)"))??;

        // Drain remaining stderr to prevent pipe buffer deadlock
        tokio::spawn(async move { while let Ok(Some(_)) = reader.next_line().await {} });

        info!(url = %url, "Cloudflare tunnel established");

        Ok(TunnelHandle {
            child: Some(Arc::new(Mutex::new(child))),
            url,
            port: local_port,
            kind: TunnelKind::Quick,
            cancel: CancellationToken::new(),
            funnel: None,
            tailnet_route: None,
        })
    }

    /// Spawn a named tunnel (requires prior `cloudflared tunnel create` and DNS setup).
    pub async fn spawn_named(
        tunnel_name: &str,
        tunnel_url: &str,
        local_port: u16,
    ) -> anyhow::Result<Self> {
        let child = Command::new("cloudflared")
            .args([
                "tunnel",
                "run",
                "--url",
                &format!("http://localhost:{}", local_port),
                tunnel_name,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to start named tunnel '{}': {}.\n\
                     Make sure you have run `cloudflared tunnel create {}` first.",
                    tunnel_name,
                    e,
                    tunnel_name
                )
            })?;

        // Give cloudflared a moment to connect
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        let domain = tunnel_url
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        if domain.is_empty()
            || domain.contains(' ')
            || domain.contains('/')
            || !domain.contains('.')
        {
            return Err(anyhow::anyhow!(
                "Invalid tunnel URL '{}'. Expected a domain like 'aoe.example.com'.",
                tunnel_url
            ));
        }

        let url = format!("https://{}", domain);

        info!(url = %url, tunnel = %tunnel_name, "Named Cloudflare tunnel started");

        Ok(TunnelHandle {
            child: Some(Arc::new(Mutex::new(child))),
            url,
            port: local_port,
            kind: TunnelKind::Named {
                tunnel_name: tunnel_name.to_string(),
            },
            cancel: CancellationToken::new(),
            funnel: None,
            tailnet_route: None,
        })
    }

    /// Configure Tailscale Funnel on `https_port` for the local port and return a handle carrying
    /// the stable `https://<host>.<tailnet>.ts.net` URL, with the port when it isn't 443.
    pub async fn spawn_tailscale(local_port: u16, https_port: u16) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let home =
            dirs::home_dir().context("couldn't find the home directory for the Funnel lock")?;
        let lock = funnel_lock_path(&home);
        Self::spawn_tailscale_with(
            std::ffi::OsStr::new("tailscale"),
            &lock,
            local_port,
            https_port,
            backend_accepts,
        )
        .await
    }

    /// `is_live` says whether a loopback backend accepts connections; tests pass a fake.
    async fn spawn_tailscale_with<F: std::future::Future<Output = bool>>(
        program: &std::ffi::OsStr,
        lock: &std::path::Path,
        local_port: u16,
        https_port: u16,
        is_live: impl Fn(String) -> F,
    ) -> anyhow::Result<Self> {
        // Hard cap on each tailscale command so we never wedge if tailscale pops an
        // interactive prompt (HTTPS-certs consent, Funnel-not-enabled-in-ACL, node not
        // signed in).
        const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
        debug!(
            local_port = local_port,
            timeout_s = STEP_TIMEOUT.as_secs(),
            "tailscale: spawn_tailscale starting"
        );

        // Pre-flight 1.
        let caps = check_funnel_port(program, https_port).await?;

        // Held until this start succeeds or its reset ends; the guard owns it, so it's released
        // after the guard's own `off`. Another aoe daemon can't activate in between.
        let funnel_lock = lock_funnel_starts(lock).await?;

        // Pre-flight 2.
        let preflight =
            inspect_existing_funnel(program, local_port, https_port, &caps, is_live).await;
        if let FunnelPreflight::Refuse(why) = &preflight {
            anyhow::bail!("{why}");
        }

        // Single-command Funnel (Tailscale 1.52+).
        let https_arg = format!("--https={https_port}");
        let funnel_arg = local_port.to_string();
        let funnel_args = ["funnel", "--bg", "--yes", &https_arg, &funnel_arg];
        info!(
            "Running `tailscale funnel --bg --yes {https_arg} {local_port}` (first-time HTTPS cert provisioning can take 30-60s)"
        );

        // If the port had nothing on it before, everything there from now on is this start's: a
        // start that fails or is cancelled turns it back off, even while `--bg` is still running
        // (it may already have applied the config), so no Funnel is left pointing at a port
        // nothing serves. A public Funnel that was already there (the user's own, or a sibling
        // path) keeps its other routes; only `/` changes.
        let mut guard = FunnelStartGuard::new(
            program,
            local_port,
            https_port,
            preflight == FunnelPreflight::Unused,
            funnel_lock,
        );

        let child = Command::new(program)
            .args(funnel_args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                // `--bg` never ran, so there's nothing to turn off.
                guard.disarm();
                anyhow::bail!("failed to run tailscale funnel: {e}");
            }
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Spawn drain tasks for both streams.
        let (activation_tx, mut activation_rx) = tokio::sync::oneshot::channel::<String>();
        let activation_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(activation_tx)));
        if let Some(stderr) = stderr {
            let activation_tx = activation_tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    info!(source = "tailscale funnel", "{}", line);
                    if let Some(url) = extract_funnel_activation_url(&line) {
                        if let Some(tx) = activation_tx.lock().ok().and_then(|mut g| g.take()) {
                            let _ = tx.send(url);
                        }
                    }
                }
            });
        }
        if let Some(stdout) = stdout {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!(source = "tailscale funnel stdout", "{}", line);
                }
            });
        }

        let status = tokio::select! {
            biased;
            maybe_url = &mut activation_rx => {
                // Tailscale told us exactly how to fix this.
                let _ = child.kill().await;
                let detail = match maybe_url {
                    Ok(url) => format!(
                        "Enable it here (the link is specific to this node):\n  {url}"
                    ),
                    Err(_) => "Enable it from your tailnet admin console under \
                              Settings > Features > Funnel.".to_string(),
                };
                let e = anyhow::anyhow!(
                    "Tailscale Funnel is not enabled for this tailnet.\n\n\
                     {detail}\n\n\
                     After enabling, re-run `aoe serve --remote`. \
                     Or pass --no-tailscale to use Cloudflare instead."
                );
                return Err(guard.fail(e).await);
            }
            // `--bg` may have applied the config before it failed, so these exits go through
            // `fail()` too, and the error says what was left on.
            res = tokio::time::timeout(STEP_TIMEOUT, child.wait()) => match res {
                Ok(Ok(status)) => status,
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    let e = anyhow::anyhow!("failed to wait on tailscale funnel: {e}");
                    return Err(guard.fail(e).await);
                }
                Err(_) => {
                    // Stop it first, so it can't change the Funnel port while the reset reads it.
                    let _ = child.kill().await;
                    let e = anyhow::anyhow!(
                        "tailscale funnel timed out after {}s; your node may not have \
                         HTTPS certs enabled or Funnel may not be enabled in your tailnet \
                         ACL. Run `AGENT_OF_EMPIRES_DEBUG=1 aoe serve --remote` and \
                         check debug.log for the live output, or try \
                         `tailscale funnel --bg --yes --https={} {}` manually, or pass \
                         --no-tailscale to skip.",
                        STEP_TIMEOUT.as_secs(),
                        https_port,
                        local_port
                    );
                    return Err(guard.fail(e).await);
                }
            },
        };

        info!(
            "`tailscale funnel` exited with status {:?} ({})",
            status.code(),
            if status.success() { "ok" } else { "error" }
        );
        if !status.success() {
            let e = anyhow::anyhow!(
                "tailscale funnel exited with status {:?}. Confirm Funnel is enabled \
                 in your tailnet ACL (https://login.tailscale.com/admin/acls/file) \
                 and HTTPS is enabled on the node. Run with \
                 AGENT_OF_EMPIRES_DEBUG=1 to see the full stderr stream.",
                status.code()
            );
            return Err(guard.fail(e).await);
        }

        // Read the stable funnel URL from `tailscale status`.
        info!("Reading stable URL from `tailscale status --json`...");
        let host = match tokio::time::timeout(STEP_TIMEOUT, tailscale_funnel_host(program)).await {
            Ok(Ok(host)) => host,
            Ok(Err(e)) => return Err(guard.fail(e).await),
            Err(_) => {
                let e = anyhow::anyhow!(
                    "tailscale status timed out after {}s",
                    STEP_TIMEOUT.as_secs()
                );
                return Err(guard.fail(e).await);
            }
        };
        guard.disarm();
        let url = funnel_url(&host, https_port);
        info!(url = %url, "Tailscale Funnel established");

        Ok(TunnelHandle {
            child: None,
            url,
            port: local_port,
            kind: TunnelKind::Tailscale,
            cancel: CancellationToken::new(),
            funnel: Some(FunnelRoute {
                program: program.to_owned(),
                host,
                https_port,
                reach: tokio::sync::watch::Sender::new(FunnelReach::Ours),
            }),
            tailnet_route: None,
        })
    }

    /// Serve the local port at `https://<machine>.<tailnet>.ts.net` through `tailscale serve`, reachable
    /// only inside the tailnet. Refuses unless :443 has no Serve or Funnel config at all.
    pub async fn spawn_tailnet(local_port: u16) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let home =
            dirs::home_dir().context("couldn't find the home directory for the Funnel lock")?;
        Self::spawn_tailnet_with(
            std::ffi::OsStr::new("tailscale"),
            &funnel_lock_path(&home),
            local_port,
        )
        .await
    }

    async fn spawn_tailnet_with(
        program: &std::ffi::OsStr,
        lock: &std::path::Path,
        local_port: u16,
    ) -> anyhow::Result<Self> {
        const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
        let host = tokio::time::timeout(STEP_TIMEOUT, tailscale_funnel_host(program))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "tailscale status timed out after {}s",
                    STEP_TIMEOUT.as_secs()
                )
            })??;

        // Held until this start finishes; declared before the guard so a failed start removes its route first.
        let _lock = lock_funnel_starts(lock).await?;
        let status = Command::new(program)
            .args(["serve", "status", "--json"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let status = tokio::time::timeout(FUNNEL_STATUS_TIMEOUT, status).await;
        if let Some(why) = tailnet_port_refusal(status.ok().and_then(|r| r.ok()).as_ref()) {
            anyhow::bail!("{why}");
        }

        let target = format!("http://127.0.0.1:{local_port}");
        info!("Running `tailscale serve --bg --https={TAILNET_HTTPS_PORT} {target}`");
        // Port 443 was empty, so a start that fails or is cancelled removes whatever it left there.
        // The guard then moves into the handle, so a later startup failure removes it too.
        let mut guard = TailnetRouteGuard {
            program: program.to_owned(),
            port: local_port,
            vhost: format!("{host}:{TAILNET_HTTPS_PORT}"),
            armed: true,
        };
        let serve = Command::new(program)
            .args([
                "serve",
                "--bg",
                &format!("--https={TAILNET_HTTPS_PORT}"),
                &target,
            ])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let error = match tokio::time::timeout(STEP_TIMEOUT, serve).await {
            Ok(Ok(out)) if out.status.success() => None,
            Ok(Ok(out)) => Some(anyhow::anyhow!(
                "tailscale serve exited with status {:?}: {}. Confirm HTTPS certificates are \
                 enabled for your tailnet (https://login.tailscale.com/admin/dns).",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Ok(Err(e)) => Some(anyhow::anyhow!("failed to run tailscale serve: {e}")),
            Err(_) => Some(anyhow::anyhow!(
                "tailscale serve timed out after {}s; Tailscale Serve or HTTPS certificates may \
                 not be enabled for your tailnet. Run `tailscale serve --bg --https={TAILNET_HTTPS_PORT} \
                 {target}` manually to see its prompt.",
                STEP_TIMEOUT.as_secs()
            )),
        };
        if let Some(error) = error {
            return Err(guard.fail(error).await);
        }
        let url = format!("https://{host}");
        info!(url = %url, "Tailnet route established");

        Ok(TunnelHandle {
            child: None,
            url,
            port: local_port,
            kind: TunnelKind::Tailnet,
            cancel: CancellationToken::new(),
            funnel: Some(FunnelRoute {
                program: program.to_owned(),
                host,
                https_port: TAILNET_HTTPS_PORT,
                reach: tokio::sync::watch::Sender::new(FunnelReach::Tailnet),
            }),
            tailnet_route: Some(guard),
        })
    }

    /// Gracefully shut down the tunnel process.
    #[tracing::instrument(target = "serve.tunnel", skip_all)]
    pub async fn shutdown(self) {
        self.cancel.cancel();
        // Brief yield to let the monitor task observe cancellation
        tokio::task::yield_now().await;

        if let Some(mut route) = self.tailnet_route {
            match route.remove().await {
                Ok(true) => tracing::info!(target: "serve.tunnel", "Removed the tailnet route"),
                Ok(false) => tracing::warn!(
                    target: "serve.tunnel",
                    "The tailnet route on :443 is no longer this daemon's, so it was left in place"
                ),
                Err(why) => tracing::warn!(
                    target: "serve.tunnel",
                    %why,
                    "Couldn't remove the tailnet route; run `tailscale serve --https=443 off`"
                ),
            }
            return;
        }

        let Some(child_arc) = self.child else {
            tracing::info!(target: "serve.tunnel", "Tailscale Funnel handle released (Funnel config left in place)");
            return;
        };
        let mut child = child_arc.lock().await;
        if let Some(id) = child.id() {
            tracing::info!(target: "serve.tunnel", pid = id, "sending SIGTERM to cloudflared");
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(id as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
        match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
            Ok(_) => tracing::info!(target: "serve.tunnel", "Cloudflare tunnel stopped cleanly"),
            Err(_) => {
                tracing::warn!(target: "serve.tunnel", "Cloudflare tunnel did not stop in 5s, killing");
                let _ = child.kill().await;
            }
        }
    }

    /// Spawn a background task that monitors tunnel health and attempts one restart, or for
    /// Tailscale and Tailnet, watches that `/` on the watched port still routes here.
    pub fn spawn_health_monitor(&self) {
        if let Some(route) = &self.funnel {
            let (host, port, https_port) = (route.host.clone(), self.port, route.https_port);
            let watch = if self.is_tailnet() {
                RouteWatch::Serve
            } else {
                RouteWatch::Funnel
            };
            tokio::spawn(watch_reach(
                route.program.clone(),
                watch,
                https_port,
                watch.interval(),
                move |status| match watch {
                    RouteWatch::Funnel => root_is_ours(status, &host, port, https_port),
                    RouteWatch::Serve => tailnet_reach(status, &host, port),
                },
                route.reach.clone(),
                self.cancel.clone(),
            ));
            return;
        }
        let Some(child_arc) = self.child.as_ref() else {
            return;
        };
        let child = Arc::clone(child_arc);
        let kind = self.kind.clone();
        let port = self.port;
        let cancel = self.cancel.clone();

        tokio::spawn(async move {
            let mut has_restarted = false;
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
                }

                // Read try_wait under the lock, then drop the guard before any await.
                let exit_status = {
                    let mut child_guard = child.lock().await;
                    match child_guard.try_wait() {
                        Ok(Some(status)) => Some(status),
                        Ok(None) => None,
                        Err(e) => {
                            warn!("Error checking tunnel status: {}", e);
                            None
                        }
                    }
                };

                let Some(status) = exit_status else {
                    continue;
                };

                if has_restarted {
                    error!(
                        "Cloudflare tunnel exited again ({}). \
                         Remote access is unavailable. \
                         Restart with `aoe serve --remote`.",
                        status
                    );
                    return;
                }

                warn!(
                    "Cloudflare tunnel exited unexpectedly ({}). Attempting restart...",
                    status
                );

                let restart_result = tokio::select! {
                    _ = cancel.cancelled() => return,
                    r = restart_tunnel(&kind, port) => r,
                };

                match restart_result {
                    Ok(new_child) => {
                        // Re-acquire the lock just long enough to install the replacement
                        // child.
                        *child.lock().await = new_child;
                        has_restarted = true;
                        info!("Cloudflare tunnel restarted successfully");
                    }
                    Err(e) => {
                        error!(
                            "Failed to restart tunnel: {}. \
                             Remote access is unavailable.",
                            e
                        );
                        return;
                    }
                }
            }
        });
    }
}

async fn restart_tunnel(kind: &TunnelKind, port: u16) -> anyhow::Result<Child> {
    match kind {
        TunnelKind::Quick => {
            let child = Command::new("cloudflared")
                .args(["tunnel", "--url", &format!("http://localhost:{}", port)])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            Ok(child)
        }
        TunnelKind::Named { tunnel_name } => {
            let child = Command::new("cloudflared")
                .args([
                    "tunnel",
                    "run",
                    "--url",
                    &format!("http://localhost:{}", port),
                    tunnel_name,
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            Ok(child)
        }
        TunnelKind::Tailscale | TunnelKind::Tailnet => {
            // Unreachable in practice.
            anyhow::bail!("restart_tunnel called for Tailscale; no child process exists")
        }
    }
}

/// What probing the local `tailscale` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailscaleProbe {
    /// On PATH, and the daemon is running and signed in.
    Available,
    /// Missing, or it answered that it isn't usable.
    Unavailable,
    /// A probe didn't answer in time, so it may still be a healthy but slow Tailscale.
    TimedOut,
}

impl TailscaleProbe {
    /// Whether to start Tailscale Funnel. A timeout fails closed rather than silently picking a
    /// Cloudflare quick tunnel, whose rotating URL breaks installed PWAs.
    pub fn use_funnel(self) -> anyhow::Result<bool> {
        match self {
            Self::Available => Ok(true),
            Self::Unavailable => Ok(false),
            Self::TimedOut => anyhow::bail!(
                "`tailscale` didn't answer within {}s, so aoe couldn't tell whether to use \
                 Tailscale Funnel. Re-run `aoe serve --remote` once Tailscale responds, or pass \
                 `--no-tailscale` to use Cloudflare intentionally (quick-tunnel URL rotates on \
                 restart).",
                PROBE_TIMEOUT.as_secs()
            ),
        }
    }
}

/// Whether tunnel selection skips Tailscale: `--no-tailscale`, or a named Cloudflare tunnel
/// (name and URL both set), makes the probe's answer irrelevant.
pub fn skips_tailscale(
    no_tailscale: bool,
    tunnel_name: Option<&str>,
    tunnel_url: Option<&str>,
) -> bool {
    no_tailscale || (tunnel_name.is_some() && tunnel_url.is_some())
}

/// Probe whether `tailscale` is on PATH and its daemon is running and signed in.
pub async fn tailscale_probe() -> TailscaleProbe {
    tailscale_probe_with(std::ffi::OsStr::new("tailscale"), PROBE_TIMEOUT).await
}

async fn tailscale_probe_with(
    program: &std::ffi::OsStr,
    timeout: std::time::Duration,
) -> TailscaleProbe {
    // Each probe is bounded so a wedged `tailscale` reads as `TimedOut` at once, which fails the
    // start, instead of holding tunnel selection until the startup deadline; dropping one kills
    // its child.
    let probe = |arg: &'static str| async move {
        let output = Command::new(program).arg(arg).kill_on_drop(true).output();
        match tokio::time::timeout(timeout, output).await {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "`tailscale {arg}` timed out after {:.1}s",
                    timeout.as_secs_f32()
                ),
            )),
        }
    };
    // Cheapest possible check first.
    let version = probe("--version").await;
    match &version {
        Ok(o) => debug!(
            exit = ?o.status.code(),
            success = o.status.success(),
            stdout = %String::from_utf8_lossy(&o.stdout).trim(),
            stderr = %String::from_utf8_lossy(&o.stderr).trim(),
            "tailscale_available: `tailscale --version` returned"
        ),
        Err(e) => debug!(error = %e, "tailscale_available: `tailscale --version` spawn failed"),
    }
    let out = match version {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return TailscaleProbe::TimedOut,
        Err(_) => return TailscaleProbe::Unavailable,
    };
    if !out.status.success() {
        return TailscaleProbe::Unavailable;
    }
    // Then confirm the daemon is running and signed in.
    let status = probe("status").await;
    match &status {
        Ok(o) => debug!(
            exit = ?o.status.code(),
            success = o.status.success(),
            stderr = %String::from_utf8_lossy(&o.stderr).trim(),
            "tailscale_available: `tailscale status` returned"
        ),
        Err(e) => debug!(error = %e, "tailscale_available: `tailscale status` spawn failed"),
    }
    match status {
        Ok(out) if out.status.success() => TailscaleProbe::Available,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => TailscaleProbe::TimedOut,
        _ => TailscaleProbe::Unavailable,
    }
}

/// The `tailscale funnel` arguments that turn off the Funnel on `https_port`. Without
/// `--set-path` this removes every path on that port, so it only runs when the pre-flight found
/// the port unused; `tailscale funnel reset` would clear every port.
pub(crate) fn funnel_off_args(https_port: u16) -> [String; 3] {
    [
        "funnel".into(),
        format!("--https={https_port}"),
        "off".into(),
    ]
}

/// Whether a `tailscale funnel status` key (`443`, or `<host>:443`) is on `https_port`.
fn on_port(key: &str, https_port: u16) -> bool {
    key.rsplit_once(':').map_or(key, |(_, port)| port) == https_port.to_string()
}

/// The public URL of a Funnel on `https_port`.
fn funnel_url(host: &str, https_port: u16) -> String {
    if https_port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{https_port}")
    }
}
/// The lock that serializes Tailscale starts across aoe daemons. It sits in the home directory, not
/// beside an app dir: a release and a debug build may resolve different app-dir layouts (legacy
/// `~/.agent-of-empires` next to an XDG `agent-of-empires-dev`), and must still share it.
fn funnel_lock_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".agent-of-empires-tailscale-funnel.lock")
}

/// How long to wait for another aoe daemon's Tailscale start. Below the 90 s deadline on the whole
/// tunnel start, so this error (with its `--no-tailscale` hint) is the one the user sees.
const FUNNEL_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Lock paths a start has found held by another, so a test can wait until one is really blocked.
#[cfg(test)]
static CONTENDED_FUNNEL_LOCKS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

/// Wait, bounded and cancellable, for the cross-daemon Funnel lock.
async fn lock_funnel_starts(path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    use anyhow::Context as _;
    use fs2::FileExt as _;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| {
            format!(
                "couldn't open {}, which aoe locks while starting Tailscale Funnel; check that the \
                 home directory is writable, or pass --no-tailscale to use Cloudflare.",
                path.display()
            )
        })?;
    let deadline = tokio::time::Instant::now() + FUNNEL_LOCK_WAIT;
    let mut logged = false;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == fs2::lock_contended_error().kind() => {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "another aoe daemon has been starting Tailscale Funnel for over {}s; \
                         try again once it finishes, or pass --no-tailscale to use Cloudflare.",
                        FUNNEL_LOCK_WAIT.as_secs()
                    );
                }
                if !std::mem::replace(&mut logged, true) {
                    info!(
                        target: "serve.tunnel",
                        "Waiting for another aoe daemon's Tailscale Funnel start to finish"
                    );
                    #[cfg(test)]
                    CONTENDED_FUNNEL_LOCKS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(path.to_owned());
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("couldn't lock {}", path.display())),
        }
    }
}

/// How long turning the Funnel back off may take.
pub(crate) const FUNNEL_OFF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Turns off the Funnel a Tailscale start switched on, unless the start finishes.
/// Every error return after `--bg` starts awaits [`Self::fail`]; `Drop` covers a start that was
/// cancelled, and any other early return.
struct FunnelStartGuard {
    program: std::ffi::OsString,
    port: u16,
    https_port: u16,
    armed: bool,
    /// The cross-daemon Funnel lock; a field, so it's released only after `Drop::drop` runs.
    _lock: std::fs::File,
}

/// Why a reset left the Funnel on.
enum ResetFailure {
    /// The Funnel port may no longer be this start's, so turning it off could remove someone else's.
    Skipped(&'static str),
    /// `off` itself failed.
    Failed(String),
}

/// Whether the Funnel port still holds only what this start installed, read just before turning it off.
#[derive(Debug, PartialEq, Eq)]
enum FunnelOwnership {
    /// Only `/` to this start's port: this start's to turn off.
    Ours,
    /// Nothing on the Funnel port, so there's nothing to turn off.
    Gone,
    /// Something else is on the Funnel port now, such as another aoe daemon's start that succeeded since.
    Changed,
    /// The status couldn't be read or parsed.
    Unknown,
}

/// The ownership a `tailscale funnel status --json` run shows for `port`.
fn funnel_ownership(
    status: Option<&std::process::Output>,
    port: u16,
    https_port: u16,
) -> FunnelOwnership {
    let Some(parsed) = status
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
    else {
        return FunnelOwnership::Unknown;
    };
    let on_https = |key: &str| on_port(key, https_port);
    let ours = format!("127.0.0.1:{port}");
    let mut routes = 0;
    for (vhost, cfg) in parsed
        .get("Web")
        .and_then(|w| w.as_object())
        .into_iter()
        .flatten()
    {
        if !on_https(vhost) {
            continue;
        }
        for (path, handler) in cfg
            .get("Handlers")
            .and_then(|h| h.as_object())
            .into_iter()
            .flatten()
        {
            let proxy = handler
                .get("Proxy")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let authority = proxy.split_once("://").map_or(proxy, |(_, rest)| rest);
            if path != "/" || authority.split(['/', '?', '#']).next() != Some(ours.as_str()) {
                return FunnelOwnership::Changed;
            }
            routes += 1;
        }
    }
    match (routes, config_on_port(&parsed, https_port)) {
        (1, _) => FunnelOwnership::Ours,
        (0, false) => FunnelOwnership::Gone,
        _ => FunnelOwnership::Changed,
    }
}

/// The skip reason for an ownership that isn't this start's, or None to go ahead.
fn skip_reason(ownership: &FunnelOwnership) -> Option<&'static str> {
    match ownership {
        FunnelOwnership::Ours | FunnelOwnership::Gone => None,
        FunnelOwnership::Changed => Some(
            "The Funnel port changed after this start turned Tailscale Funnel on (another aoe \
             daemon may have started since), so it wasn't turned off",
        ),
        FunnelOwnership::Unknown => Some(
            "Couldn't read `tailscale funnel status` to confirm the Funnel was still this start's, \
             so it wasn't turned off",
        ),
    }
}

impl FunnelStartGuard {
    fn new(
        program: &std::ffi::OsStr,
        port: u16,
        https_port: u16,
        armed: bool,
        lock: std::fs::File,
    ) -> Self {
        Self {
            program: program.to_owned(),
            port,
            https_port,
            armed,
            _lock: lock,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    /// The start failed after `--bg`. Turn the Funnel back off if it's this start's, and say in
    /// the error what was left on, since the user may still have a public Funnel.
    async fn fail(&mut self, error: anyhow::Error) -> anyhow::Error {
        if !self.armed {
            return anyhow::anyhow!(
                "{error:#}. Port {} was already a public Tailscale Funnel before this start, so \
                 it wasn't turned off and may still route `/` to this port; check `tailscale \
                 funnel status`",
                self.https_port
            );
        }
        match self.reset().await {
            Ok(()) => error,
            Err(ResetFailure::Skipped(why)) => {
                anyhow::anyhow!("{error:#}. {why}; check `tailscale funnel status`")
            }
            Err(ResetFailure::Failed(why)) => anyhow::anyhow!(
                "{error:#}. Couldn't turn the Tailscale Funnel back off ({why}); run \
                 `tailscale funnel --https={} off`",
                self.https_port
            ),
        }
    }

    /// Turn the Funnel back off and wait for it, bounded; the Daemon may exit right after.
    /// It's turned off only if the Funnel port still holds just this start's route, read right before.
    async fn reset(&mut self) -> Result<(), ResetFailure> {
        if !self.armed {
            return Ok(());
        }
        let status = Command::new(&self.program)
            .args(["funnel", "status", "--json"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let status = tokio::time::timeout(FUNNEL_OFF_TIMEOUT, status).await;
        let ownership = funnel_ownership(
            status.ok().and_then(|r| r.ok()).as_ref(),
            self.port,
            self.https_port,
        );
        if ownership != FunnelOwnership::Ours {
            self.armed = false;
            return match skip_reason(&ownership) {
                None => Ok(()),
                Some(why) => {
                    warn!(target: "serve.tunnel", ?ownership, "Left the Tailscale Funnel on: {why}");
                    Err(ResetFailure::Skipped(why))
                }
            };
        }
        let off = Command::new(&self.program)
            .args(funnel_off_args(self.https_port))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let result = tokio::time::timeout(FUNNEL_OFF_TIMEOUT, off).await;
        // Disarm only now: a start cancelled mid-reset kills `off`, so Drop must send it again.
        self.armed = false;
        let why = match result {
            Ok(Ok(out)) if out.status.success() => {
                info!(target: "serve.tunnel", "Turned off the Tailscale Funnel this start switched on");
                return Ok(());
            }
            Ok(Ok(out)) => format!(
                "exit {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("timed out after {}s", FUNNEL_OFF_TIMEOUT.as_secs()),
        };
        warn!(target: "serve.tunnel", %why, "Couldn't turn off the Tailscale Funnel this start switched on");
        Err(ResetFailure::Failed(why))
    }
}

impl Drop for FunnelStartGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Cancelled mid-start: there's no task to await in, so block here, bounded and reaped
        // by `run_with_timeout`. A detached thread could die with the Daemon before it ran.
        let run = |args: &[String]| {
            crate::process::run_with_timeout(
                std::process::Command::new(&self.program)
                    .args(args)
                    .stdin(std::process::Stdio::null()),
                FUNNEL_OFF_TIMEOUT,
            )
        };
        let status = run(&["funnel".into(), "status".into(), "--json".into()])
            .ok()
            .flatten();
        let ownership = funnel_ownership(status.as_ref(), self.port, self.https_port);
        if ownership != FunnelOwnership::Ours {
            if let Some(why) = skip_reason(&ownership) {
                warn!(
                    target: "serve.tunnel",
                    ?ownership,
                    "Left the Tailscale Funnel on after a cancelled start: {why}"
                );
            }
            return;
        }
        match run(&funnel_off_args(self.https_port)) {
            Ok(Some(out)) if out.status.success() => {
                info!(target: "serve.tunnel", "Turned off the Tailscale Funnel a cancelled start switched on")
            }
            other => warn!(
                target: "serve.tunnel",
                ?other,
                "Couldn't turn off the Tailscale Funnel a cancelled start switched on"
            ),
        }
    }
}

/// The HTTPS port `--tailnet` serves on.
const TAILNET_HTTPS_PORT: u16 = 443;

/// Why a start must not touch :443, from `tailscale serve status --json`: any Serve, Funnel or
/// foreground config there, or a status that can't be read.
fn tailnet_port_refusal(status: Option<&std::process::Output>) -> Option<String> {
    let Some(parsed) = status
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
    else {
        return Some(
            "couldn't read `tailscale serve status --json`, so aoe can't tell whether starting \
             would replace something on port 443. Check `tailscale serve status`."
                .into(),
        );
    };
    (config_on_port(&parsed, TAILNET_HTTPS_PORT) || foreground_on_port(&parsed, TAILNET_HTTPS_PORT))
        .then(|| {
            "port 443 on this node already has Tailscale Serve or Funnel config, which --tailnet \
             won't replace. Check `tailscale serve status`; if a crashed aoe left it, run \
             `tailscale serve --https=443 off`."
                .into()
        })
}

/// Whether :443 holds only this daemon's private route: one `/` proxy on exactly `vhost` to
/// exactly `http://127.0.0.1:<port>` (one trailing `/` allowed), no Funnel.
fn tailnet_route_is_ours(status: Option<&std::process::Output>, port: u16, vhost: &str) -> bool {
    let Some(parsed) =
        status.and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())
    else {
        return false;
    };
    let public = parsed
        .get("AllowFunnel")
        .and_then(|v| v.as_object())
        .is_some_and(|m| {
            m.iter()
                .any(|(k, v)| on_port(k, TAILNET_HTTPS_PORT) && v.as_bool() == Some(true))
        });
    let target = format!("http://127.0.0.1:{port}");
    let proxy_is_exact = parsed
        .get("Web")
        .and_then(|w| w.as_object())
        .into_iter()
        .flatten()
        .filter(|(key, _)| on_port(key, TAILNET_HTTPS_PORT))
        .all(|(key, cfg)| {
            key == vhost
                && cfg
                    .pointer("/Handlers/~1/Proxy")
                    .and_then(|p| p.as_str())
                    .is_some_and(|proxy| proxy.strip_suffix('/').unwrap_or(proxy) == target)
        });
    !public
        && proxy_is_exact
        && funnel_ownership(status, port, TAILNET_HTTPS_PORT) == FunnelOwnership::Ours
}

/// One shared budget for reading the status and turning the route off. It must stay under the
/// plugin reap window of the daemon's shutdown grace (4s of 5s), or a forced exit cuts the
/// removal short.
const TAILNET_REMOVE_BUDGET: std::time::Duration = std::time::Duration::from_millis(3500);

/// Turns off the :443 route when it is still this daemon's. Ok(false) means it was left alone;
/// Err includes a status that can't be read or parsed, since the route's owner is then unknown, and a
/// `budget` spent before the route is off.
/// Blocking and bounded, so `Drop` can use it.
fn remove_tailnet_route(
    program: &std::ffi::OsStr,
    port: u16,
    vhost: &str,
    budget: std::time::Duration,
) -> Result<bool, String> {
    let deadline = std::time::Instant::now() + budget;
    let run = |args: &[&str]| {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        crate::process::run_with_timeout(
            std::process::Command::new(program)
                .args(args)
                .stdin(std::process::Stdio::null()),
            left,
        )
    };
    let status = match run(&["serve", "status", "--json"]) {
        Ok(Some(out)) if out.status.success() => out,
        Ok(Some(out)) => return Err(format!("serve status exited {:?}", out.status.code())),
        Ok(None) => return Err("serve status timed out".into()),
        Err(e) => return Err(e.to_string()),
    };
    if serde_json::from_slice::<serde_json::Value>(&status.stdout).is_err() {
        return Err("serve status was not valid JSON".into());
    }
    if !tailnet_route_is_ours(Some(&status), port, vhost) {
        return Ok(false);
    }
    match run(&["serve", &format!("--https={TAILNET_HTTPS_PORT}"), "off"]) {
        Ok(Some(out)) if out.status.success() => Ok(true),
        Ok(Some(out)) => Err(format!(
            "exit {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(None) => Err(format!("timed out after {}ms", budget.as_millis())),
        Err(e) => Err(e.to_string()),
    }
}

/// Removes the route `--tailnet` added unless `remove` or `fail` already did. It lives in the
/// `TunnelHandle`, so any start that fails or is cancelled after the route exists, and a handle
/// dropped without `shutdown`, take the route down through `Drop`.
struct TailnetRouteGuard {
    program: std::ffi::OsString,
    port: u16,
    /// The `host:443` key our route was created under; a route on another vhost is not ours.
    vhost: String,
    armed: bool,
}

impl TailnetRouteGuard {
    /// Disarms, then removes the route if it is still this daemon's; see `remove_tailnet_route`.
    async fn remove(&mut self) -> Result<bool, String> {
        self.armed = false;
        let (program, port, vhost) = (self.program.clone(), self.port, self.vhost.clone());
        tokio::task::spawn_blocking(move || {
            remove_tailnet_route(&program, port, &vhost, TAILNET_REMOVE_BUDGET)
        })
        .await
        .unwrap_or_else(|e| Err(format!("removal task failed: {e}")))
    }

    async fn fail(&mut self, error: anyhow::Error) -> anyhow::Error {
        match self.remove().await {
            Err(why) => anyhow::anyhow!(
                "{error:#}. Couldn't remove the tailnet route ({why}); run `tailscale serve \
                 --https=443 off`"
            ),
            Ok(_) => error,
        }
    }
}

impl Drop for TailnetRouteGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Err(why) =
                remove_tailnet_route(&self.program, self.port, &self.vhost, TAILNET_REMOVE_BUDGET)
            {
                warn!(target: "serve.tunnel", %why, "Couldn't remove the tailnet route on drop; run `tailscale serve --https=443 off`");
            }
        }
    }
}

/// What `tailscale funnel status --json` says about the Funnel port before a start.
#[derive(Debug, PartialEq, Eq)]
enum FunnelPreflight {
    /// Nothing on the Funnel port, so everything there after `--bg` is this start's to turn off.
    Unused,
    /// Already a public Funnel, to loopback backends only: `--bg` sets `/` and the rest stays.
    PublicLoopback,
    /// Starting would replace or expose something this start couldn't put back.
    Refuse(String),
}

/// The refusal for a status that couldn't be read: it can't show what `--bg` would change.
fn unreadable_funnel_status(https_port: u16) -> FunnelPreflight {
    FunnelPreflight::Refuse(format!(
        "couldn't read `tailscale funnel status --json`, so aoe can't tell whether starting \
         Funnel would replace or expose something on port {https_port}. Check `tailscale funnel \
         status`, or pass --no-tailscale to use Cloudflare."
    ))
}

/// Clears every path on one port and leaves the others; `tailscale funnel reset` clears every port.
pub(crate) fn funnel_off_command(https_port: u16) -> String {
    format!("tailscale {}", funnel_off_args(https_port).join(" "))
}

/// The refusal for a handler on the Funnel port this start must not replace.
fn conflicting_funnel(existing: String, https_port: u16) -> FunnelPreflight {
    FunnelPreflight::Refuse(format!(
        "port {https_port} is already configured on this node for a different backend \
         ({existing}). Run `{off}` to clear that port's config, or pass --no-tailscale to use \
         Cloudflare.",
        off = funnel_off_command(https_port)
    ))
}

/// The refusal for a live server behind `/` on the Funnel port that isn't this daemon.
fn live_funnel_backend(proxy: &str, https_port: u16) -> FunnelPreflight {
    FunnelPreflight::Refuse(format!(
        "port {https_port}'s Tailscale Funnel serves another running server ({proxy}), such as \
         another user's aoe daemon, so aoe won't take it over. Stop that server, run `{off}` to \
         clear that port's config, or pass --no-tailscale to use Cloudflare.",
        off = funnel_off_command(https_port)
    ))
}

/// Probe `tailscale funnel status --json` to see if `https_port` is already configured.
async fn inspect_existing_funnel<F: std::future::Future<Output = bool>>(
    program: &std::ffi::OsStr,
    local_port: u16,
    https_port: u16,
    caps: &[String],
    is_live: impl Fn(String) -> F,
) -> FunnelPreflight {
    let out = Command::new(program)
        .args(["funnel", "status", "--json"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await;
    let Ok(out) = out else {
        return unreadable_funnel_status(https_port);
    };
    if !out.status.success() {
        debug!(
            target: "serve.tunnel",
            exit = ?out.status.code(),
            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
            "inspect_existing_funnel: `tailscale funnel status --json` non-zero; state unknown"
        );
        return unreadable_funnel_status(https_port);
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(e) => {
            debug!(target: "serve.tunnel", error = %e, "inspect_existing_funnel: JSON parse failed; state unknown");
            return unreadable_funnel_status(https_port);
        }
    };

    let mut live = std::collections::HashSet::new();
    for proxy in root_proxies(&parsed, https_port) {
        if let Some(addr) = loopback_addr(proxy) {
            if is_live(format!("{}:{}", addr.0, addr.1)).await {
                live.insert(proxy.to_owned());
            }
        }
    }
    funnel_preflight(&parsed, local_port, https_port, caps, &|proxy| {
        live.contains(proxy)
    })
}

/// The `Proxy` targets of `/` on `https_port`.
fn root_proxies(parsed: &serde_json::Value, https_port: u16) -> Vec<&str> {
    let on_https = |key: &str| on_port(key, https_port);
    parsed
        .get("Web")
        .and_then(|w| w.as_object())
        .into_iter()
        .flatten()
        .filter(|(vhost, _)| on_https(vhost))
        .filter_map(|(_, cfg)| cfg.get("Handlers")?.get("/")?.get("Proxy")?.as_str())
        .collect()
}

/// The host and port of a loopback proxy URL, with the scheme's default port.
fn loopback_addr(proxy: &str) -> Option<(&str, u16)> {
    if !proxy_is_loopback(proxy) {
        return None;
    }
    let (scheme, rest) = proxy.split_once("://").unwrap_or(("http", proxy));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
        _ => (
            authority,
            match scheme.to_ascii_lowercase().as_str() {
                "https" => 443,
                _ => 80,
            },
        ),
    };
    Some((host, port))
}

/// How long a loopback backend has to accept a connection before it counts as live anyway.
const BACKEND_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether something accepts connections at `addr`.
async fn backend_accepts(addr: String) -> bool {
    let connect = tokio::net::TcpStream::connect(&addr);
    counts_as_live(
        tokio::time::timeout(BACKEND_PROBE_TIMEOUT, connect)
            .await
            .ok(),
    )
}

/// A connect that timed out (`None`) counts as live, so a slow server isn't taken over.
fn counts_as_live<T>(connect: Option<std::io::Result<T>>) -> bool {
    !matches!(connect, Some(Err(_)))
}

/// How often a started daemon re-reads `tailscale funnel status` for a takeover of `/` on the Funnel port.
const FUNNEL_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// How often a started `--tailnet` daemon re-reads `tailscale serve status`.
const TAILNET_WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
const FUNNEL_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// How `host`'s vhost on `https_port` reaches `port`, or None when the status can't be read.
/// Only the advertised host counts: another vhost still routing here doesn't keep its URL
/// working. A route here without `AllowFunnel` for the vhost is tailnet-only.
fn root_is_ours(
    status: Option<&std::process::Output>,
    host: &str,
    port: u16,
    https_port: u16,
) -> Option<FunnelReach> {
    let parsed = status
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok())?;
    let proxy = parsed
        .get("Web")
        .and_then(|web| web.get(format!("{host}:{https_port}")))
        .and_then(|cfg| cfg.get("Handlers")?.get("/")?.get("Proxy")?.as_str());
    // The daemon speaks plain HTTP, so an https backend on its port is not this route.
    let plain_http = |proxy: &str| {
        proxy
            .split_once("://")
            .is_none_or(|(scheme, _)| scheme.eq_ignore_ascii_case("http"))
    };
    if !proxy.is_some_and(|proxy| plain_http(proxy) && routes_here(proxy, port)) {
        return Some(FunnelReach::Lost);
    }
    let public = parsed
        .get("AllowFunnel")
        .and_then(|allow| allow.get(format!("{host}:{https_port}")))
        .and_then(|v| v.as_bool())
        == Some(true);
    Some(if public {
        FunnelReach::Ours
    } else {
        FunnelReach::Tailnet
    })
}

/// Whether a Funnel proxy target is the route this daemon writes, `127.0.0.1:<port>`.
fn routes_here(proxy: &str, port: u16) -> bool {
    let authority = proxy.split_once("://").map_or(proxy, |(_, rest)| rest);
    authority.split(['/', '?', '#']).next() == Some(format!("127.0.0.1:{port}").as_str())
}

/// How `host`'s `:443` route reaches `port` for a `--tailnet` start. A route here is meant to be
/// private, so Funnel switched on for it is `Public`.
fn tailnet_reach(
    status: Option<&std::process::Output>,
    host: &str,
    port: u16,
) -> Option<FunnelReach> {
    root_is_ours(status, host, port, TAILNET_HTTPS_PORT).map(|reach| match reach {
        FunnelReach::Ours => FunnelReach::Public,
        other => other,
    })
}

/// Consecutive unreadable `tailscale funnel status` reads after which the Funnel URL is withdrawn.
const FUNNEL_UNREADABLE_LIMIT: u32 = 3;

/// The watcher's answer after one read (None: unreadable), or None to keep the last one.
/// `unreadable` counts the consecutive unreadable reads.
fn next_reach(unreadable: &mut u32, read: Option<FunnelReach>) -> Option<FunnelReach> {
    let Some(read) = read else {
        *unreadable += 1;
        return (*unreadable >= FUNNEL_UNREADABLE_LIMIT).then_some(FunnelReach::Unknown);
    };
    *unreadable = 0;
    Some(read)
}

/// Which Tailscale route a watcher reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteWatch {
    /// `tailscale funnel status`, for a public Funnel.
    Funnel,
    /// `tailscale serve status`, for a `--tailnet` route.
    Serve,
}

impl RouteWatch {
    fn status_args(self) -> [&'static str; 3] {
        match self {
            Self::Funnel => ["funnel", "status", "--json"],
            Self::Serve => ["serve", "status", "--json"],
        }
    }

    fn interval(self) -> std::time::Duration {
        match self {
            Self::Funnel => FUNNEL_WATCH_INTERVAL,
            Self::Serve => TAILNET_WATCH_INTERVAL,
        }
    }

    /// Serve reads at once; a Funnel waits one interval.
    fn reads_first(self) -> bool {
        self == Self::Serve
    }

    fn name(self) -> &'static str {
        match self {
            Self::Funnel => "Funnel",
            Self::Serve => "Serve",
        }
    }

    fn log_change(self, next: FunnelReach, https_port: u16) {
        let name = self.name();
        let [subcommand, ..] = self.status_args();
        match (self, next) {
            (Self::Funnel, FunnelReach::Ours) => {
                info!(target: "serve.tunnel", https_port, "Tailscale Funnel routes to this daemon again; advertising its URL")
            }
            (Self::Funnel, FunnelReach::Tailnet) => {
                warn!(target: "serve.tunnel", https_port, "Tailscale Funnel is off for this daemon's host; its URL is reachable from the tailnet only")
            }
            (Self::Serve, FunnelReach::Tailnet) => {
                info!(target: "serve.tunnel", https_port, "Tailscale Serve routes to this daemon again; advertising its URL")
            }
            (Self::Serve, FunnelReach::Public) => {
                error!(target: "serve.tunnel", https_port, "Tailscale Funnel was switched on for this --tailnet route; the dashboard is publicly reachable, so its URL is withdrawn. Turn it off with `tailscale funnel --https={https_port} off`")
            }
            (_, FunnelReach::Lost) => {
                warn!(target: "serve.tunnel", https_port, "Tailscale {name} no longer routes to this daemon, so its URL is no longer advertised")
            }
            (_, FunnelReach::Unknown) => {
                warn!(target: "serve.tunnel", https_port, "Tailscale hasn't answered `tailscale {subcommand} status` {FUNNEL_UNREADABLE_LIMIT} times in a row, so the {name} URL is no longer advertised until it does")
            }
            // Not produced by this watch's classifier.
            (Self::Funnel, FunnelReach::Public) | (Self::Serve, FunnelReach::Ours) => {}
        }
    }
}

/// Re-reads the route until cancelled and publishes what `classify` makes of each status. An
/// unreadable status keeps the last answer until [`FUNNEL_UNREADABLE_LIMIT`] in a row.
async fn watch_reach(
    program: std::ffi::OsString,
    watch: RouteWatch,
    https_port: u16,
    every: std::time::Duration,
    classify: impl Fn(Option<&std::process::Output>) -> Option<FunnelReach>,
    reach: tokio::sync::watch::Sender<FunnelReach>,
    cancel: CancellationToken,
) {
    let mut unreadable = 0;
    let mut first = watch.reads_first();
    loop {
        if !std::mem::take(&mut first) {
            tokio::select! {
                _ = tokio::time::sleep(every) => {}
                _ = cancel.cancelled() => return,
            }
        }
        let status = Command::new(&program)
            .args(watch.status_args())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let status = tokio::time::timeout(FUNNEL_STATUS_TIMEOUT, status)
            .await
            .ok()
            .and_then(Result::ok);
        let Some(next) = next_reach(&mut unreadable, classify(status.as_ref())) else {
            continue;
        };
        if reach.send_if_modified(|advertised| std::mem::replace(advertised, next) != next) {
            watch.log_change(next, https_port);
        }
    }
}

/// Read a `tailscale funnel status --json` document for a start on `local_port` behind
/// `https_port`. `is_live` says whether a loopback proxy target accepts connections. A refusal
/// names another Funnel port with nothing on it that the tailnet's `caps` allow, when there is
/// one.
fn funnel_preflight(
    parsed: &serde_json::Value,
    local_port: u16,
    https_port: u16,
    caps: &[String],
    is_live: &dyn Fn(&str) -> bool,
) -> FunnelPreflight {
    match funnel_preflight_on(parsed, local_port, https_port, is_live) {
        FunnelPreflight::Refuse(why) => {
            FunnelPreflight::Refuse(match free_funnel_port(parsed, caps) {
                Some(free) => format!(
                    "{why} Port {free} has no Funnel config, so `--funnel-port {free}` would \
                     start one there."
                ),
                None => why,
            })
        }
        other => other,
    }
}

/// The first Funnel port the tailnet allows and the status shows nothing on. A refused port
/// always has config.
fn free_funnel_port(parsed: &serde_json::Value, caps: &[String]) -> Option<u16> {
    crate::session::config::FunnelPort::ALL
        .map(|port| port.number())
        .into_iter()
        .filter(|port| funnel_port_refusal(caps, *port).is_none())
        .find(|port| !config_on_port(parsed, *port) && !foreground_on_port(parsed, *port))
}

/// Whether one serve config (the status document, or one foreground session's) has anything on `port`.
fn config_on_port(config: &serde_json::Value, port: u16) -> bool {
    ["TCP", "Web", "AllowFunnel"].iter().any(|field| {
        config
            .get(*field)
            .and_then(|v| v.as_object())
            .is_some_and(|m| m.keys().any(|k| on_port(k, port)))
    })
}

/// Whether a foreground `tailscale serve` or `funnel` session holds `port`. Tailscale refuses a
/// background config on such a port, and the status lists these per session under `Foreground`.
fn foreground_on_port(parsed: &serde_json::Value, port: u16) -> bool {
    parsed
        .get("Foreground")
        .and_then(|v| v.as_object())
        .is_some_and(|sessions| sessions.values().any(|cfg| config_on_port(cfg, port)))
}

fn funnel_preflight_on(
    parsed: &serde_json::Value,
    local_port: u16,
    https_port: u16,
    is_live: &dyn Fn(&str) -> bool,
) -> FunnelPreflight {
    if foreground_on_port(parsed, https_port) {
        return FunnelPreflight::Refuse(format!(
            "port {https_port} is held by a foreground `tailscale serve` or `tailscale funnel` \
             command, and Tailscale won't start a background Funnel over it. Stop that command, \
             or pass --no-tailscale to use Cloudflare."
        ));
    }
    let on_https = |key: &str| on_port(key, https_port);
    // Walk the Web map looking for a handler on the port whose target isn't something we can
    // safely replace.
    let web = parsed.get("Web").and_then(|w| w.as_object());
    for (vhost, cfg) in web.into_iter().flatten() {
        if !on_https(vhost) {
            continue;
        }
        let Some(handlers) = cfg.get("Handlers").and_then(|h| h.as_object()) else {
            continue;
        };
        for (path, handler) in handlers.iter() {
            if let Some(proxy) = handler.get("Proxy").and_then(|v| v.as_str()) {
                // `--bg` replaces only `/`. A loopback `/` is replaced when it's this daemon's
                // route or nothing serves it; a live one may be another user's daemon.
                if proxy_is_loopback(proxy) {
                    if path == "/" && !routes_here(proxy, local_port) && is_live(proxy) {
                        return live_funnel_backend(proxy, https_port);
                    }
                    debug!(
                        vhost = %vhost,
                        path = %path,
                        proxy = %proxy,
                        "inspect_existing_funnel: loopback proxy left or replaced"
                    );
                    continue;
                }
                debug!(
                    vhost = %vhost,
                    path = %path,
                    proxy = %proxy,
                    "inspect_existing_funnel: Funnel port already held by different proxy backend"
                );
                return conflicting_funnel(format!("proxy {} -> {}", path, proxy), https_port);
            } else if let Some(p) = handler.get("Path").and_then(|v| v.as_str()) {
                debug!(
                    vhost = %vhost,
                    path = %path,
                    file_path = %p,
                    "inspect_existing_funnel: Funnel port held by file-server handler"
                );
                return conflicting_funnel(format!("file server {} -> {}", path, p), https_port);
            } else if handler.get("Text").is_some() {
                debug!(
                    vhost = %vhost,
                    path = %path,
                    "inspect_existing_funnel: Funnel port held by static-text handler"
                );
                return conflicting_funnel(format!("static text at {}", path), https_port);
            } else {
                debug!(
                    vhost = %vhost,
                    path = %path,
                    handler = ?handler,
                    "inspect_existing_funnel: Funnel port held by unknown handler type"
                );
                return conflicting_funnel(format!("unknown handler at {}", path), https_port);
            }
        }
    }
    debug!(
        local_port = local_port,
        "inspect_existing_funnel: no conflicting handler on the Funnel port"
    );
    if !config_on_port(parsed, https_port) {
        return FunnelPreflight::Unused;
    }
    let public = parsed
        .get("AllowFunnel")
        .and_then(|v| v.as_object())
        .is_some_and(|m| {
            m.iter()
                .any(|(k, v)| on_https(k) && v.as_bool() == Some(true))
        });
    if public {
        return FunnelPreflight::PublicLoopback;
    }
    // `--bg` turns on Funnel for the whole vhost, so every path there would go public.
    FunnelPreflight::Refuse(format!(
        "port {https_port} on this node has tailnet-only Tailscale Serve config, and starting \
         Funnel would make all of it public. Check `tailscale serve status` and move that config \
         off :{https_port} (or make it public yourself), or pass --no-tailscale to use Cloudflare."
    ))
}

/// Refuse a Funnel port the tailnet doesn't allow, or a tailnet without Funnel; returns the caps.
pub(crate) async fn check_funnel_port(
    program: &std::ffi::OsStr,
    https_port: u16,
) -> anyhow::Result<Vec<String>> {
    match check_funnel_capability(program).await {
        Ok(caps) => {
            if let Some(allowed) = funnel_port_refusal(&caps, https_port) {
                anyhow::bail!(
                    "this tailnet allows Tailscale Funnel only on {allowed}, not port \
                     {https_port}. Pass a --funnel-port it allows, change the `funnel` nodeAttr \
                     at https://login.tailscale.com/admin/acls/file, or pass --no-tailscale to \
                     use Cloudflare."
                );
            }
            Ok(caps)
        }
        Err(e) => {
            debug!(reason = %e, "check_funnel_port: funnel cap check failed");
            anyhow::bail!(
                "Tailscale Funnel is not enabled for this tailnet. \
                 Enable it at https://login.tailscale.com/admin/acls/file \
                 (add `funnel` to nodeAttrs), or pass --no-tailscale to use Cloudflare."
            );
        }
    }
}

/// `check_funnel_port` against the installed `tailscale`, for callers that only need the verdict.
pub(crate) async fn preflight_funnel_port(https_port: u16) -> anyhow::Result<()> {
    check_funnel_port_within(std::ffi::OsStr::new("tailscale"), https_port, PROBE_TIMEOUT).await
}

/// `check_funnel_port` that gives up after `deadline`; dropping it kills the `tailscale` child.
async fn check_funnel_port_within(
    program: &std::ffi::OsStr,
    https_port: u16,
    deadline: std::time::Duration,
) -> anyhow::Result<()> {
    tokio::time::timeout(deadline, check_funnel_port(program, https_port))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "`tailscale` didn't answer within {}s, so aoe couldn't check the Funnel port. \
                 The running daemon was left untouched.",
                deadline.as_secs_f32()
            )
        })?
        .map(|_| ())
}

const FUNNEL_CAP_PREFIX: &str = "https://tailscale.com/cap/funnel-ports";

/// Verify this node has the Funnel node-capability set in its ACL, and return its cap keys.
async fn check_funnel_capability(program: &std::ffi::OsStr) -> anyhow::Result<Vec<String>> {
    let out = Command::new(program)
        .args(["status", "--json"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("could not run `tailscale status --json`: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "`tailscale status --json` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| anyhow::anyhow!("could not parse tailscale status JSON: {e}"))?;
    let cap_map = parsed
        .get("Self")
        .and_then(|s| s.get("CapMap"))
        .and_then(|m| m.as_object());
    let caps: Vec<String> = cap_map
        .into_iter()
        .flat_map(|m| m.keys())
        .filter(|k| k.starts_with(FUNNEL_CAP_PREFIX))
        .cloned()
        .collect();
    debug!(
        ?caps,
        cap_count = cap_map.map(|m| m.len()).unwrap_or(0),
        "check_funnel_capability: inspected Self.CapMap"
    );
    if caps.is_empty() {
        anyhow::bail!("this node is missing the `funnel` nodeAttr in the tailnet ACL");
    }
    Ok(caps)
}

/// The ports the tailnet allows, when `https_port` isn't one of them; None when it is.
///
/// Mirrors `CheckFunnelPort` in Tailscale's ipn/serve.go
/// (<https://github.com/tailscale/tailscale/blob/main/ipn/serve.go>): the cap key is
/// `https://tailscale.com/cap/funnel-ports?ports=<list>`, where the list holds ports
/// (`443`) and inclusive ranges (`8443-10000`), comma-separated. A key with no list allows no
/// port, so `tailscale funnel` would refuse it too.
fn funnel_port_refusal(caps: &[String], https_port: u16) -> Option<String> {
    let mut lists = Vec::new();
    for cap in caps {
        let Some(query) = cap.strip_prefix(FUNNEL_CAP_PREFIX) else {
            continue;
        };
        let ports = query
            .strip_prefix('?')
            .into_iter()
            .flat_map(|q| q.split('&'))
            .find_map(|pair| pair.strip_prefix("ports="))
            .map(|ports| ports.replace("%2C", ",").replace("%2c", ","))
            .unwrap_or_default();
        let allows = ports.split(',').any(|entry| match entry.split_once('-') {
            Some((first, last)) => matches!(
                (first.parse::<u16>(), last.parse::<u16>()),
                (Ok(first), Ok(last)) if (first..=last).contains(&https_port)
            ),
            None => entry == https_port.to_string(),
        });
        if allows {
            return None;
        }
        if !ports.is_empty() {
            lists.push(ports);
        }
    }
    Some(if lists.is_empty() {
        "no port (its `funnel-ports` capability lists none)".to_string()
    } else {
        format!("ports {}", lists.join(", "))
    })
}

/// The node's stable `<machine>.<tailnet>.ts.net` name.
async fn tailscale_funnel_host(program: &std::ffi::OsStr) -> anyhow::Result<String> {
    let out = Command::new(program)
        .args(["status", "--json"])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("failed to run tailscale status: {}", e))?;
    debug!(
        exit = ?out.status.code(),
        success = out.status.success(),
        stdout_len = out.stdout.len(),
        stderr = %String::from_utf8_lossy(&out.stderr).trim(),
        "tailscale_funnel_host: `tailscale status --json` returned"
    );
    if !out.status.success() {
        anyhow::bail!(
            "tailscale status --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| {
        debug!(
            stdout_head = %String::from_utf8_lossy(&out.stdout).chars().take(200).collect::<String>(),
            "tailscale_funnel_host: status JSON parse failed"
        );
        anyhow::anyhow!("parse tailscale status JSON: {}", e)
    })?;
    let dns = parsed
        .get("Self")
        .and_then(|s| s.get("DNSName"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            debug!(
                keys = ?parsed.as_object().map(|o| o.keys().collect::<Vec<_>>()),
                "tailscale_funnel_host: Self.DNSName missing; dumping top-level keys"
            );
            anyhow::anyhow!("Self.DNSName missing from tailscale status")
        })?;
    let host = dns.trim_end_matches('.');
    if host.is_empty() {
        anyhow::bail!("empty DNSName from tailscale status");
    }
    debug!(host = %host, "tailscale_funnel_host: resolved stable hostname");
    Ok(host.to_owned())
}

/// Does this ServeConfig proxy URL point at the local machine (127.0.0.1, localhost, or
/// ::1)?
fn proxy_is_loopback(proxy: &str) -> bool {
    let lower = proxy.to_ascii_lowercase();
    let after_scheme = lower
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(&lower);
    // IPv6 is bracketed.
    if let Some(rest) = after_scheme.strip_prefix('[') {
        return rest.starts_with("::1]");
    }
    let host = after_scheme
        .split(['/', ':'])
        .next()
        .unwrap_or(after_scheme);
    matches!(host, "127.0.0.1" | "localhost")
}

/// Parse a `https://login.tailscale.com/f/funnel?...` activation URL out of a `tailscale
/// funnel` stderr line.
fn extract_funnel_activation_url(line: &str) -> Option<String> {
    const PREFIX: &str = "https://login.tailscale.com/f/funnel";
    let idx = line.find(PREFIX)?;
    let rest = &line[idx..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Extract a trycloudflare.com tunnel URL from a cloudflared stderr line.
fn extract_tunnel_url(line: &str) -> Option<String> {
    for word in line.split_whitespace() {
        if word.starts_with("https://") && word.contains(".trycloudflare.com") {
            // Trim trailing punctuation that may appear in log output.
            if let Some(pos) = word.find(".trycloudflare.com") {
                let end = pos + ".trycloudflare.com".len();
                return Some(word[..end].to_string());
            }
        }
    }
    None
}

/// Render a QR code to stderr for easy phone scanning.
#[cfg(not(feature = "web"))]
pub fn print_qr_code(url: &str) {
    eprintln!();
    eprintln!("  Open: {}", url);
    eprintln!();
}

/// Render a QR code to stderr for easy phone scanning.
#[cfg(feature = "web")]
pub fn print_qr_code(url: &str) {
    use qrcode::QrCode;

    match QrCode::new(url.as_bytes()) {
        Ok(code) => {
            let string = code
                .render::<char>()
                .quiet_zone(true)
                .module_dimensions(2, 1)
                .build();
            eprintln!();
            for line in string.lines() {
                eprintln!("  {}", line);
            }
            eprintln!("  ^^ Scan this QR code to connect from your phone.");
            eprintln!("     (Resize your terminal wider if it looks garbled.)");
            eprintln!();
            eprintln!("  Or open: {}", url);
            eprintln!();
        }
        Err(e) => {
            eprintln!("Could not generate QR code: {}", e);
            eprintln!("Open this URL: {}", url);
        }
    }
}

/// Check if cloudflared is installed and accessible on PATH.
pub fn check_cloudflared(cancel: &tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
    match crate::process::run_status_with_timeout_process_group(
        std::process::Command::new("cloudflared")
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
        PROBE_TIMEOUT,
        Some(cancel),
        crate::process::ProcessGroupCleanup::Always,
    ) {
        Ok(Some(status)) if status.success() => Ok(()),
        _ => anyhow::bail!(
            "cloudflared is not installed or not on PATH.\n\
             Install it: https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/\n\
             \n\
             Quick install:\n\
             - macOS:  brew install cloudflared\n\
             - Linux:  sudo apt install cloudflared\n\
             - Other:  see the URL above"
        ),
    }
}

/// How long a `tailscale` availability probe may take. A healthy CLI answers in well under a
/// second; a wedged `tailscaled` must not hang `aoe serve`'s pre-flight, freeze the TUI when R
/// opens the view, or hold the Daemon's tunnel selection until its startup deadline.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Synchronous availability check for the cancellable Serve worker.
pub fn tailscale_probe_sync(cancel: &tokio_util::sync::CancellationToken) -> TailscaleProbe {
    tailscale_probe_sync_with(std::ffi::OsStr::new("tailscale"), PROBE_TIMEOUT, cancel)
}

fn tailscale_probe_sync_with(
    program: &std::ffi::OsStr,
    timeout: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> TailscaleProbe {
    for arg in ["--version", "status"] {
        match probe_succeeds(program, arg, timeout, cancel) {
            Some(true) => {}
            Some(false) => return TailscaleProbe::Unavailable,
            None => return TailscaleProbe::TimedOut,
        }
    }
    TailscaleProbe::Available
}

fn probe_succeeds(
    program: &std::ffi::OsStr,
    arg: &str,
    timeout: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> Option<bool> {
    let status = crate::process::run_status_with_timeout_process_group(
        std::process::Command::new(program)
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
        timeout,
        Some(cancel),
        crate::process::ProcessGroupCleanup::Always,
    );
    match status {
        Ok(Some(status)) if status.success() => Some(true),
        Ok(Some(status)) => {
            debug!(target: "serve.tunnel", exit = ?status.code(), "tailscale_probe_sync: `tailscale {arg}` failed");
            Some(false)
        }
        Ok(None) => {
            debug!(target: "serve.tunnel", timeout_s = timeout.as_secs_f32(), "tailscale_probe_sync: `tailscale {arg}` timed out or cancelled");
            None
        }
        Err(error) => {
            debug!(target: "serve.tunnel", %error, "tailscale_probe_sync: `tailscale {arg}` could not run");
            Some(false)
        }
    }
}

/// Whether the node's ACL grants Tailscale Funnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunnelCapability {
    Enabled,
    /// Missing, or `tailscale status --json` failed or was unreadable.
    NotEnabled,
    /// `tailscale status --json` didn't answer in time.
    TimedOut,
}

/// Synchronous capability check for the cancellable Serve worker.
pub fn tailscale_funnel_cap_sync(cancel: &tokio_util::sync::CancellationToken) -> FunnelCapability {
    tailscale_funnel_cap_sync_with(std::ffi::OsStr::new("tailscale"), PROBE_TIMEOUT, cancel)
}

fn tailscale_funnel_cap_sync_with(
    program: &std::ffi::OsStr,
    timeout: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> FunnelCapability {
    if cancel.is_cancelled() {
        return FunnelCapability::TimedOut;
    }
    use std::io::{Read, Seek};
    let out = (|| -> std::io::Result<_> {
        let mut stdout = tempfile::tempfile()?;
        let Some(status) = crate::process::run_status_with_timeout_process_group(
            std::process::Command::new(program)
                .args(["status", "--json"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(stdout.try_clone()?))
                .stderr(std::process::Stdio::null()),
            timeout,
            Some(cancel),
            crate::process::ProcessGroupCleanup::Always,
        )?
        else {
            return Ok(None);
        };
        stdout.rewind()?;
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(Some((status, bytes)))
    })();
    let (status, stdout) = match out {
        Ok(Some(out)) => out,
        Ok(None) => {
            debug!(target: "serve.tunnel", "tailscale_funnel_cap_sync: timed out or cancelled");
            return FunnelCapability::TimedOut;
        }
        Err(_) => {
            debug!(target: "serve.tunnel", "tailscale_funnel_cap_sync: spawn failed");
            return FunnelCapability::NotEnabled;
        }
    };
    if !status.success() {
        debug!(
            target: "serve.tunnel",
            exit = ?status.code(),
            "tailscale_funnel_cap_sync: tailscale status --json non-zero"
        );
        return FunnelCapability::NotEnabled;
    }
    let Ok(parsed): Result<serde_json::Value, _> = serde_json::from_slice(&stdout) else {
        debug!(target: "serve.tunnel", "tailscale_funnel_cap_sync: JSON parse failed");
        return FunnelCapability::NotEnabled;
    };
    let self_obj = parsed.get("Self");
    let cap_map = self_obj
        .and_then(|s| s.get("CapMap"))
        .and_then(|m| m.as_object());
    let has_cap = cap_map.is_some_and(|m| m.keys().any(|k| k.starts_with(FUNNEL_CAP_PREFIX)));
    debug!(
        target: "serve.tunnel",
        has_funnel_cap = has_cap,
        cap_count = cap_map.map(|m| m.len()).unwrap_or(0),
        "tailscale_funnel_cap_sync: inspected Self.CapMap"
    );
    if has_cap {
        FunnelCapability::Enabled
    } else {
        FunnelCapability::NotEnabled
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_cloudflare_tunnels_are_trusted_for_cf_connecting_ip() {
        for (kind, trusted) in [
            (TunnelKind::Quick, true),
            (
                TunnelKind::Named {
                    tunnel_name: "t".into(),
                },
                true,
            ),
            (TunnelKind::Tailscale, false),
            (TunnelKind::Tailnet, false),
        ] {
            assert_eq!(
                kind.sets_cf_connecting_ip(),
                trusted,
                "{}",
                kind.mode_label()
            );
        }
    }

    use super::*;

    /// A tailnet that allows Funnel on all three ports.
    fn all_ports() -> Vec<String> {
        vec![format!("{FUNNEL_CAP_PREFIX}?ports=443,8443,10000")]
    }

    #[test]
    fn tailscale_is_skipped_only_when_its_answer_cannot_matter() {
        // (--no-tailscale, tunnel name, tunnel URL, skipped)
        let cases = [
            (false, None, None, false),
            (true, None, None, true),
            (false, Some("work"), Some("https://aoe.example.com"), true),
            // A name without a URL is refused earlier; it isn't a named tunnel.
            (false, Some("work"), None, false),
        ];
        for (no_tailscale, name, url, skipped) in cases {
            assert_eq!(
                skips_tailscale(no_tailscale, name, url),
                skipped,
                "{no_tailscale} {name:?} {url:?}"
            );
        }
    }

    #[test]
    fn funnel_preflight_starts_only_where_it_can_put_back_what_it_changes() {
        let web =
            |to: &str| serde_json::json!({"node.ts.net:443": {"Handlers": {"/": {"Proxy": to}}}});
        let public = serde_json::json!({"node.ts.net:443": true});
        // (status document, the outcome: "unused", "public", or a phrase of the refusal)
        let cases = [
            (serde_json::json!({}), "unused"),
            // Other ports don't count.
            (
                serde_json::json!({"TCP": {"8443": {"HTTPS": true}}, "Web": {"node.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:3000"}}}}}),
                "unused",
            ),
            // A public Funnel to this port or another loopback port: `--bg` replaces `/`.
            (
                serde_json::json!({"Web": web("http://127.0.0.1:8081"), "AllowFunnel": public}),
                "public",
            ),
            (
                serde_json::json!({"Web": web("http://127.0.0.1:9999"), "AllowFunnel": public}),
                "public",
            ),
            (serde_json::json!({"AllowFunnel": public}), "public"),
            // Tailnet-only Serve: `--bg` would make every path on :443 public.
            (
                serde_json::json!({"Web": web("http://127.0.0.1:8081")}),
                "tailnet-only",
            ),
            (
                serde_json::json!({"TCP": {"443": {"HTTPS": true}}}),
                "tailnet-only",
            ),
            (
                serde_json::json!({"Web": web("http://127.0.0.1:9000"), "AllowFunnel": {"node.ts.net:443": false}}),
                "tailnet-only",
            ),
            (
                serde_json::json!({"Web": web("http://10.0.0.5:80"), "AllowFunnel": public}),
                "different backend (proxy / -> http://10.0.0.5:80)",
            ),
            // Tailscale refuses `--bg` on a port a foreground session holds.
            (
                serde_json::json!({"Foreground": {"sess-1": {"TCP": {"443": {"HTTPS": true}}}}}),
                "held by a foreground",
            ),
            (
                serde_json::json!({"Foreground": {"sess-1": {"TCP": {"8443": {"HTTPS": true}}}}}),
                "unused",
            ),
        ];
        for (doc, want) in cases {
            let got = funnel_preflight(&doc, 8081, 443, &all_ports(), &|_| false);
            match (&got, want) {
                (FunnelPreflight::Unused, "unused")
                | (FunnelPreflight::PublicLoopback, "public") => {}
                (FunnelPreflight::Refuse(why), phrase) if why.contains(phrase) => {}
                _ => panic!("{doc}: {got:?}, want {want}"),
            }
        }
    }

    /// A start's loopback probe that finds nothing listening.
    async fn nothing_live(_addr: String) -> bool {
        false
    }

    #[test]
    fn a_live_server_behind_root_is_refused_unless_it_is_this_daemon() {
        let public = serde_json::json!({"node.ts.net:443": true});
        let doc = |handlers: serde_json::Value| serde_json::json!({"Web": {"node.ts.net:443": {"Handlers": handlers}}, "AllowFunnel": public});
        let root = |to: &str| doc(serde_json::json!({"/": {"Proxy": to}}));
        let live = |proxy: &str| !proxy.contains(":7777");
        // (status document, refused)
        let cases = [
            (root("http://127.0.0.1:9999"), true),
            (root("http://localhost:9999/"), true),
            (root("http://[::1]:9999"), true),
            // This daemon's own route is live, and is its to replace.
            (root("http://127.0.0.1:8081"), false),
            // Its port on another loopback host isn't a route aoe writes.
            (root("http://[::1]:8081"), true),
            (root("http://localhost:8081"), true),
            // Nothing serves it: a dead earlier run.
            (root("http://127.0.0.1:7777"), false),
            (root("http://[::1]:7777"), false),
            // `--bg` leaves other paths alone, live or not.
            (
                doc(
                    serde_json::json!({"/": {"Proxy": "http://127.0.0.1:8081"}, "/blog": {"Proxy": "http://127.0.0.1:3000"}}),
                ),
                false,
            ),
        ];
        for (status, refused) in cases {
            match funnel_preflight(&status, 8081, 443, &all_ports(), &live) {
                FunnelPreflight::Refuse(why) => {
                    assert!(refused, "{status}: {why}");
                    assert!(why.contains("another running server"), "{why}");
                    assert!(
                        why.contains("run `tailscale funnel --https=443 off`"),
                        "{why}"
                    );
                    assert!(!why.contains("reset"), "{why}");
                }
                other => assert!(!refused, "{status}: {other:?}"),
            }
        }
    }

    #[test]
    fn loopback_addr_reads_the_host_and_port_a_probe_dials() {
        let cases = [
            ("http://127.0.0.1:8081", Some(("127.0.0.1", 8081))),
            ("http://localhost:3000/app?x=1", Some(("localhost", 3000))),
            ("http://[::1]:3000", Some(("[::1]", 3000))),
            ("http://localhost", Some(("localhost", 80))),
            ("https://[::1]/", Some(("[::1]", 443))),
            ("http://10.0.0.5:80", None),
        ];
        for (proxy, want) in cases {
            assert_eq!(loopback_addr(proxy), want, "{proxy}");
        }
    }

    #[tokio::test]
    async fn a_backend_is_live_while_it_accepts_connections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(backend_accepts(addr.to_string()).await);
        // Port 0 can't be connected to, so the refusal path runs without racing for a free port.
        assert!(!backend_accepts("127.0.0.1:0".to_owned()).await);
        assert!(counts_as_live::<()>(None), "a probe that timed out");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_refuses_a_running_server_behind_root_and_never_runs_bg() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = listener.local_addr().unwrap().port();
        let state = format!(
            r#"{{"Web":{{"node.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"http://127.0.0.1:{other}"}}}}}}}},"AllowFunnel":{{"node.ts.net:443":true}}}}"#
        );
        let dir = tempfile::tempdir().unwrap();
        let ok_url = r#"echo '{"Self":{"DNSName":"node.ts.net."}}'"#;
        let fake = fake_tailscale(dir.path(), Some(&state), ok_url, "", "", "");
        let lock = dir.path().join("funnel.lock");
        let err =
            TunnelHandle::spawn_tailscale_with(fake.as_os_str(), &lock, 8081, 443, backend_accepts)
                .await
                .err()
                .expect("a live server behind / is refused");
        assert!(
            err.to_string().contains(&format!("127.0.0.1:{other}")),
            "{err}"
        );
        let calls = argv_log(dir.path());
        assert!(
            !calls.iter().any(|c| c.starts_with("funnel --bg")),
            "{calls:?}"
        );
    }

    #[test]
    fn the_route_classifiers_read_whether_the_advertised_host_routes_here_and_is_public() {
        let out = |code: i32, stdout: &str| {
            use std::os::unix::process::ExitStatusExt;
            std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            }
        };
        use FunnelReach::*;
        // Routes here, but no AllowFunnel entry: the Funnel is off.
        let ours = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"},"/blog":{"Proxy":"http://127.0.0.1:3000"}}}}}"#;
        let funnel_on = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}},"AllowFunnel":{"node.ts.net:443":true}}"#;
        let taken =
            r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8080"}}}}}"#;
        let other_port =
            r#"{"Web":{"node.ts.net:8443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}}}"#;
        // The advertised host was taken over; an older MagicDNS name still routes here.
        let taken_elsewhere_ours = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8080"}}},"old.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}}}"#;
        let only_a_service_vhost =
            r#"{"Web":{"svc:aoe:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}}}"#;
        let funnel_off = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}},"AllowFunnel":{"node.ts.net:443":false}}"#;
        let funnel_elsewhere = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}},"AllowFunnel":{"other.ts.net:443":true}}"#;
        let proxied = |to: &str| {
            format!(r#"{{"Web":{{"node.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"{to}"}}}}}}}}}}"#)
        };
        let https_backend = proxied("https://127.0.0.1:8081");
        let insecure_backend = proxied("https+insecure://127.0.0.1:8081");
        let trailing_slash = proxied("http://127.0.0.1:8081/");
        let no_root = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/blog":{"Proxy":"http://127.0.0.1:8081"}}}}}"#;
        let cases = [
            (Some(out(0, ours)), Some(Tailnet)),
            (Some(out(0, funnel_on)), Some(Ours)),
            (Some(out(0, no_root)), Some(Lost)),
            (Some(out(0, &https_backend)), Some(Lost)),
            (Some(out(0, &insecure_backend)), Some(Lost)),
            (Some(out(0, &trailing_slash)), Some(Tailnet)),
            (Some(out(0, funnel_off)), Some(Tailnet)),
            (Some(out(0, funnel_elsewhere)), Some(Tailnet)),
            (Some(out(0, taken)), Some(Lost)),
            (Some(out(0, taken_elsewhere_ours)), Some(Lost)),
            (Some(out(0, only_a_service_vhost)), Some(Lost)),
            (Some(out(0, other_port)), Some(Lost)),
            (Some(out(0, "{}")), Some(Lost)),
            (Some(out(1, funnel_on)), None),
            (Some(out(0, "not json")), None),
            (None, None),
        ];
        for (status, want) in cases {
            assert_eq!(
                root_is_ours(status.as_ref(), "node.ts.net", 8081, 443),
                want,
                "{status:?}"
            );
            // A tailnet route is meant to be private, so a public one is a different answer.
            assert_eq!(
                tailnet_reach(status.as_ref(), "node.ts.net", 8081),
                want.map(|reach| if reach == Ours { Public } else { reach }),
                "{status:?}"
            );
        }
    }

    /// A fake `tailscale` that prints `state` for any arguments and logs each call's arguments.
    #[cfg(unix)]
    fn status_only_tailscale(dir: &std::path::Path) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("tailscale");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{calls}'\ncat '{state}'\n",
            calls = dir.join("calls").display(),
            state = dir.join("state").display(),
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[test]
    fn the_watcher_withdraws_only_after_consecutive_unreadable_reads() {
        use FunnelReach::*;
        // (read, None when unreadable; the answer published, None keeps it)
        let reads = [
            (None, None),
            (None, None),
            (None, Some(Unknown)),
            (None, Some(Unknown)),
            (Some(Ours), Some(Ours)),
            // A readable answer resets the count.
            (None, None),
            (None, None),
            (Some(Lost), Some(Lost)),
            (None, None),
            (None, None),
            (None, Some(Unknown)),
        ];
        let mut unreadable = 0;
        for (i, (read, want)) in reads.into_iter().enumerate() {
            assert_eq!(
                next_reach(&mut unreadable, read),
                want,
                "read {i}: {read:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_watcher_follows_who_root_routes_to_and_withdraws_after_repeated_unreadable_reads()
    {
        const DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
        let dir = tempfile::tempdir().unwrap();
        let fake = status_only_tailscale(dir.path());
        let route = |port: u16, funnel: bool| {
            format!(
                r#"{{"Web":{{"node.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"http://127.0.0.1:{port}"}}}}}}}},"AllowFunnel":{{"node.ts.net:443":{funnel}}}}}"#
            )
        };
        let set_state = |body: &str| std::fs::write(dir.path().join("state"), body).unwrap();
        let calls = || {
            std::fs::read_to_string(dir.path().join("calls"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        set_state("not json");
        let (tx, mut rx) = tokio::sync::watch::channel(FunnelReach::Ours);
        let cancel = CancellationToken::new();
        let watcher = tokio::spawn(watch_reach(
            fake.into_os_string(),
            RouteWatch::Funnel,
            443,
            std::time::Duration::from_millis(10),
            |status| root_is_ours(status, "node.ts.net", 8081, 443),
            tx,
            cancel.clone(),
        ));

        tokio::time::timeout(
            DEADLINE,
            rx.wait_for(|reach| *reach == FunnelReach::Unknown),
        )
        .await
        .expect("repeated unreadable reads withdraw the URL")
        .unwrap();
        assert!(calls() >= FUNNEL_UNREADABLE_LIMIT as usize);
        set_state(&route(8081, true));
        tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == FunnelReach::Ours))
            .await
            .expect("a readable route of ours advertises it again")
            .unwrap();

        set_state(&route(8081, false));
        tokio::time::timeout(
            DEADLINE,
            rx.wait_for(|reach| *reach == FunnelReach::Tailnet),
        )
        .await
        .expect("a Funnel turned off is noticed")
        .unwrap();
        set_state(&route(8081, true));
        tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == FunnelReach::Ours))
            .await
            .expect("a Funnel turned back on is advertised again")
            .unwrap();

        set_state(&route(8080, true));
        tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == FunnelReach::Lost))
            .await
            .expect("a takeover is noticed")
            .unwrap();
        set_state(&route(8081, true));
        tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == FunnelReach::Ours))
            .await
            .expect("a returned route is advertised again")
            .unwrap();

        cancel.cancel();
        tokio::time::timeout(DEADLINE, watcher)
            .await
            .unwrap()
            .unwrap();
    }

    /// The Serve watcher reads at once (its interval here is an hour), then follows the route.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_serve_watcher_reads_at_once_and_follows_funnel_and_takeovers() {
        const DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
        let dir = tempfile::tempdir().unwrap();
        let fake = status_only_tailscale(dir.path());
        let route = |port: u16, funnel: bool| {
            format!(
                r#"{{"Web":{{"node.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"http://127.0.0.1:{port}"}}}}}}}},"AllowFunnel":{{"node.ts.net:443":{funnel}}}}}"#
            )
        };
        let set_state = |body: &str| std::fs::write(dir.path().join("state"), body).unwrap();
        set_state(&route(8081, true));
        let (tx, mut rx) = tokio::sync::watch::channel(FunnelReach::Tailnet);
        let first = tokio::spawn(watch_reach(
            fake.clone().into_os_string(),
            RouteWatch::Serve,
            443,
            std::time::Duration::from_secs(3600),
            |status| tailnet_reach(status, "node.ts.net", 8081),
            tx,
            CancellationToken::new(),
        ));
        tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == FunnelReach::Public))
            .await
            .expect("the first read does not wait an interval")
            .unwrap();
        first.abort();
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls.lines().next(), Some("serve status --json"));

        // The state is still the public route, so the first read leaves Tailnet.
        let (tx, mut rx) = tokio::sync::watch::channel(FunnelReach::Tailnet);
        let cancel = CancellationToken::new();
        let watcher = tokio::spawn(watch_reach(
            fake.clone().into_os_string(),
            RouteWatch::Serve,
            443,
            std::time::Duration::from_millis(10),
            |status| tailnet_reach(status, "node.ts.net", 8081),
            tx,
            cancel.clone(),
        ));
        tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == FunnelReach::Public))
            .await
            .expect("a public route is noticed")
            .unwrap();
        for (state, want, why) in [
            (
                route(8081, false),
                FunnelReach::Tailnet,
                "Funnel turned off",
            ),
            (
                route(8081, true),
                FunnelReach::Public,
                "Funnel switched on again",
            ),
            (route(8080, false), FunnelReach::Lost, "a takeover"),
            (
                "not json".to_owned(),
                FunnelReach::Unknown,
                "an unreadable status",
            ),
            (route(8081, false), FunnelReach::Tailnet, "the route back"),
        ] {
            set_state(&state);
            tokio::time::timeout(DEADLINE, rx.wait_for(|reach| *reach == want))
                .await
                .unwrap_or_else(|_| panic!("{why} is not noticed"))
                .unwrap();
        }
        cancel.cancel();
        tokio::time::timeout(DEADLINE, watcher)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn a_reset_turns_off_only_a_funnel_that_is_still_this_starts() {
        let out = |code: i32, stdout: &str| {
            use std::os::unix::process::ExitStatusExt;
            std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            }
        };
        let route = |to: &str| {
            format!(
                r#"{{"TCP":{{"443":{{"HTTPS":true}}}},"Web":{{"node.ts.net:443":{{"Handlers":{{"/":{{"Proxy":"{to}"}}}}}}}},"AllowFunnel":{{"node.ts.net:443":true}}}}"#
            )
        };
        let ours = route("http://127.0.0.1:8081");
        let newer = route("http://127.0.0.1:8080");
        let sibling = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"},"/blog":{"Proxy":"http://127.0.0.1:3000"}}}}}"#;
        let cases = [
            (Some(out(0, &ours)), FunnelOwnership::Ours),
            (Some(out(0, "{}")), FunnelOwnership::Gone),
            // A newer start replaced `/`, or added a route beside it.
            (Some(out(0, &newer)), FunnelOwnership::Changed),
            (Some(out(0, sibling)), FunnelOwnership::Changed),
            (
                Some(out(0, r#"{"AllowFunnel":{"node.ts.net:443":true}}"#)),
                FunnelOwnership::Changed,
            ),
            (Some(out(1, &ours)), FunnelOwnership::Unknown),
            (Some(out(0, "not json")), FunnelOwnership::Unknown),
            (None, FunnelOwnership::Unknown),
        ];
        for (status, want) in cases {
            assert_eq!(
                funnel_ownership(status.as_ref(), 8081, 443),
                want,
                "{status:?}"
            );
        }
    }

    /// A fake `tailscale` that logs each call's arguments and keeps a Funnel state file.
    /// Each start's first `status --json` is its capability check and its second the URL read,
    /// shaped by `url_read` (which can read the call count `$n`). `funnel status --json` prints the state (`None` makes it fail),
    /// `funnel --bg --yes --https=<p>` runs `bg_before`, makes :<p> public as the real one does,
    /// touches `bg-applied`, and then runs `bg_exit`, and
    /// `funnel --https=<p> off` runs `off` and then empties the state. The tailnet allows 443 and
    /// 8443.
    #[cfg(unix)]
    fn fake_tailscale(
        dir: &std::path::Path,
        funnel_state: Option<&str>,
        url_read: &str,
        off: &str,
        bg_exit: &str,
        bg_before: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("tailscale");
        let log = dir.join("argv.log");
        let count = dir.join("status-count");
        let state = dir.join("funnel-state");
        std::fs::write(&state, funnel_state.unwrap_or("{}")).unwrap();
        let funnel_status = match funnel_state {
            Some(_) => format!("cat '{}'", state.display()),
            None => "exit 1".to_owned(),
        };
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{log}'
case "$*" in
  "status --json")
    n=$(cat '{count}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{count}'
    if [ $((n % 2)) = 1 ]; then
      echo '{{"Self":{{"CapMap":{{"https://tailscale.com/cap/funnel-ports?ports=443,8443":[]}},"DNSName":"node.ts.net."}}}}'
      exit 0
    fi
    {url_read} ;;
  "funnel status --json") {funnel_status} ;;
  "funnel --bg --yes "*)
    {bg_before}
    p=${{4#--https=}}
    if [ "$(cat '{state}')" = '{{}}' ]; then
      echo "{{\"Web\":{{\"node.ts.net:$p\":{{\"Handlers\":{{\"/\":{{\"Proxy\":\"http://127.0.0.1:$5\"}}}}}}}},\"AllowFunnel\":{{\"node.ts.net:$p\":true}}}}" > '{state}'
    elif ! grep -q "\"node.ts.net:$p\":true" '{state}'; then
      exposed=$(sed "s/^{{/{{\"AllowFunnel\":{{\"node.ts.net:$p\":true}},/" '{state}')
      echo "$exposed" > '{state}'
    fi
    touch '{applied}'
    {bg_exit} ;;
  "funnel --https="*" off")
    {off}
    echo '{{}}' > '{state}' ;;
  *) exit 0 ;;
esac
"#,
            log = log.display(),
            count = count.display(),
            state = state.display(),
            applied = dir.join("bg-applied").display(),
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[cfg(unix)]
    fn argv_log(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("argv.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_tailscale_start_leaves_port_443_as_exposed_as_it_found_it() {
        const OFF: &str = "funnel --https=443 off";
        const BG: &str = "funnel --bg --yes --https=443 8081";
        let ours = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}},"AllowFunnel":{"node.ts.net:443":true}}"#;
        let sibling = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/blog":{"Proxy":"http://127.0.0.1:3000"}}}},"AllowFunnel":{"node.ts.net:443":true}}"#;
        let private = r#"{"TCP":{"443":{"HTTPS":true}},"Web":{"node.ts.net:443":{"Handlers":{"/admin":{"Proxy":"http://127.0.0.1:9000"}}}}}"#;
        let ok_url = r#"echo '{"Self":{"DNSName":"node.ts.net."}}'"#;
        struct Row<'a> {
            state: Option<&'a str>,
            url_read: &'a str,
            off_body: &'a str,
            bg_exit: &'a str,
            /// None for success, else a phrase the error must hold.
            err: Option<&'a str>,
            bg: bool,
            offs: usize,
            /// :443 public after the start, and a route that must survive it.
            public_after: bool,
            keeps: &'a str,
        }
        let row = |state, url_read, err, bg, offs, public_after, keeps| Row {
            state,
            url_read,
            off_body: "",
            bg_exit: "",
            err,
            bg,
            offs,
            public_after,
            keeps,
        };
        let cases = [
            // This start made :443 public, so a failure turns it back off.
            row(
                Some("{}"),
                "exit 1",
                Some("tailscale status"),
                true,
                1,
                false,
                "",
            ),
            // The reset itself fails, so the error says how to finish it.
            Row {
                off_body: "exit 1",
                ..row(
                    Some("{}"),
                    "exit 1",
                    Some("run `tailscale funnel --https=443 off`"),
                    true,
                    1,
                    true,
                    "",
                )
            },
            // `--bg` applied the config but then failed: still this start's to turn off.
            Row {
                bg_exit: "exit 1",
                ..row(
                    Some("{}"),
                    "exit 1",
                    Some("tailscale funnel exited with status"),
                    true,
                    1,
                    false,
                    "",
                )
            },
            // ... and when that `off` fails too, the error says how to finish it.
            Row {
                bg_exit: "exit 1",
                off_body: "exit 1",
                ..row(
                    Some("{}"),
                    "exit 1",
                    Some("run `tailscale funnel --https=443 off`"),
                    true,
                    1,
                    true,
                    "",
                )
            },
            // Already public: only `/` changed, and the other routes stay.
            row(
                Some(ours),
                "exit 1",
                Some("already a public Tailscale Funnel"),
                true,
                0,
                true,
                "8081",
            ),
            row(
                Some(sibling),
                "exit 1",
                Some("already a public Tailscale Funnel"),
                true,
                0,
                true,
                "/blog",
            ),
            // Tailnet-only Serve, or a status that couldn't be read: refused before `--bg`.
            row(
                Some(private),
                "exit 1",
                Some("tailnet-only"),
                false,
                0,
                false,
                "/admin",
            ),
            row(
                None,
                "exit 1",
                Some("couldn't read `tailscale funnel status --json`"),
                false,
                0,
                false,
                "",
            ),
            row(
                Some("not json"),
                "exit 1",
                Some("couldn't read"),
                false,
                0,
                false,
                "not json",
            ),
            row(Some("{}"), ok_url, None, true, 0, true, ""),
        ];
        for r in cases {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake_tailscale(dir.path(), r.state, r.url_read, r.off_body, r.bg_exit, "");
            let lock = dir.path().join("funnel.lock");
            let result = TunnelHandle::spawn_tailscale_with(
                fake.as_os_str(),
                &lock,
                8081,
                443,
                nothing_live,
            )
            .await;
            let name = format!("{:?} / {} / {}", r.state, r.url_read, r.off_body);
            match (&result, r.err) {
                // The watcher reads this host's vhost, so it must be the bare DNSName.
                (Ok(handle), None) => assert_eq!(
                    handle.funnel.as_ref().map(|route| route.host.as_str()),
                    Some("node.ts.net"),
                    "{name}"
                ),
                (Err(e), Some(phrase)) => assert!(e.to_string().contains(phrase), "{name}: {e}"),
                (other, _) => panic!("{name}: {:?}", other.as_ref().map(|_| "started")),
            }
            // Awaited before the error returns, not left to a thread that may die with the Daemon.
            let calls = argv_log(dir.path());
            assert_eq!(calls.iter().any(|c| c == BG), r.bg, "{name}: {calls:?}");
            assert_eq!(
                calls.iter().filter(|c| *c == OFF).count(),
                r.offs,
                "{name}: {calls:?}"
            );
            let after = std::fs::read_to_string(dir.path().join("funnel-state")).unwrap();
            assert_eq!(
                after.contains(r#""node.ts.net:443":true"#),
                r.public_after,
                "{name}: {after}"
            );
            assert!(after.contains(r.keeps), "{name}: {after}");
        }
    }

    #[cfg(unix)]
    // The test polls the fake's log with real sleeps, so the start needs its own worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_tailscale_start_turns_off_the_funnel_it_switched_on() {
        const OFF: &str = "funnel --https=443 off";
        let count = |calls: &[String], want: &str| calls.iter().filter(|c| *c == want).count();
        // (where the start is blocked when it's cancelled, `off` calls expected)
        let cases = [
            // Cancelled while `--bg` runs: after it applied the config, or before (nothing to undo).
            ("bg", 1),
            ("bg before apply", 0),
            ("url read", 1),
            // The cancel kills the awaited `off`, which may not have run, so Drop sends another.
            ("reset", 2),
        ];
        for (blocked_in, offs) in cases {
            let dir = tempfile::tempdir().unwrap();
            let release = dir.path().join("release");
            let block = format!(
                "while [ ! -f '{}' ]; do sleep 0.05; done",
                release.display()
            );
            let once = dir.path().join("off-once");
            let once = once.display();
            let started = dir.path().join("bg-started");
            let bg_before = if blocked_in == "bg before apply" {
                format!("touch '{}'; {block}", started.display())
            } else {
                String::new()
            };
            let (url_read, off, bg_exit) = match blocked_in {
                "bg" => ("exit 1".to_owned(), String::new(), block.clone()),
                "bg before apply" => ("exit 1".to_owned(), String::new(), String::new()),
                "url read" => (format!("{block}; exit 1"), String::new(), String::new()),
                _ => (
                    "exit 1".to_owned(),
                    format!("if [ ! -f '{once}' ]; then touch '{once}'; {block}; fi"),
                    String::new(),
                ),
            };
            let fake = fake_tailscale(
                dir.path(),
                Some("{}"),
                &url_read,
                &off,
                &bg_exit,
                &bg_before,
            );
            let program = fake.clone();
            let lock = dir.path().join("funnel.lock");
            let start = tokio::spawn(async move {
                TunnelHandle::spawn_tailscale_with(
                    program.as_os_str(),
                    &lock,
                    8081,
                    443,
                    nothing_live,
                )
                .await
            });

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let before = loop {
                let calls = argv_log(dir.path());
                let ready = match blocked_in {
                    // Markers: the config is applied, or the first `off` is under way.
                    "bg" => dir.path().join("bg-applied").exists(),
                    "bg before apply" => started.exists(),
                    "url read" => count(&calls, "status --json") >= 2,
                    _ => dir.path().join("off-once").exists(),
                };
                if ready {
                    break calls;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{blocked_in}: stuck at {calls:?}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            assert!(
                before
                    .iter()
                    .any(|c| c == "funnel --bg --yes --https=443 8081"),
                "{before:?}"
            );
            start.abort();
            // The join resolves once the future is dropped, so Drop's `off` has already run:
            // nothing is left to a thread that could die with the Daemon.
            assert!(start.await.is_err_and(|e| e.is_cancelled()));
            let after = argv_log(dir.path());
            let state = std::fs::read_to_string(dir.path().join("funnel-state")).unwrap();
            std::fs::write(&release, "").unwrap();
            assert_eq!(count(&after, OFF), offs, "{blocked_in}: {after:?}");
            // Turned off, or never applied: either way :443 is empty again.
            assert_eq!(state.trim(), "{}", "{blocked_in}");
        }
    }

    #[test]
    fn only_a_timed_out_probe_refuses_to_pick_a_transport() {
        // (probe, start Funnel, or the error names the way out)
        for (probe, want) in [
            (TailscaleProbe::Available, Some(true)),
            (TailscaleProbe::Unavailable, Some(false)),
            (TailscaleProbe::TimedOut, None),
        ] {
            match probe.use_funnel() {
                Ok(funnel) => assert_eq!(Some(funnel), want, "{probe:?}"),
                Err(e) => {
                    assert_eq!(want, None, "{probe:?}");
                    assert!(e.to_string().contains("--no-tailscale"), "{e}");
                }
            }
        }
    }

    #[cfg(unix)]
    // The test polls the fake's log with real sleeps, so the start needs its own worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_older_failed_start_leaves_a_newer_starts_funnel_alone() {
        const OFF: &str = "funnel --https=443 off";
        let newer = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8080"}}}},"AllowFunnel":{"node.ts.net:443":true}}"#;
        // How the older start ends after the newer one took :443.
        for cancelled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let release = dir.path().join("release");
            let url_read = format!(
                "while [ ! -f '{}' ]; do sleep 0.05; done; exit 1",
                release.display()
            );
            let fake = fake_tailscale(dir.path(), Some("{}"), &url_read, "", "", "");
            let program = fake.clone();
            let lock = dir.path().join("funnel.lock");
            // Start A switches Funnel on for 8081, then waits on its URL read.
            let start = tokio::spawn(async move {
                TunnelHandle::spawn_tailscale_with(
                    program.as_os_str(),
                    &lock,
                    8081,
                    443,
                    nothing_live,
                )
                .await
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while argv_log(dir.path())
                .iter()
                .filter(|c| *c == "status --json")
                .count()
                < 2
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "A never reached its URL read"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // Start B, another daemon on 8080, takes `/` and succeeds.
            std::fs::write(dir.path().join("funnel-state"), newer).unwrap();
            let result = if cancelled {
                start.abort();
                assert!(start.await.is_err_and(|e| e.is_cancelled()));
                None
            } else {
                std::fs::write(&release, "").unwrap();
                Some(start.await.unwrap())
            };
            std::fs::write(&release, "").unwrap();
            let calls = argv_log(dir.path());
            assert_eq!(
                calls.iter().filter(|c| *c == OFF).count(),
                0,
                "{cancelled}: {calls:?}"
            );
            let after = std::fs::read_to_string(dir.path().join("funnel-state")).unwrap();
            assert_eq!(after, newer, "{cancelled}");
            if let Some(result) = result {
                let e = result.err().expect("A fails");
                assert!(e.to_string().contains("The Funnel port changed"), "{e}");
            }
        }
    }

    #[cfg(unix)]
    // The test polls the fake's log with real sleeps, so the starts need their own workers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_start_waits_for_another_daemons_reset_before_turning_funnel_on() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("argv.log");
        let release = dir.path().join("release");
        // Start A's URL read fails; start B's (the 4th `status --json`) succeeds.
        let url_read =
            r#"if [ "$n" = 2 ]; then exit 1; fi; echo '{"Self":{"DNSName":"node.ts.net."}}'"#;
        // A's `off` pauses after its ownership read and before it changes anything.
        let off = format!(
            "touch '{entered}'; while [ ! -f '{release}' ]; do sleep 0.05; done; echo 'off done' >> '{log}'",
            entered = dir.path().join("off-entered").display(),
            release = release.display(),
            log = log.display(),
        );
        let fake = fake_tailscale(dir.path(), Some("{}"), url_read, &off, "", "");
        let lock = dir.path().join("funnel.lock");
        let start = |port: u16| {
            let (program, lock) = (fake.clone(), lock.clone());
            tokio::spawn(async move {
                TunnelHandle::spawn_tailscale_with(
                    program.as_os_str(),
                    &lock,
                    port,
                    443,
                    nothing_live,
                )
                .await
            })
        };
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no {what}: {:?}",
                    argv_log(dir.path())
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let a = start(8081);
        wait("A's off", &|| dir.path().join("off-entered").exists());
        // B is really waiting on the lock A holds, not just on its way to it.
        let b = start(8080);
        wait("B blocked on the lock", &|| {
            CONTENDED_FUNNEL_LOCKS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&lock)
        });
        std::fs::write(&release, "").unwrap();
        assert!(a.await.unwrap().is_err());
        let b = b.await.unwrap().expect("B starts once A's reset is done");
        assert_eq!(b.url, "https://node.ts.net");

        let calls = argv_log(dir.path());
        let at = |want: &str| calls.iter().position(|c| c == want).unwrap_or(usize::MAX);
        // B's pre-flight (the third `funnel status`, after A's pre-flight and reset read) and its
        // `--bg` both come after A's `off` finished.
        let b_preflight = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| *c == "funnel status --json")
            .nth(2)
            .map_or(usize::MAX, |(i, _)| i);
        assert!(at("off done") < b_preflight, "{calls:?}");
        assert!(
            at("off done") < at("funnel --bg --yes --https=443 8080"),
            "{calls:?}"
        );
        let state = std::fs::read_to_string(dir.path().join("funnel-state")).unwrap();
        assert!(
            state.contains("127.0.0.1:8080") && !state.contains("8081"),
            "{state}"
        );
    }

    /// A fake that answers gets a deadline no load can reach, so only a wedged one times out.
    const ANSWERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(60);
    const WEDGE_BOUND: std::time::Duration = std::time::Duration::from_secs(1);

    /// Runs `probe` with the deadline for `wedged`. A wedged fake sleeps 600s, so a probe that
    /// returns in under a minute gave up at its deadline instead of waiting for the child, at
    /// any machine load.
    #[cfg(unix)]
    fn bounded_probe<T>(
        wedged: bool,
        what: &str,
        probe: impl FnOnce(std::time::Duration) -> T,
    ) -> T {
        let timeout = if wedged { WEDGE_BOUND } else { ANSWERS_WITHIN };
        let started = std::time::Instant::now();
        let got = probe(timeout);
        let took = started.elapsed();
        if wedged {
            assert!(
                (WEDGE_BOUND..std::time::Duration::from_secs(60)).contains(&took),
                "{what}: took {took:?}"
            );
        }
        got
    }

    #[cfg(unix)]
    #[test]
    fn a_wedged_tailscale_times_out_within_the_probe_bound() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // (script body, probe)
        let cases = [
            ("exit 0", TailscaleProbe::Available),
            // Not logged in.
            (
                "[ \"$1\" = status ] && exit 1; exit 0",
                TailscaleProbe::Unavailable,
            ),
            // Wedged tailscaled: neither the Daemon nor the TUI may take it for "unavailable".
            (
                "[ \"$1\" = status ] && exec sleep 600; exit 0",
                TailscaleProbe::TimedOut,
            ),
            ("exec sleep 600", TailscaleProbe::TimedOut),
        ];
        for (i, (body, probe)) in cases.into_iter().enumerate() {
            let fake = tmp.path().join(format!("tailscale-{i}"));
            std::fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let wedged = probe == TailscaleProbe::TimedOut;
            let sync = bounded_probe(wedged, &format!("sync: {body}"), |timeout| {
                tailscale_probe_sync_with(
                    fake.as_os_str(),
                    timeout,
                    &tokio_util::sync::CancellationToken::new(),
                )
            });
            assert_eq!(sync, probe, "sync: {body}");
            // The Daemon's async probe gets the same bound.
            let r#async = bounded_probe(wedged, &format!("async: {body}"), |timeout| {
                runtime.block_on(tailscale_probe_with(fake.as_os_str(), timeout))
            });
            assert_eq!(r#async, probe, "async: {body}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_wedged_funnel_capability_probe_is_timed_out_not_disabled() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let cap =
            r#"{"Self":{"CapMap":{"https://tailscale.com/cap/funnel-ports?ports=443":null}}}"#;
        // (script body, capability)
        let cases = [
            (format!("echo '{cap}'"), FunnelCapability::Enabled),
            (
                r#"echo '{"Self":{"CapMap":{}}}'"#.to_string(),
                FunnelCapability::NotEnabled,
            ),
            ("exit 1".to_string(), FunnelCapability::NotEnabled),
            ("echo not json".to_string(), FunnelCapability::NotEnabled),
            ("exec sleep 600".to_string(), FunnelCapability::TimedOut),
        ];
        for (i, (body, want)) in cases.into_iter().enumerate() {
            let fake = tmp.path().join(format!("tailscale-{i}"));
            std::fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let got = bounded_probe(want == FunnelCapability::TimedOut, &body, |timeout| {
                tailscale_funnel_cap_sync_with(
                    fake.as_os_str(),
                    timeout,
                    &tokio_util::sync::CancellationToken::new(),
                )
            });
            assert_eq!(got, want, "{body}");
        }
    }

    // The telemetry `serve_mode` signal reads `mode_label()`, so a named
    // Cloudflare tunnel must bucket to "tunnel" rather than leak the configured
    // tunnel name (#1885).
    #[test]
    fn mode_label_is_closed_and_never_leaks_tunnel_name() {
        assert_eq!(TunnelKind::Quick.mode_label(), "tunnel");
        assert_eq!(
            TunnelKind::Named {
                tunnel_name: "my-secret-corp-tunnel".to_string(),
            }
            .mode_label(),
            "tunnel",
        );
        assert_eq!(TunnelKind::Tailscale.mode_label(), "tailscale");
        assert_eq!(TunnelKind::Tailnet.mode_label(), "tailnet");
    }

    #[test]
    fn extracts_tunnel_and_funnel_urls_from_tool_output() {
        let tunnel = [
            (
                "2026-04-12T12:00:00Z INF +-------------------------------------------------------------------+",
                None,
            ),
            (
                "2026-04-12T12:00:01Z INF |  https://random-words-here.trycloudflare.com  |",
                Some("https://random-words-here.trycloudflare.com"),
            ),
            ("INF Starting tunnel subsystem", None),
            ("https://example.com not a tunnel", None),
            (
                "Visit https://abc-def.trycloudflare.com.",
                Some("https://abc-def.trycloudflare.com"),
            ),
        ];
        for (line, want) in tunnel {
            assert_eq!(extract_tunnel_url(line).as_deref(), want, "{line}");
        }
        let funnel = [
            (
                "         https://login.tailscale.com/f/funnel?node=n6ADBuFYMT11CNTRL",
                Some("https://login.tailscale.com/f/funnel?node=n6ADBuFYMT11CNTRL"),
            ),
            (
                "         https://login.tailscale.com/f/funnel?node=abc   ",
                Some("https://login.tailscale.com/f/funnel?node=abc"),
            ),
            ("https://login.tailscale.com/admin", None),
            ("no url here", None),
        ];
        for (line, want) in funnel {
            assert_eq!(
                extract_funnel_activation_url(line).as_deref(),
                want,
                "{line}"
            );
        }
    }

    #[test]
    fn only_a_missing_funnel_marker_means_ours() {
        for (contents, want) in [
            (None, FunnelReach::Ours),
            (Some("tailnet\n"), FunnelReach::Tailnet),
            (Some("lost\n"), FunnelReach::Lost),
            (Some("unknown\n"), FunnelReach::Unknown),
            (Some("public\n"), FunnelReach::Public),
            (Some(""), FunnelReach::Unknown),
            (Some("garbage"), FunnelReach::Unknown),
        ] {
            assert_eq!(FunnelReach::from_marker(contents), want, "{contents:?}");
        }
    }

    #[test]
    fn proxy_is_loopback_accepts_only_local_forms() {
        for (url, want) in [
            ("http://127.0.0.1:8080", true),
            ("http://localhost:3000", true),
            ("https://127.0.0.1", true),
            ("http://[::1]:8080", true),
            ("http://100.64.0.1:8080", false),
            ("http://example.com", false),
            ("http://192.168.1.5:8080", false),
        ] {
            assert_eq!(proxy_is_loopback(url), want, "{url}");
        }
    }

    #[test]
    fn every_status_read_looks_only_at_the_funnel_port() {
        let out = |stdout: &str| std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        // Another user's live daemon on :443, and this daemon's route on :8443.
        let doc = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8080"}}},"node.ts.net:8443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}},"AllowFunnel":{"node.ts.net:443":true,"node.ts.net:8443":true}}"#;
        let parsed: serde_json::Value = serde_json::from_str(doc).unwrap();
        let status = out(doc);
        let live = |proxy: &str| proxy.ends_with(":8080");
        // (https port, preflight refuses, ownership, root's reach, root proxies)
        for (https, refuses, ownership, ours, proxies) in [
            (
                443,
                true,
                FunnelOwnership::Changed,
                FunnelReach::Lost,
                vec!["http://127.0.0.1:8080"],
            ),
            (
                8443,
                false,
                FunnelOwnership::Ours,
                FunnelReach::Ours,
                vec!["http://127.0.0.1:8081"],
            ),
            (
                10000,
                false,
                FunnelOwnership::Gone,
                FunnelReach::Lost,
                vec![],
            ),
        ] {
            let preflight = funnel_preflight(&parsed, 8081, https, &all_ports(), &live);
            assert_eq!(
                matches!(preflight, FunnelPreflight::Refuse(_)),
                refuses,
                "{https}: {preflight:?}"
            );
            assert_eq!(
                funnel_ownership(Some(&status), 8081, https),
                ownership,
                "{https}"
            );
            assert_eq!(
                root_is_ours(Some(&status), "node.ts.net", 8081, https),
                Some(ours),
                "{https}"
            );
            assert_eq!(root_proxies(&parsed, https), proxies, "{https}");
            assert_eq!(
                funnel_off_args(https),
                [
                    "funnel".to_string(),
                    format!("--https={https}"),
                    "off".into()
                ]
            );
        }
        // 8443 ends in 443 but is a different port.
        assert!(!on_port("node.ts.net:8443", 443));
        assert!(on_port("443", 443) && on_port("node.ts.net:443", 443));
        assert_eq!(funnel_url("node.ts.net", 443), "https://node.ts.net");
        assert_eq!(funnel_url("node.ts.net", 8443), "https://node.ts.net:8443");
    }

    #[test]
    fn a_refusal_names_a_funnel_port_with_nothing_on_it() {
        let web = |ports: &[u16]| -> serde_json::Map<_, _> {
            ports
                .iter()
                .map(|p| {
                    (
                        format!("node.ts.net:{p}"),
                        serde_json::json!({"Handlers": {"/": {"Text": "hi"}}}),
                    )
                })
                .collect()
        };
        // A foreground session's config sits under its IPN bus session id.
        let taken = |ports: &[u16], foreground: &[u16]| {
            let tcp: serde_json::Map<_, _> = foreground
                .iter()
                .map(|p| (p.to_string(), serde_json::json!({"HTTPS": true})))
                .collect();
            serde_json::json!({
                "Web": web(ports),
                "Foreground": {"sess-1": {"TCP": tcp, "Web": web(foreground)}},
            })
        };
        let only = |ports: &str| vec![format!("{FUNNEL_CAP_PREFIX}?ports={ports}")];
        // (ports with config, ports a foreground session holds, the refused port, the tailnet's
        // caps, the port the hint names)
        for (used, foreground, https, caps, hint) in [
            (&[443][..], &[][..], 443, all_ports(), Some(8443)),
            (&[443, 8443], &[], 443, all_ports(), Some(10000)),
            (&[443], &[8443], 443, all_ports(), Some(10000)),
            (&[8443], &[], 8443, all_ports(), Some(443)),
            (&[443, 8443, 10000], &[], 443, all_ports(), None),
            // Every allowed port is taken, the last one by a foreground session.
            (&[443, 8443], &[10000], 443, all_ports(), None),
            (&[443], &[8443], 443, only("443,8443"), None),
            // A free port the tailnet doesn't allow is never named.
            (&[443], &[], 443, only("443"), None),
            (&[443], &[], 443, only("443,10000"), Some(10000)),
        ] {
            let FunnelPreflight::Refuse(why) =
                funnel_preflight(&taken(used, foreground), 8081, https, &caps, &|_| false)
            else {
                panic!("{used:?} {caps:?}: a text handler is refused");
            };
            // The cleanup it names clears only the refused port.
            assert!(
                why.contains(&format!("Run `tailscale funnel --https={https} off`"))
                    && !why.contains("reset"),
                "{used:?}: {why}"
            );
            match hint {
                Some(free) => assert!(
                    why.ends_with(&format!(
                        "Port {free} has no Funnel config, so `--funnel-port {free}` would start \
                         one there."
                    )),
                    "{used:?} {caps:?}: {why}"
                ),
                None => assert!(!why.contains("--funnel-port"), "{used:?} {caps:?}: {why}"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_funnel_port_check_refuses_before_anything_starts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tailscale");
        let script = |body: &str| {
            std::fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let status = format!(r#"{{"Self":{{"CapMap":{{"{FUNNEL_CAP_PREFIX}?ports=443":null}}}}}}"#);
        script(&format!("echo '{status}'"));
        let check = |port| check_funnel_port(fake.as_os_str(), port);
        assert_eq!(check(443).await.unwrap().len(), 1);
        let refused = check(8443).await.unwrap_err().to_string();
        assert!(
            refused.contains("allows Tailscale Funnel only on ports 443, not port 8443"),
            "{refused}"
        );
        script("exit 1");
        let off = check(443).await.unwrap_err().to_string();
        assert!(off.starts_with("Tailscale Funnel is not enabled"), "{off}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_hung_tailscale_fails_the_funnel_port_check_at_the_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tailscale");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        let err =
            check_funnel_port_within(fake.as_os_str(), 443, std::time::Duration::from_millis(200))
                .await
                .unwrap_err()
                .to_string();
        assert!(err.contains("didn't answer"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn only_a_port_the_tailnet_lists_may_take_the_funnel() {
        let cap = |query: &str| vec![format!("{FUNNEL_CAP_PREFIX}{query}")];
        // (cap keys, port, refusal)
        for (caps, port, refusal) in [
            (cap("?ports=443,8443,10000"), 8443, None),
            (cap("?ports=443"), 443, None),
            (cap("?ports=443"), 8443, Some("ports 443")),
            (cap("?ports=8443-10000"), 10000, None),
            (cap("?ports=8443-10000"), 443, Some("ports 8443-10000")),
            (cap("?ports=443%2C8443"), 8443, None),
            (cap("?other=1&ports=10000"), 10000, None),
            // Tailscale's own check allows no port without a list.
            (cap(""), 443, Some("no port")),
            (cap("?ports="), 443, Some("no port")),
            (
                [cap("?ports=443"), cap("?ports=10000")].concat(),
                10000,
                None,
            ),
        ] {
            let got = funnel_port_refusal(&caps, port);
            match refusal {
                None => assert_eq!(got, None, "{caps:?} {port}"),
                Some(want) => assert!(
                    got.as_deref().is_some_and(|got| got.starts_with(want)),
                    "{caps:?} {port}: {got:?}"
                ),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_on_another_funnel_port_runs_advertises_and_resets_there() {
        let ok_url = r#"echo '{"Self":{"DNSName":"node.ts.net."}}'"#;
        // Another user's live daemon holds :443; it doesn't stop a start on 8443.
        let other_on_443 = r#"{"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8080"}}}},"AllowFunnel":{"node.ts.net:443":true}}"#;
        // (state, https port, URL read, Ok(url) or Err(phrase), the calls that must appear)
        for (state, https, url_read, want, calls) in [
            (
                other_on_443,
                8443,
                ok_url,
                Ok("https://node.ts.net:8443"),
                &["funnel --bg --yes --https=8443 8081"][..],
            ),
            (
                "{}",
                8443,
                "exit 1",
                Err("tailscale status"),
                &[
                    "funnel --bg --yes --https=8443 8081",
                    "funnel --https=8443 off",
                ],
            ),
            (
                other_on_443,
                10000,
                ok_url,
                Err("only on ports 443,8443, not port 10000"),
                &[],
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let fake = fake_tailscale(dir.path(), Some(state), url_read, "", "", "");
            let lock = dir.path().join("funnel.lock");
            let result = TunnelHandle::spawn_tailscale_with(
                fake.as_os_str(),
                &lock,
                8081,
                https,
                |addr: String| async move { addr.ends_with(":8080") },
            )
            .await;
            let log = argv_log(dir.path());
            match (result, want) {
                (Ok(handle), Ok(url)) => {
                    assert_eq!(handle.url, url);
                    assert_eq!(
                        handle.funnel.as_ref().map(|f| f.host.as_str()),
                        Some("node.ts.net")
                    );
                }
                (Err(e), Err(phrase)) => assert!(e.to_string().contains(phrase), "{https}: {e}"),
                (result, _) => panic!("{https}: {:?}", result.map(|h| h.url)),
            }
            for call in calls {
                assert!(log.iter().any(|c| c == call), "{https}: {call} in {log:?}");
            }
            if calls.is_empty() {
                assert!(!log.iter().any(|c| c.starts_with("funnel --bg")), "{log:?}");
            }
            if state == other_on_443 {
                let after = std::fs::read_to_string(dir.path().join("funnel-state")).unwrap();
                assert!(
                    after.contains("127.0.0.1:8080"),
                    "{https}: :443 kept: {after}"
                );
            }
        }
    }

    const TAILNET_ROUTE: &str = r#"{"TCP":{"443":{"HTTPS":true}},"Web":{"node.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8081"}}}}}"#;

    /// A fake `tailscale` for `--tailnet`: `serve status --json` prints the state file (`None`
    /// makes it fail), `serve --bg` writes this daemon's route and then runs `bg_exit`, and
    /// `serve --https=443 off` empties the state. Every call's arguments are logged.
    #[cfg(unix)]
    fn fake_tailnet(
        dir: &std::path::Path,
        state: Option<&str>,
        bg_exit: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join("tailscale");
        let state_file = dir.join("serve-state");
        std::fs::write(&state_file, state.unwrap_or("{}")).unwrap();
        let status = if state.is_some() {
            format!("cat '{}'", state_file.display())
        } else {
            "exit 1".to_owned()
        };
        let route = TAILNET_ROUTE.replace("http://127.0.0.1:8081", "$4");
        let script = r#"#!/bin/sh
echo "$*" >> '@LOG@'
case "$*" in
  "status --json") echo '{"Self":{"DNSName":"node.ts.net."}}' ;;
  "serve status --json") @STATUS@ ;;
  "serve --bg "*)
    echo "@ROUTE@" > '@STATE@'
    @BG_EXIT@ ;;
  "serve --https=443 off") echo '{}' > '@STATE@' ;;
  *) exit 0 ;;
esac
"#
        .replace("@LOG@", &dir.join("argv.log").display().to_string())
        .replace("@STATUS@", &status)
        .replace("@ROUTE@", &route.replace('"', "\\\""))
        .replace("@STATE@", &state_file.display().to_string())
        .replace("@BG_EXIT@", bg_exit);
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[cfg(unix)]
    async fn start_tailnet(
        dir: &std::path::Path,
        state: Option<&str>,
        bg_exit: &str,
    ) -> anyhow::Result<TunnelHandle> {
        let fake = fake_tailnet(dir, state, bg_exit);
        TunnelHandle::spawn_tailnet_with(fake.as_os_str(), &dir.join("lock"), 8081).await
    }

    #[cfg(unix)]
    const SERVE_BG: &str = "serve --bg --https=443 http://127.0.0.1:8081";
    #[cfg(unix)]
    const SERVE_OFF: &str = "serve --https=443 off";

    #[cfg(unix)]
    #[tokio::test]
    async fn an_empty_port_443_starts_a_private_serve_route_and_shutdown_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start_tailnet(dir.path(), Some("{}"), "").await.unwrap();
        assert_eq!(handle.url, "https://node.ts.net");
        assert_eq!(handle.mode_label(), "tailnet");
        assert!(handle.is_stable_origin());
        let calls = argv_log(dir.path());
        assert!(calls.iter().any(|c| c == SERVE_BG), "{calls:?}");
        assert!(
            calls
                .iter()
                .all(|c| !c.starts_with("funnel") && c != SERVE_OFF),
            "{calls:?}"
        );

        // Still this daemon's route: shutdown removes it.
        std::fs::write(dir.path().join("serve-state"), TAILNET_ROUTE).unwrap();
        handle.shutdown().await;
        assert_eq!(
            argv_log(dir.path()).last().map(String::as_str),
            Some(SERVE_OFF)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_leaves_a_route_that_is_no_longer_this_daemons() {
        let public =
            TAILNET_ROUTE.replace("}}}}}", "}}}},\"AllowFunnel\":{\"node.ts.net:443\":true}}");
        let other = TAILNET_ROUTE.replace("8081", "9999");
        for (what, changed) in [("another backend", other), ("made public", public)] {
            let dir = tempfile::tempdir().unwrap();
            let handle = start_tailnet(dir.path(), Some("{}"), "").await.unwrap();
            std::fs::write(dir.path().join("serve-state"), &changed).unwrap();
            handle.shutdown().await;
            assert!(
                !argv_log(dir.path()).iter().any(|c| c == SERVE_OFF),
                "{what}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_handle_dropped_without_shutdown_removes_its_route_unless_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start_tailnet(dir.path(), Some("{}"), "").await.unwrap();
        std::fs::write(dir.path().join("serve-state"), TAILNET_ROUTE).unwrap();
        drop(handle);
        assert_eq!(
            argv_log(dir.path()).last().map(String::as_str),
            Some(SERVE_OFF)
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("serve-state"))
                .unwrap()
                .trim(),
            "{}"
        );

        let dir = tempfile::tempdir().unwrap();
        let handle = start_tailnet(dir.path(), Some("{}"), "").await.unwrap();
        std::fs::write(
            dir.path().join("serve-state"),
            TAILNET_ROUTE.replace("8081", "9999"),
        )
        .unwrap();
        drop(handle);
        assert!(!argv_log(dir.path()).iter().any(|c| c == SERVE_OFF));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_removes_the_route_once_and_drop_does_not_repeat_it() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start_tailnet(dir.path(), Some("{}"), "").await.unwrap();
        std::fs::write(dir.path().join("serve-state"), TAILNET_ROUTE).unwrap();
        handle.shutdown().await;
        let calls = argv_log(dir.path());
        assert_eq!(calls.iter().filter(|c| *c == SERVE_OFF).count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_leaves_the_route_when_the_status_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let handle = start_tailnet(dir.path(), Some("{}"), "").await.unwrap();
        // The fake's `cat` of the state file now fails.
        std::fs::remove_file(dir.path().join("serve-state")).unwrap();
        handle.shutdown().await;
        assert!(!argv_log(dir.path()).iter().any(|c| c == SERVE_OFF));
    }

    #[cfg(unix)]
    fn status_output(json: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(0),
            stdout: json.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_an_exact_proxy_target_is_a_route_aoe_may_remove() {
        for (proxy, ours) in [
            ("http://127.0.0.1:8081", true),
            ("http://127.0.0.1:8081/", true),
            ("http://127.0.0.1:8081/other", false),
            ("http://127.0.0.1:8081?x=1", false),
            ("https://127.0.0.1:8081", false),
        ] {
            let out = status_output(&TAILNET_ROUTE.replace("http://127.0.0.1:8081", proxy));
            assert_eq!(
                tailnet_route_is_ours(Some(&out), 8081, "node.ts.net:443"),
                ours,
                "{proxy}"
            );
        }

        // The same backend under another vhost (a renamed node) is not ours.
        for (vhost, ours) in [("node.ts.net:443", true), ("renamed.ts.net:443", false)] {
            let out = status_output(&TAILNET_ROUTE.replace("node.ts.net:443", vhost));
            assert_eq!(
                tailnet_route_is_ours(Some(&out), 8081, "node.ts.net:443"),
                ours,
                "{vhost}"
            );
        }

        // Funnel's check stays prefix-tolerant on the path.
        let out = status_output(&TAILNET_ROUTE.replace("8081\"", "8081/other\""));
        assert_eq!(
            funnel_ownership(Some(&out), 8081, TAILNET_HTTPS_PORT),
            FunnelOwnership::Ours
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unparsable_status_is_a_removal_failure_and_never_runs_off() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tailscale");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho 'not json'\n",
            dir.path().join("argv.log").display()
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let result = remove_tailnet_route(
            fake.as_os_str(),
            8081,
            "node.ts.net:443",
            std::time::Duration::from_secs(5),
        );
        let err = result.expect_err("an unparsable status must be an error");
        assert!(err.contains("valid JSON"), "{err}");
        assert_eq!(argv_log(dir.path()), ["serve status --json"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_status_then_a_slow_off_share_one_removal_budget() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tailscale");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{log}'
case "$*" in
  "serve status --json") sleep 0.1; echo '{route}' ;;
  "serve --https=443 off") exec sleep 30 ;;
esac
"#,
            log = dir.path().join("argv.log").display(),
            route = TAILNET_ROUTE,
        );
        std::fs::write(&fake, script).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _diag = crate::test_diag::on_panic("tunnel removal budget", || {
            format!("argv log: {:?}", argv_log(dir.path()))
        });

        // Each call alone fits a fixed per-call timeout; together they must not exceed the budget.
        let budget = std::time::Duration::from_secs(2);
        let started = std::time::Instant::now();
        let result = remove_tailnet_route(fake.as_os_str(), 8081, "node.ts.net:443", budget);
        let elapsed = started.elapsed();
        assert!(result.is_err(), "{result:?}");
        assert!(
            elapsed < budget + std::time::Duration::from_secs(2),
            "removal took {elapsed:?} for a {budget:?} budget"
        );
        assert_eq!(argv_log(dir.path()), ["serve status --json", SERVE_OFF]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_start_refuses_a_port_443_that_has_any_config_and_runs_nothing() {
        let funnel = r#"{"AllowFunnel":{"node.ts.net:443":true}}"#;
        let foreground = r#"{"Foreground":{"s":{"TCP":{"443":{"HTTPS":true}}}}}"#;
        let cases = [
            ("funnel", Some(funnel), "Serve or Funnel config"),
            (
                "identical route",
                Some(TAILNET_ROUTE),
                "Serve or Funnel config",
            ),
            ("foreground", Some(foreground), "Serve or Funnel config"),
            ("unreadable", None, "couldn't read"),
        ];
        for (what, state, phrase) in cases {
            let dir = tempfile::tempdir().unwrap();
            let err = start_tailnet(dir.path(), state, "").await.err().unwrap();
            assert!(format!("{err:#}").contains(phrase), "{what}: {err:#}");
            let calls = argv_log(dir.path());
            assert!(
                calls.iter().all(|c| !c.starts_with("serve --")),
                "{what}: {calls:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_start_removes_the_route_it_added() {
        let dir = tempfile::tempdir().unwrap();
        let err = start_tailnet(dir.path(), Some("{}"), "exit 1")
            .await
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("tailscale serve exited"),
            "{err:#}"
        );
        let calls = argv_log(dir.path());
        assert_eq!(
            calls.iter().filter(|c| *c == SERVE_OFF).count(),
            1,
            "{calls:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("serve-state"))
                .unwrap()
                .trim(),
            "{}"
        );
    }
}
