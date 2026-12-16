//! `aoe serve` command -- start a web dashboard for remote session access

use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use std::future::Future;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Mutex;

/// How the dashboard authenticates HTTP/WS requests.
///
/// `Token` is the historical default: a random URL token gates every
/// request. `Passphrase` drops the token gate but keeps the passphrase
/// login wall as the sole human gate (useful behind a reverse proxy
/// where pasting a token URL on mobile is too high friction).
/// `None` disables both, equivalent to legacy `--no-auth`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[value(rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    Token,
    Passphrase,
    None,
}

impl AuthMode {
    /// CLI string form, matching what `--auth=<MODE>` accepts. The
    /// match arms are kept in lockstep with clap's `value(rename_all =
    /// "lowercase")` derive by the `auth_mode_cli_str_matches_clap`
    /// unit test, which round-trips each string through `ValueEnum`.
    pub(crate) fn as_cli_str(self) -> &'static str {
        match self {
            AuthMode::Token => "token",
            AuthMode::Passphrase => "passphrase",
            AuthMode::None => "none",
        }
    }
}

#[derive(Args)]
pub struct ServeArgs {
    /// Serve the private local API without opening TCP or a dashboard.
    #[arg(long, conflicts_with_all = ["remote", "tailnet", "behind_proxy", "port", "host", "auth", "no_auth", "no_open", "passphrase", "passphrase_stdin", "allowed_host", "allowed_origin"])]
    pub core_only: bool,

    /// Port to listen on. Falls back to the `AOE_SERVE_PORT` environment
    /// variable, then `[serve] port` in config.toml, then 8080 (debug builds
    /// default to 8081 so a `cargo run` instance does not collide with an
    /// installed release `aoe`).
    #[arg(long)]
    pub port: Option<u16>,

    /// Host/IP to bind to (use 0.0.0.0 for LAN/VPN access)
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Authentication mode: `token` (default, random URL token),
    /// `passphrase` (no token URL, passphrase login wall only),
    /// or `none` (no auth at all, requires --behind-proxy or --tailnet).
    /// Mutually exclusive with --no-auth (which aliases --auth=none).
    #[arg(long, value_enum, conflicts_with = "no_auth")]
    pub auth: Option<AuthMode>,

    /// Disable authentication (requires --behind-proxy or --tailnet).
    /// Alias for --auth=none.
    #[arg(long)]
    pub no_auth: bool,

    /// Mark this server as sitting behind a reverse proxy that
    /// terminates TLS upstream. Sets cookies as `; Secure` and trusts
    /// the `X-Forwarded-For` header from loopback peers. Does NOT auto-spawn a tunnel (unlike --remote).
    /// Satisfies the requirement for --auth=passphrase or --auth=none
    /// on a non-loopback bind, as does --tailnet.
    #[arg(long)]
    pub behind_proxy: bool,

    /// Accept plain HTTP from non-loopback peers. By default the server answers
    /// those with 426 before authentication: bearer tokens and passphrases would
    /// cross the network in the clear. A TLS proxy or tunnel in front of a
    /// loopback listener (`--behind-proxy`, `--remote`) needs no opt-out. This
    /// applies to this bind only, is never inferred from the address, and is
    /// logged at every start.
    #[arg(long)]
    pub dangerously_allow_plaintext_remote: bool,

    /// Extra `Host` header value to accept (repeatable). The DNS-rebinding
    /// gate trusts loopback, any routable IP-literal `Host` (LAN/tailnet IPs
    /// can't be rebound), and a non-wildcard `--host` by default. A browser
    /// `Origin` is accepted without `--allowed-origin` only when it is
    /// allowlisted or has the exact same authority as `Host`; add a HOSTNAME
    /// or mDNS name here when serving behind a reverse proxy, a custom tunnel,
    /// or by name when binding `0.0.0.0` (access by IP needs no flag).
    /// Auto-injected tunnel hosts (`--remote`) need no flag.
    #[arg(long = "allowed-host", value_name = "HOST")]
    pub allowed_host: Vec<String>,

    /// Extra browser `Origin` to accept (repeatable, full origin
    /// `scheme://host[:port]`, e.g. `https://aoe.example.com:8443`). Needed
    /// only for a reverse proxy on a nonstandard port; standard 80/443 origins
    /// for `--allowed-host` entries are derived automatically.
    #[arg(long = "allowed-origin", value_name = "ORIGIN")]
    pub allowed_origin: Vec<String>,

    /// Read-only mode: view terminals but cannot send keystrokes
    #[arg(long)]
    pub read_only: bool,

    /// CityHall client mode: a locked-down, composer-first dashboard for
    /// non-technical users (structured view only; no terminal/diff/project
    /// management). Equivalent to `AOE_CITYHALL_MODE=1`; the flag is what the
    /// daemon replays to its restart child so the mode survives `aoe update`
    /// and `aoe serve --restart`. See #7.
    #[arg(long)]
    pub cityhall: bool,

    /// Expose the daemon over a public HTTPS tunnel. Prefers Tailscale
    /// Funnel when `tailscale` is installed and logged in (stable
    /// `.ts.net` URL, installable PWAs survive restarts). Falls back to a
    /// Cloudflare quick tunnel otherwise (fresh URL on every restart).
    #[arg(long)]
    pub remote: bool,

    /// Use a named Cloudflare Tunnel (requires prior `cloudflared tunnel create`).
    /// Takes precedence over Tailscale auto-detection.
    #[arg(long, requires = "remote")]
    pub tunnel_name: Option<String>,

    /// Skip Tailscale Funnel auto-detection and go straight to Cloudflare.
    /// Useful if you have Tailscale installed for unrelated reasons.
    #[arg(long, requires = "remote")]
    pub no_tailscale: bool,

    /// Hostname for a named tunnel (e.g., aoe.example.com)
    #[arg(long, requires = "tunnel_name")]
    pub tunnel_url: Option<String>,

    /// Public HTTPS port for Tailscale Funnel: 443, 8443 or 10000, so a second
    /// daemon on this machine can have its own Funnel. Falls back to
    /// `[serve] funnel_port`, then 443.
    #[arg(
        long,
        value_name = "PORT",
        requires = "remote",
        conflicts_with_all = ["no_tailscale", "tunnel_name"],
    )]
    pub funnel_port: Option<crate::session::config::FunnelPort>,

    /// Serve HTTPS at `https://<machine>.<tailnet>.ts.net`, reachable only
    /// from inside your tailnet, with `tailscale serve` (not Funnel). Binds
    /// loopback and removes the route on stop. Refuses to start when port 443
    /// already has any Tailscale Serve or Funnel config.
    #[arg(
        long,
        conflicts_with_all = [
            "remote", "behind_proxy", "no_tailscale", "tunnel_name", "tunnel_url", "funnel_port",
        ],
    )]
    pub tailnet: bool,

    /// Deprecated: the Daemon starts in the background by default.
    #[arg(long, conflicts_with = "foreground")]
    pub daemon: bool,

    /// Stay attached to this terminal instead of starting the Daemon in the
    /// background. Use it under systemd, launchd or a container.
    #[arg(long)]
    pub foreground: bool,

    /// Stop a running daemon
    #[arg(long)]
    pub stop: bool,

    /// Print the local daemon's PID, mode, URLs, and log path. With
    /// `AOE_DAEMON_URL` set, report the remote daemon's reachability and
    /// token state instead. Exits non-zero when no daemon is running.
    /// Useful for shell scripts that want to know whether a daemon is up
    /// without parsing `ps`.
    ///
    /// `--status` is read-only and incompatible with every flag that
    /// would change daemon state (`--stop`, `--daemon`, `--foreground`, `--remote`, `--tailnet`) or
    /// the bind config of a fresh daemon (`--no-auth`, `--auth`,
    /// `--behind-proxy`, `--read-only`, `--passphrase`, `--passphrase-stdin`, `--port`,
    /// `--tunnel-name`, `--no-tailscale`, `--tunnel-url`, `--funnel-port`, `--no-open`,
    /// `--allowed-host`, `--allowed-origin`).
    /// Clap reports the misuse instead of silently ignoring the extras.
    #[arg(
        long,
        conflicts_with_all = [
            "stop", "daemon", "foreground", "remote", "tailnet", "restart",
            "no_auth", "auth", "behind_proxy", "dangerously_allow_plaintext_remote",
            "read_only", "cityhall", "passphrase", "passphrase_stdin", "port",
            "tunnel_name", "no_tailscale", "tunnel_url", "funnel_port", "no_open",
            "allowed_host", "allowed_origin",
        ],
    )]
    pub status: bool,

    /// Require a passphrase for login (second-factor auth).
    /// Can also be set via AOE_SERVE_PASSPHRASE environment variable.
    /// --remote needs at least 8 characters. Single-quote a value with shell
    /// characters such as $, & or |: --passphrase '$X%G&TEST.demo'.
    #[arg(long)]
    pub passphrase: Option<String>,

    /// Read the passphrase from one line of piped stdin; a terminal is refused.
    /// Recommended over --passphrase, which is visible in shell history and
    /// process listings.
    #[arg(long, conflicts_with = "passphrase")]
    pub passphrase_stdin: bool,

    /// Do not open the dashboard in the default browser at startup.
    /// It never opens in a build with no dashboard bundle, under --daemon,
    /// --remote or --tailnet, or when no browser the user could see is
    /// reachable: over SSH without a forwarded display, or on Linux/BSD with no
    /// display server.
    /// `BROWSER` overrides that check on platforms whose launcher reads it,
    /// which excludes macOS.
    #[arg(long)]
    pub no_open: bool,

    /// Internal marker for a detached child; selects daemon logging.
    #[arg(long, hide = true)]
    pub daemon_child: bool,

    /// Preserve missing defaults only during automatic read acquisition.
    #[arg(long, hide = true, requires = "daemon_child")]
    pub read_acquisition: bool,

    /// Restart the running managed daemon with its recorded policy.
    /// Missing credentials are rejected before stopping it.
    #[arg(
        long,
        conflicts_with_all = [
            "stop", "status", "daemon", "foreground", "daemon_child", "core_only", "remote", "tailnet", "rollback",
            "no_auth", "auth", "behind_proxy", "dangerously_allow_plaintext_remote",
            "read_only", "cityhall", "passphrase", "passphrase_stdin", "port", "host",
            "tunnel_name", "no_tailscale", "tunnel_url", "funnel_port", "no_open",
            "allowed_host", "allowed_origin",
        ],
    )]
    pub restart: bool,

    /// Restore the retained managed launch, including a core replaced by the dashboard.
    #[arg(long, conflicts_with_all = [
        "stop", "status", "restart", "daemon", "foreground", "daemon_child", "core_only",
        "remote", "tailnet", "no_auth", "auth", "behind_proxy", "read_only", "cityhall",
        "passphrase", "passphrase_stdin", "port", "host", "tunnel_name", "no_tailscale",
        "tunnel_url", "funnel_port", "no_open", "allowed_host", "allowed_origin",
    ])]
    pub rollback: bool,
}

#[derive(Clone, Copy)]
enum LaunchMode {
    CoreOnly,
    Tcp,
}

impl ServeArgs {
    /// Consume CLI-only secret inputs before any daemon lock is taken.
    pub fn take_cli_secrets(&mut self) -> Result<()> {
        if self.passphrase_stdin && std::io::stdin().is_terminal() {
            bail!(
                "--passphrase-stdin needs piped input (stdin is a terminal, so the passphrase \
                 would be echoed); pipe it, e.g. `pass show aoe | aoe serve --passphrase-stdin`, \
                 or set AOE_SERVE_PASSPHRASE"
            );
        }
        if self.take_cli_secrets_from(std::io::stdin().lock())? {
            eprintln!(
                "Warning: --passphrase is visible in shell history and process listings. \
                 Use --passphrase-stdin or AOE_SERVE_PASSPHRASE instead."
            );
        }
        Ok(())
    }

    /// Returns whether the passphrase came from argv and deserves a warning.
    fn take_cli_secrets_from(&mut self, input: impl std::io::BufRead) -> Result<bool> {
        let from_argv = self.passphrase.is_some();
        if std::mem::take(&mut self.passphrase_stdin) {
            self.passphrase = Some(read_passphrase_line(input)?);
        }
        Ok(from_argv)
    }

    /// Fresh acquisition uses global service opt-ins; explicit serve and replay retain their mode.
    fn resolve_launch(&mut self, requested: Option<LaunchMode>) -> Result<()> {
        let mode = match requested {
            Some(mode) => mode,
            None => {
                let config = crate::session::config::Config::load()?;
                if config.mcp.enabled && !crate::cli::graft::web_disabled(&config) {
                    LaunchMode::Tcp
                } else {
                    LaunchMode::CoreOnly
                }
            }
        };
        self.core_only = matches!(mode, LaunchMode::CoreOnly);
        if !self.core_only {
            self.passphrase = resolve_launch_passphrase(self.passphrase.take(), None, || {
                std::env::var("AOE_SERVE_PASSPHRASE").ok()
            });
            if requested.is_none() {
                self.fill_tunnel(crate::session::config::ServeConfig::load()?);
            }
            self.resolve_port(|| match requested {
                None => crate::acp::client::autostart::load_or_generate_port(),
                Some(_) => crate::session::config::DEFAULT_SERVE_PORT,
            })?;
            self.resolve_funnel_port()?;
        }
        self.cityhall = self.cityhall || std::env::var_os("AOE_CITYHALL_MODE").is_some();
        Ok(())
    }

    /// Fresh autostart only: copy `[serve]` tunnel settings, which are inert while `remote` is off.
    fn fill_tunnel(&mut self, configured: crate::session::config::ServeConfig) {
        if !configured.remote {
            return;
        }
        let non_blank = |value: Option<String>| {
            value
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        self.remote = true;
        self.no_tailscale = configured.no_tailscale;
        self.tunnel_name = non_blank(configured.tunnel_name);
        self.tunnel_url = non_blank(configured.tunnel_url);
    }

    /// Whether startup should try to open the dashboard in a browser. The
    /// deprecated `--daemon` keeps its old contract of never opening one.
    fn opens_browser(&self) -> bool {
        !self.no_open && !self.daemon
    }

    /// Returns the selected port or the build default (8081 in debug, 8080 in release).
    pub fn resolved_port(&self) -> u16 {
        self.port
            .unwrap_or(crate::session::config::DEFAULT_SERVE_PORT)
    }

    /// Fills a missing TCP port from `AOE_SERVE_PORT`, `[serve] port`, or the fallback.
    fn resolve_port(&mut self, fallback: impl FnOnce() -> u16) -> Result<()> {
        self.fill_port(std::env::var_os("AOE_SERVE_PORT"), || {
            crate::session::config::ServeConfig::load_port(fallback)
        })
    }

    /// Fill a missing Funnel port from `[serve] funnel_port`, and drop it when this launch
    /// can't use Funnel.
    fn resolve_funnel_port(&mut self) -> Result<()> {
        self.fill_funnel_port(|| Ok(crate::session::config::ServeConfig::load()?.funnel_port))
    }

    fn fill_funnel_port(
        &mut self,
        configured: impl FnOnce() -> Result<crate::session::config::FunnelPort>,
    ) -> Result<()> {
        let may_use_funnel = self.remote && !self.no_tailscale && self.tunnel_name.is_none();
        if !may_use_funnel {
            self.funnel_port = None;
        } else if self.funnel_port.is_none() {
            self.funnel_port = Some(configured()?);
        }
        Ok(())
    }

    fn fill_port(
        &mut self,
        env: Option<std::ffi::OsString>,
        configured: impl FnOnce() -> Result<u16>,
    ) -> Result<()> {
        if !self.core_only && self.port.is_none() {
            self.port = Some(resolve_serve_port(env, configured)?);
        }
        Ok(())
    }
}

/// `AOE_SERVE_PORT` wins over the configured port; an empty value counts as unset.
fn resolve_serve_port(
    env: Option<std::ffi::OsString>,
    configured: impl FnOnce() -> Result<u16>,
) -> Result<u16> {
    let Some(raw) = env.filter(|raw| !raw.is_empty()) else {
        // config.toml bypasses the settings validator, and port 0 binds an ephemeral port.
        let port = configured()?;
        return (port != 0)
            .then_some(port)
            .context("Invalid [serve] port 0: expected 1-65535");
    };
    raw.to_str()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port != 0)
        .with_context(|| format!("Invalid AOE_SERVE_PORT {raw:?}: expected 1-65535"))
}

/// Pure check used by both the CLI validator and its unit tests.
fn host_is_localhost(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Resolve the effective `AuthMode` from the two CLI surfaces
/// (`--auth=<mode>` and the legacy `--no-auth` alias). Clap's
/// `conflicts_with` already rejects passing both, so the
/// `(Some, true)` arm is unreachable in practice.
fn resolve_auth_mode(auth: Option<AuthMode>, no_auth: bool) -> AuthMode {
    match (auth, no_auth) {
        (Some(mode), false) => mode,
        (None, true) => AuthMode::None,
        (None, false) => AuthMode::Token,
        (Some(_), true) => unreachable!("clap conflicts_with prevents this"),
    }
}

fn validate_remote_passphrase(passphrase: Option<&str>) -> Result<()> {
    let Some(passphrase) = passphrase.filter(|p| !p.trim().is_empty()) else {
        bail!("Remote exposure (`--remote` or `[serve] remote`) requires a non-empty --passphrase, --passphrase-stdin, or AOE_SERVE_PASSPHRASE");
    };
    if let Some(length) = crate::server::login::short_passphrase_length(passphrase) {
        bail!(
            "Remote exposure (`--remote` or `[serve] remote`) needs a passphrase of at least {} characters, got {length}. \
             If your shell expanded or split it, single-quote it \
             (`--passphrase '$X%G&TEST.demo'` or `AOE_SERVE_PASSPHRASE='...'`), \
             or read it from a file with --passphrase-stdin. \
             `--restart` and `--rollback` reuse the recorded passphrase: \
             run `aoe serve --stop`, then start again with a longer one.",
            crate::server::login::MIN_PASSPHRASE_LENGTH
        );
    }
    Ok(())
}

/// Reject mode + flag combinations that the daemon refuses to start
/// with. Pure for unit testing; produces the same `anyhow::Error`
/// shape as the inline guards used to.
fn validate_auth_combination(
    auth_mode: AuthMode,
    has_passphrase: bool,
    is_localhost: bool,
    behind_proxy: bool,
    remote: bool,
    host: &str,
) -> Result<()> {
    // --auth=passphrase needs a passphrase: passphrase is the sole
    // human gate, an empty wall means no auth at all.
    if matches!(auth_mode, AuthMode::Passphrase) && !has_passphrase {
        bail!(
            "--auth=passphrase requires --passphrase <VALUE>, --passphrase-stdin, or AOE_SERVE_PASSPHRASE.\n\
             Without a passphrase there is no gate. Use --auth=none if that is intended."
        );
    }

    // --auth=none silently discarding a provided passphrase is the
    // legacy misleading behavior of `--no-auth --passphrase`; reject
    // explicitly so the user picks the mode they actually want.
    if matches!(auth_mode, AuthMode::None) && has_passphrase {
        bail!("--auth=none does not honor --passphrase; use --auth=passphrase instead.");
    }

    // Reduced-auth modes on a non-loopback bind require a proxy that
    // terminates TLS.
    if matches!(auth_mode, AuthMode::None | AuthMode::Passphrase) && !is_localhost && !behind_proxy
    {
        bail!(
            "Refusing to start with --auth={} on {}.\n\
             Reduced-auth modes on a non-loopback bind require --behind-proxy or --tailnet,\n\
             which signal that a proxy (an upstream reverse proxy or Tailscale\n\
             Serve) terminates TLS in front of aoe.",
            auth_mode.as_cli_str(),
            host
        );
    }

    // Block reduced-auth with --remote: --remote auto-spawns a public
    // ingress and mandates token + passphrase. Collapsing the token
    // away (or dropping auth entirely) on a publicly-reachable tunnel
    // is never the intent.
    if matches!(auth_mode, AuthMode::None | AuthMode::Passphrase) && remote {
        bail!(
            "Refusing to start with --auth={} in remote mode.\n\
             --remote exposes the dashboard to the public internet and requires\n\
             both token auth and a passphrase. If you have an external reverse\n\
             proxy, use --behind-proxy instead of --remote.",
            auth_mode.as_cli_str()
        );
    }

    // A TCP loopback peer may be a sandbox container or another local user,
    // so only an operator-declared proxy can vouch for unauthenticated callers.
    if matches!(auth_mode, AuthMode::None) && !behind_proxy {
        bail!(
            "Refusing to start with --auth=none without --behind-proxy or --tailnet.\n\
             Any process that can reach the TCP port, including sandbox containers\n\
             on Docker Desktop, OrbStack or Podman machine, would get full control.\n\
             Use the default token auth or --auth=passphrase. CLI access over the\n\
             owner-only Unix socket needs no token."
        );
    }

    Ok(())
}

/// A daemon behind an external reverse proxy (`--behind-proxy`, no `--remote`)
/// answers to the operator's public hostname, which aoe cannot derive (there
/// is no tunnel handle to read it from). Without at least one `--allowed-host`
/// the DNS-rebinding gate would 403 every proxied request, so refuse to start
/// with an explicit message instead of failing silently at runtime (#2735).
/// `--remote` is exempt: it auto-injects the tunnel host.
fn validate_behind_proxy_allowlist(
    behind_proxy: bool,
    remote: bool,
    allowed_hosts: &[String],
) -> Result<()> {
    if behind_proxy && !remote && allowed_hosts.is_empty() {
        bail!(
            "--behind-proxy requires --allowed-host <public-hostname>.\n\
             The reverse proxy forwards requests carrying your public Host header,\n\
             which aoe cannot infer. Without it the DNS-rebinding gate would reject\n\
             every proxied request. Example:\n  \
             aoe serve --host 127.0.0.1 --behind-proxy --allowed-host aoe.example.com"
        );
    }
    Ok(())
}

/// Characters a bare `Host` value or an `Origin` authority can never contain:
/// their presence means a path, query, fragment, or userinfo crept in, so the
/// value can never equal a browser-sent `Host`/`Origin`. Shared by both
/// allowlist validators so the two lists cannot drift (#2735).
const FORBIDDEN_AUTHORITY_CHARS: [char; 4] = ['/', '?', '#', '@'];

/// A browser `Origin` is always `scheme://host[:port]` with no path, so a
/// schemeless (`aoe.example.com:8443`), hostless (`https://`, `https://:8443`),
/// path/query/userinfo-bearing (`https://x/app`, `https://x?y`, `https://u@x`)
/// `--allowed-origin` normalizes to a value no `Origin` header can ever equal:
/// it would silently 403 the very requests it was meant to permit. Reject it at
/// startup with the corrected form instead of failing closed at runtime (#2735).
fn validate_allowed_origins(allowed_origins: &[String]) -> Result<()> {
    for origin in allowed_origins {
        let lower = origin.trim().to_ascii_lowercase();
        let host = lower
            .strip_prefix("https://")
            .or_else(|| lower.strip_prefix("http://"));
        // A purely trailing slash is harmless (`norm_origin` strips it). Reject
        // a host that carries a path/query/userinfo or normalizes to nothing
        // (e.g. `:8443`), since none can equal a browser `Origin`.
        let valid = host.is_some_and(|h| {
            let h = h.trim_end_matches('/');
            !h.contains(FORBIDDEN_AUTHORITY_CHARS) && !crate::server::norm_host(h).is_empty()
        });
        if !valid {
            bail!(
                "--allowed-origin {origin:?} must be a full origin of the form \
                 scheme://host[:port].\n\
                 A browser Origin always carries a scheme and a host and no path, \
                 query, or userinfo, so any other value can never match and would \
                 reject the requests it should allow. Example:\n  \
                 aoe serve --allowed-origin https://aoe.example.com:8443"
            );
        }
        if let Some(h) = host {
            if crate::server::is_untrusted_ip_literal(&crate::server::norm_host(
                h.trim_end_matches('/'),
            )) {
                bail!(
                    "--allowed-origin {origin:?} resolves to an unspecified \
                     (0.0.0.0, ::), link-local, or multicast host the DNS-rebinding \
                     gate never trusts.\n\
                     Browsers can send an IP-literal Origin (e.g. http://0.0.0.0), so \
                     allowlisting one would reopen the hole the gate closes. Use the \
                     machine's routable hostname or IP instead. Example:\n  \
                     aoe serve --allowed-origin https://aoe.example.com:8443"
                );
            }
        }
    }
    Ok(())
}

/// A `--allowed-host` is a bare `Host` value (a port is harmless: `norm_host`
/// strips it symmetrically on both sides), never a scheme, path, query, or
/// userinfo. A pasted URL (`https://aoe.example.com`), a path
/// (`aoe.example.com/app`), or a port-only value (`:8080`, which `norm_host`
/// collapses to nothing yet satisfies `--behind-proxy`'s non-empty check) leaves
/// a value the gate can never match, silently 403ing the requests it was meant
/// to permit. Reject such values at startup instead of failing closed at
/// runtime (#2735).
fn validate_allowed_hosts(allowed_hosts: &[String]) -> Result<()> {
    for host in allowed_hosts {
        let trimmed = host.trim();
        let normalized = crate::server::norm_host(trimmed);
        if trimmed.contains(FORBIDDEN_AUTHORITY_CHARS) || normalized.is_empty() {
            bail!(
                "--allowed-host {host:?} must be a bare hostname or IP \
                 (optionally host:port), without a scheme, path, query, or \
                 userinfo.\n\
                 The DNS-rebinding gate compares it against the request's Host \
                 header, so a value that carries any of those or normalizes to \
                 nothing (e.g. \":8080\") can never match and would reject the \
                 requests it should allow. Example:\n  \
                 aoe serve --host 0.0.0.0 --allowed-host aoe.example.com"
            );
        }
        if crate::server::is_untrusted_ip_literal(&normalized) {
            bail!(
                "--allowed-host {host:?} is an unspecified (0.0.0.0, ::), \
                 link-local, or multicast address the DNS-rebinding gate never \
                 trusts.\n\
                 A wildcard bind means \"all interfaces\", not a name a client \
                 sends, and link-local reaches cloud metadata (169.254.169.254), \
                 so allowlisting one would reopen the hole the gate closes. Reach \
                 a wildcard-bound server by its routable LAN or tailnet IP, which \
                 needs no --allowed-host, or allow its hostname. Example:\n  \
                 aoe serve --host 0.0.0.0 --allowed-host aoe.example.com"
            );
        }
    }
    Ok(())
}

/// True when `aoe serve --remote` will route through Cloudflare and therefore
/// needs `cloudflared` on PATH. That covers both an explicit named tunnel
/// (`--tunnel-name`) and the quick-tunnel fallback path that runs when
/// Tailscale isn't usable or the user passed `--no-tailscale`. Mirrors the
/// transport selection inside `start_server()` so the early guard doesn't
/// reject Tailscale-only setups (issue #813).
fn cloudflared_required(
    no_tailscale: bool,
    has_tunnel_name: bool,
    tailscale_available: bool,
) -> bool {
    no_tailscale || has_tunnel_name || !tailscale_available
}

pub fn pid_file_path() -> Result<PathBuf> {
    let dir = crate::session::get_app_dir()?;
    Ok(dir.join("serve.pid"))
}

/// Held by a foreground `aoe serve` for its lifetime and by `aoe migrate` for its run,
/// so the two never overlap. The OS drops it with the process.
#[derive(Debug)]
pub struct ServeLock {
    _file: std::fs::File,
}

pub fn try_lock_serve() -> Result<Option<ServeLock>> {
    try_lock_serve_at(&crate::session::get_app_dir()?.join("serve.lock"))
}
pub(crate) fn with_inactive_serve_state<T>(
    transaction: &crate::daemon::lifecycle::Transaction,
    serve: Option<&ServeLock>,
    operation: impl FnOnce(&ServeLock) -> Result<T>,
) -> Result<T> {
    let owned;
    let serve = match serve {
        Some(serve) => serve,
        None => {
            owned = try_lock_serve()?
                .context("A daemon or migration owns serve.lock; recovery refused")?;
            &owned
        }
    };
    let _lifetime = transaction
        .try_lifetime()?
        .context("A daemon still owns its lifetime; recovery refused")?;
    let _state = lock_serve_state_for_recovery()?;
    anyhow::ensure!(
        daemon_status() == DaemonStatus::Absent,
        "Existing daemon identity is live or ambiguous; recovery refused"
    );
    operation(serve)
}

fn lock_serve_state_for_recovery() -> Result<std::fs::File> {
    use fs2::FileExt as _;
    let root = crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?;
    let (file, path) = root.open_lock("serve.state.lock".as_ref())?;
    crate::process::validate_recovery_file(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            anyhow::bail!(
                "Serve-state publisher owns {}; recovery refused without changing authority",
                path.display()
            )
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "Acquiring recovery serve-state exclusion {}",
                path.display()
            )
        }),
    }
}

pub struct ServeStartup {
    lock: ServeLock,
    transaction: crate::daemon::lifecycle::Transaction,
    /// Accepted at the hooks prompt, written once migrations have run.
    approve_hooks: bool,
}

impl ServeStartup {
    pub fn run_migrations(
        &self,
        reporter: Option<crate::migrations::progress::Reporter>,
    ) -> Result<()> {
        crate::migrations::run_migrations_under_exclusion(
            reporter,
            false,
            &self.transaction,
            &self.lock,
        )?;
        if self.approve_hooks {
            crate::session::update_app_state(|state| state.has_acknowledged_agent_hooks = true)?;
        }
        Ok(())
    }
}

/// Establish lifecycle authority and serve/migrate exclusion before migrations.
/// `announce` is false when the TUI owns the terminal.
pub async fn lock_for_startup(
    profile: &str,
    args: &mut ServeArgs,
    announce: bool,
) -> Result<Option<ServeStartup>> {
    if args.stop || args.status || args.restart || args.rollback {
        return Ok(None);
    }
    // Asked before the lifecycle lock, which other launches wait on.
    let mut approve_hooks = false;
    if may_ask_about_hooks(args, announce) {
        let core_only = args.core_only;
        let starts = tokio::task::spawn_blocking(move || {
            launch_starts_daemon(
                daemon_status(),
                // A historical record counts: the reconciliation under the lock accepts it too.
                |pid| {
                    replayable_launch(pid).is_ok_and(|launch| launch.is_some_and(|l| l.core_only))
                },
                core_only,
            )
        })
        .await?;
        if starts {
            approve_hooks = crate::cli::hooks::offer_approval(profile)?;
        }
    }
    let mut transaction = if args.daemon_child {
        crate::daemon::lifecycle::Transaction::receive()?
    } else {
        crate::daemon::lifecycle::Transaction::acquire().await?
    };
    let requested = if args.core_only {
        LaunchMode::CoreOnly
    } else {
        LaunchMode::Tcp
    };
    args.resolve_launch(Some(requested))?;
    match tokio::task::spawn_blocking(daemon_status).await? {
        DaemonStatus::Verified(pid) if pid != std::process::id() => {
            transaction = migrate_managed_launch(transaction, false).await?;
            let launch = tokio::task::spawn_blocking(move || managed_launch(pid)).await??;
            if !launch.core_only || args.core_only || args.daemon_child {
                return Err(daemon_running_error(pid));
            }
            validate_launch_args(profile, args).await?;
            let (launch, passphrase) = tokio::task::spawn_blocking(move || {
                let passphrase = recall_serve_passphrase(&launch)?;
                Ok::<_, anyhow::Error>((launch, passphrase))
            })
            .await??;
            retain_rollback_launch(&transaction, &launch, passphrase.as_deref())?;
            tracing::info!(
                target: "serve.lifecycle",
                old_pid = pid,
                "replacing core-only daemon with full daemon"
            );
            if announce {
                println!("Replacing the background aoe daemon (PID {pid}) with the web dashboard");
            }
            stop_daemon_locked(&transaction, AfterStop::Replacement, false).await?;
        }
        DaemonStatus::Unverified => {
            bail!("Cannot verify the existing daemon; refusing replacement")
        }
        _ => {}
    }
    let lock = try_lock_serve()?.context(
        "another aoe serve or `aoe migrate` is starting or running; retry once it finishes",
    )?;
    Ok(Some(ServeStartup {
        lock,
        transaction,
        approve_hooks,
    }))
}

/// Never while the TUI owns the terminal, whose raw mode and input reader would swallow the
/// answer, nor for `--foreground`, which a supervisor or a backgrounded shell job runs where a
/// read can block forever.
fn may_ask_about_hooks(args: &ServeArgs, announce: bool) -> bool {
    announce && !args.daemon_child && !args.foreground
}

/// Whether this launch would start a Daemon rather than stop at the one already running,
/// as decided under the lock below. A running core-only Daemon is replaced by a full one.
fn launch_starts_daemon(
    status: DaemonStatus,
    running_core_only: impl FnOnce(u32) -> bool,
    core_only: bool,
) -> bool {
    match status {
        DaemonStatus::Verified(pid) if pid != std::process::id() => {
            !core_only && running_core_only(pid)
        }
        DaemonStatus::Unverified => false,
        _ => true,
    }
}

fn daemon_running_error(pid: u32) -> anyhow::Error {
    anyhow::anyhow!(
        "aoe serve daemon already running (PID {pid}).\n\n  \
         Status:  aoe serve --status\n  \
         Open UI: aoe url\n  \
         Stop:    aoe serve --stop"
    )
}

fn try_lock_serve_at(path: &std::path::Path) -> Result<Option<ServeLock>> {
    use fs2::FileExt as _;
    let directory =
        crate::session::AnchoredDir::open(path.parent().context("Serve lock has no parent")?)?;
    let (file, _) = directory.open_lock(path.file_name().context("Serve lock has no name")?)?;
    crate::process::validate_recovery_file(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(ServeLock { _file: file })),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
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

pub(crate) const SERVE_LAUNCH_SCHEMA: u32 = 4;
const SERVE_INSTANCE_ENV: &str = "AOE_SERVE_INSTANCE_ID";

impl ServeLaunch {
    /// Rebuild the `ServeArgs` needed to relaunch this daemon. The
    /// effective auth mode is replayed via `--auth`; clap's `--no-auth`
    /// alias is not needed since `--auth=none` covers it. The passphrase
    /// is resolved and injected by the caller (see
    /// [`resolve_launch_passphrase`]).
    fn to_serve_args(&self, passphrase: Option<String>) -> ServeArgs {
        ServeArgs {
            core_only: self.core_only,
            port: (!self.core_only).then_some(self.port),
            host: self.host.clone(),
            auth: (!self.core_only).then_some(self.auth_mode),
            no_auth: false,
            behind_proxy: self.behind_proxy,
            dangerously_allow_plaintext_remote: self.allow_plaintext_remote,
            read_only: self.read_only,
            cityhall: self.cityhall,
            remote: self.remote,
            tunnel_name: self.tunnel_name.clone(),
            no_tailscale: self.no_tailscale,
            tunnel_url: self.tunnel_url.clone(),
            funnel_port: self.funnel_port,
            tailnet: self.tailnet,
            daemon: false,
            foreground: false,
            stop: false,
            status: false,
            passphrase,
            passphrase_stdin: false,
            no_open: false,
            daemon_child: false,
            read_acquisition: false,
            restart: false,
            rollback: false,
            allowed_host: self.allowed_host.clone(),
            allowed_origin: self.allowed_origin.clone(),
        }
    }
}

impl ServeLaunch {
    /// Replay the recorded launch, taking only what the TUI restart controls
    /// (bind, exposure, port, dashboard enablement, passphrase) from `requested`,
    /// so recorded policy such as `--read-only` and the allowlists survives.
    fn overlay_tui_args(&self, requested: ServeArgs) -> ServeArgs {
        let mut args = self.to_serve_args(None);
        if self.core_only {
            args.auth = requested.auth;
        }
        args.core_only = requested.core_only;
        args.port = requested.port.or(args.port);
        args.host = requested.host;
        args.tailnet = self.tailnet && requested.remote && !requested.no_tailscale;
        args.remote = requested.remote && !args.tailnet;
        if !args.remote {
            args.tunnel_name = None;
            args.tunnel_url = None;
        }
        args.no_tailscale = requested.no_tailscale;
        args.funnel_port = requested.funnel_port.or(args.funnel_port);
        args.passphrase = requested.passphrase;
        args
    }
}

fn launch_file(name: &str) -> Result<crate::session::ResolvedDataFile> {
    crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?
        .bind_file(std::ffi::OsStr::new(name))
}

fn write_serve_launch(state: &ServeLaunch) -> Result<()> {
    launch_file("serve.launch")?.replace(&serde_json::to_vec_pretty(state)?)
}

fn read_serve_launch() -> Result<ServeLaunch> {
    let raw = launch_file("serve.launch")?
        .read()?
        .context("Missing daemon launch record")?;
    serde_json::from_str(&raw).context("Invalid daemon launch record")
}

fn managed_launch(pid: u32) -> Result<ServeLaunch> {
    let launch = read_serve_launch().context(
        "No usable managed launch state; foreground and service-supervised daemons must be stopped by their manager",
    )?;
    anyhow::ensure!(
        launch.schema == SERVE_LAUNCH_SCHEMA,
        "Unsupported daemon launch schema"
    );
    anyhow::ensure!(
        launch_authorizes(&launch, pid, instance_is_live(&launch, pid)),
        "Refusing stale daemon launch state"
    );
    Ok(launch)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RollbackPassphrase<S> {
    pid: u32,
    instance_id: Option<S>,
    passphrase: Option<S>,
}

fn retain_rollback_launch(
    transaction: &crate::daemon::lifecycle::Transaction,
    launch: &ServeLaunch,
    passphrase: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(
        launch.has_passphrase == passphrase.is_some(),
        "Incomplete rollback credentials"
    );
    // An invalid lock refuses the replacement, so the pair retained before it must survive.
    check_lifetime_lock(transaction, launch.pid)?;
    try_lock_serve().with_context(|| {
        format!(
            "Cannot use serve.lock; the Daemon (PID {}) was left running",
            launch.pid
        )
    })?;
    let record = launch_file("serve.rollback.launch")?;
    let secret = launch_file("serve.rollback.passphrase")?;
    let credential = RollbackPassphrase {
        pid: launch.pid,
        instance_id: launch.instance_id.as_deref(),
        passphrase,
    };
    // Both slots must commit before stopping the still-valid current launch.
    secret.replace(&serde_json::to_vec(&credential)?)?;
    record.replace(&serde_json::to_vec_pretty(launch)?)
}

/// Consume the retained pair after successful restart or rollback readiness.
/// Removing credentials first makes partial consumption fail closed.
fn complete_rollback_after(result: Result<()>) -> Result<()> {
    result?;
    let launch = launch_file("serve.rollback.launch")?;
    let secret = launch_file("serve.rollback.passphrase")?;
    launch
        .read()?
        .context("Retained rollback launch disappeared before consumption")?;
    secret
        .read()?
        .context("Retained rollback credentials disappeared before consumption")?;
    secret
        .remove()
        .context("consuming retained rollback credentials")?;
    launch
        .remove()
        .context("consuming retained rollback launch")?;
    secret.sync_parent()?;
    launch.sync_parent()?;
    Ok(())
}

/// The retained launch and its passphrase, refused when either half is missing or they differ.
fn retained_launch() -> Result<(ServeLaunch, Option<String>)> {
    let launch: ServeLaunch = serde_json::from_str(
        &launch_file("serve.rollback.launch")?
            .read()?
            .context("No retained daemon launch")?,
    )
    .context("Invalid retained daemon launch")?;
    anyhow::ensure!(
        launch.schema == SERVE_LAUNCH_SCHEMA,
        "Unsupported retained launch schema"
    );
    let credential: RollbackPassphrase<String> = serde_json::from_str(
        &launch_file("serve.rollback.passphrase")?
            .read()?
            .context("No retained daemon credentials")?,
    )
    .context("Invalid retained daemon credentials")?;
    anyhow::ensure!(
        credential.pid == launch.pid
            && credential.instance_id == launch.instance_id
            && credential.passphrase.is_some() == launch.has_passphrase,
        "Retained credentials do not match the retained launch",
    );
    Ok((launch, credential.passphrase))
}

async fn rollback_daemon() -> Result<()> {
    let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
    let transaction = migrate_managed_launch(transaction, false).await?;
    let (launch, passphrase) = retained_launch()?;
    let args = rollback_args(&launch, passphrase)?;
    validate_launch_args(&launch.profile, &args).await?;
    match daemon_status() {
        DaemonStatus::Verified(pid) => {
            managed_launch(pid)?;
            stop_daemon_locked(&transaction, AfterStop::Replacement, true).await?;
        }
        DaemonStatus::Unverified => bail!("Cannot verify the existing daemon; refusing rollback"),
        DaemonStatus::Absent => {}
    }
    let transaction = migrate_managed_launch(transaction, true).await?;
    tracing::info!(target: "serve.lifecycle", "rolling back to retained launch");
    complete_rollback_after(start_daemon(&launch.profile, &args, &transaction, true).await)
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
fn launch_authorizes(launch: &ServeLaunch, pid: u32, instance_is_live: bool) -> bool {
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

fn instance_is_live(launch: &ServeLaunch, pid: u32) -> bool {
    launch.instance_id.as_deref().is_some_and(|instance_id| {
        live_daemon_instance_matches(pid, instance_id, launch.birth.as_ref())
    })
}

/// `true` when `serve.launch` claims this PID as our daemon but the live
/// process carries a different instance ID, which is the PID-recycle
/// signature. A missing launch record (a foreground `aoe serve` writes only
/// the PID file) or a record for a different PID is not a contradiction, so
/// stopping those still falls back to executable + subcommand verification.
fn launch_contradicts(launch: &ServeLaunch, pid: u32, instance_is_live: bool) -> bool {
    launch.pid == pid && launch.instance_id.is_some() && !instance_is_live
}

fn serve_launch_contradicts(pid: u32) -> bool {
    read_serve_launch()
        .is_ok_and(|launch| launch_contradicts(&launch, pid, instance_is_live(&launch, pid)))
}

fn live_daemon_instance_matches(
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

fn recall_serve_passphrase(launch: &ServeLaunch) -> Result<Option<String>> {
    if !launch.has_passphrase {
        return Ok(None);
    }
    let passphrase = launch_file("serve.passphrase")?
        .read()?
        .or_else(|| std::env::var("AOE_SERVE_PASSPHRASE").ok())
        .context(
            "Cannot restart: the recorded passphrase is unavailable; leaving the daemon untouched",
        )?;
    Ok(Some(passphrase))
}

/// Read one passphrase line, dropping the trailing newline or CR LF.
fn read_passphrase_line(mut input: impl std::io::BufRead) -> Result<String> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let value = match line.strip_suffix('\n') {
        Some(v) => v.strip_suffix('\r').unwrap_or(v),
        None => &line,
    };
    if value.trim().is_empty() {
        bail!("--passphrase-stdin read an empty passphrase from stdin");
    }
    if value.contains(['\r', '\0']) {
        bail!("--passphrase-stdin passphrase must not contain a carriage return or NUL byte");
    }
    Ok(value.to_string())
}

/// Resolve the passphrase for a launch that did not request one explicitly.
/// `recorded` is `None` when there is no predecessor policy to replay,
/// `Some(None)` when the predecessor ran without a passphrase, and
/// `Some(Some(_))` for its credential. An explicit request (Tunnel rotation)
/// wins, then the recorded policy, then the startup environment.
fn resolve_launch_passphrase(
    requested: Option<String>,
    recorded: Option<Option<&str>>,
    environment: impl FnOnce() -> Option<String>,
) -> Option<String> {
    requested.or_else(|| match recorded {
        Some(passphrase) => passphrase.map(str::to_owned),
        None => environment(),
    })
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

/// Whether `aoe serve` starts the Daemon in the background. `Err` names the
/// supervisor that keeps it in the foreground without `--foreground`.
fn detaches(
    args: &ServeArgs,
    supervisor: Option<&'static str>,
) -> std::result::Result<bool, &'static str> {
    if args.foreground || args.daemon_child {
        return Ok(false);
    }
    supervisor.map_or(Ok(true), Err)
}

/// The URL a background start opens, as a foreground one would: the primary
/// when plaintext remote is allowed, otherwise the loopback one.
fn browser_url(urls: &[ServeUrl], allow_plaintext_remote: bool) -> Option<String> {
    if allow_plaintext_remote {
        urls.first().map(|u| u.url.clone())
    } else {
        loopback_url(urls)
    }
}

/// The URL a browser on this machine can open: the "localhost" alternate, or a
/// primary whose host is loopback.
pub(crate) fn loopback_url(urls: &[ServeUrl]) -> Option<String> {
    use crate::server::ip_discovery::{classify_host, IpKind};
    let loopback = |url: &str| {
        let authority = url.split_once("://").map_or(url, |(_, rest)| rest);
        let authority = authority.split(['/', '?']).next().unwrap_or_default();
        let host = match authority.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => authority
                .rsplit_once(':')
                .map_or(authority, |(host, _)| host),
        };
        classify_host(host) == IpKind::Loopback
    };
    urls.iter()
        .find(|u| {
            u.label.as_deref() == Some("localhost") || (u.label.is_none() && loopback(&u.url))
        })
        .map(|u| u.url.clone())
}

/// The address a browser on this machine can open, for a Client launching one: the loopback
/// one, else an HTTPS primary. Plaintext LAN and tailnet addresses refuse a browser unless
/// plaintext remote is allowed, which a Client cannot tell from `serve.url`.
pub(crate) fn local_browser_url(urls: &[ServeUrl]) -> Option<String> {
    loopback_url(urls).or_else(|| {
        urls.first()
            .filter(|u| u.url.starts_with("https://"))
            .map(|u| u.url.clone())
    })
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

/// Whether the Tailscale daemon's Funnel still routes here, from `$APP_DIR/serve.funnel`.
/// Only a missing file means ours; one that can't be read is Unknown.
pub fn read_serve_funnel() -> crate::server::tunnel::FunnelReach {
    use crate::server::tunnel::FunnelReach;
    match launch_file("serve.funnel").and_then(|file| file.read()) {
        Ok(raw) => FunnelReach::from_marker(raw.as_deref()),
        Err(_) => FunnelReach::Unknown,
    }
}

/// Where a Funnel notice is shown, so the restart hint names that surface's own step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeSurface {
    Tui,
    Cli,
}

/// The sentence shown while the Funnel URL is withdrawn or tailnet-only, worded for `surface`.
/// `tailnet` is a `--tailnet` route, for which a private route is the normal state.
pub fn funnel_notice(
    reach: crate::server::tunnel::FunnelReach,
    tailnet: bool,
    surface: NoticeSurface,
) -> Option<&'static str> {
    use crate::server::tunnel::FunnelReach;
    match (reach, tailnet, surface) {
        (FunnelReach::Ours, _, _) | (FunnelReach::Tailnet, true, _) => None,
        (FunnelReach::Tailnet, false, _) => Some(
            "Reachable from your tailnet only, not the public internet. Tailscale Funnel is off for this link.",
        ),
        (FunnelReach::Public, _, _) => Some(
            "Tailscale Funnel is on for this tailnet link, so this dashboard is reachable from the public internet. aoe has withdrawn the link, but the route keeps serving it until you turn Funnel off with `tailscale funnel --https=443 off`.",
        ),
        (FunnelReach::Lost, false, NoticeSurface::Tui) => Some(
            "Tailscale Funnel now routes to another server. This dashboard is reachable from this machine only. Restart Remote Access once the other server stops.",
        ),
        (FunnelReach::Lost, false, NoticeSurface::Cli) => Some(
            "Tailscale Funnel now routes to another server. This dashboard is reachable from this machine only. Restart `aoe serve` once the other server stops.",
        ),
        (FunnelReach::Lost, true, NoticeSurface::Tui) => Some(
            "Tailscale Serve no longer routes to this dashboard. It is reachable from this machine only. Restart Remote Access to publish the tailnet link again.",
        ),
        (FunnelReach::Lost, true, NoticeSurface::Cli) => Some(
            "Tailscale Serve no longer routes to this dashboard. It is reachable from this machine only. Restart `aoe serve` to publish the tailnet link again.",
        ),
        (FunnelReach::Unknown, false, _) => Some(
            "Tailscale isn't answering, so the Funnel link is hidden until it does. This dashboard is reachable from this machine only for now.",
        ),
        (FunnelReach::Unknown, true, _) => Some(
            "Tailscale isn't answering, so the tailnet link is hidden until it does. This dashboard is reachable from this machine only for now.",
        ),
    }
}

/// Whether the running daemon serves a `--tailnet` route, from `serve.mode`.
pub fn serving_tailnet() -> bool {
    read_serve_mode_label() == Some("tailnet")
}

/// The `Funnel:` (`Serve:` for tailnet) line of `aoe serve --status`, only for tailscale and
/// tailnet mode with a notice.
fn funnel_status_line(mode: &str, reach: crate::server::tunnel::FunnelReach) -> Option<String> {
    let tailnet = match mode {
        "tailscale" => false,
        "tailnet" => true,
        _ => return None,
    };
    funnel_notice(reach, tailnet, NoticeSurface::Cli).map(|notice| {
        let prefix = if tailnet { "Serve" } else { "Funnel" };
        format!("{prefix}: {notice}")
    })
}

fn read_serve_mode_label() -> Option<&'static str> {
    let dir = crate::session::get_app_dir().ok()?;
    let raw = std::fs::read_to_string(dir.join("serve.mode")).ok()?;
    match raw.trim() {
        "local" => Some("local"),
        "tunnel" => Some("tunnel"),
        "tailscale" => Some("tailscale"),
        "tailnet" => Some("tailnet"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonProcessIdentity {
    Verified,
    Foreign,
    Indeterminate,
}

/// NUL-separated when the source is `/proc/<pid>/cmdline`, otherwise `ps` output,
/// which joins argv with spaces.
fn split_argv(command: &[u8]) -> Vec<&[u8]> {
    let nul_delimited = command.contains(&0);
    command
        .split(|byte| {
            if nul_delimited {
                *byte == 0
            } else {
                byte.is_ascii_whitespace()
            }
        })
        .filter(|arg| !arg.is_empty())
        .collect()
}

/// Index of the `serve` subcommand once the top-level globals are skipped.
fn serve_subcommand_index(args: &[&[u8]]) -> Option<usize> {
    // The top-level globals declared on `Cli` in `src/cli/definition.rs`, so a
    // value like `--profile work` is not mistaken for the subcommand.
    // `parser_knows_every_top_level_global` fails if that list changes.
    let mut index = 1;
    while let Some(arg) = args.get(index) {
        match *arg {
            b"-p" | b"--profile" | b"--daemon-url" => {
                index += 2;
                if index > args.len() {
                    return None;
                }
            }
            b"--no-autostart" => index += 1,
            arg if arg.starts_with(b"--profile=")
                || arg.starts_with(b"--no-autostart=")
                || arg.starts_with(b"--daemon-url=")
                || (arg.starts_with(b"-p") && arg.len() > 2) =>
            {
                index += 1;
            }
            b"serve" => return Some(index),
            _ => return None,
        }
    }
    None
}

fn command_is_aoe_serve(command: &[u8]) -> bool {
    let args = split_argv(command);
    let Some(executable) = args.first() else {
        return false;
    };
    let basename = executable
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or(executable);
    matches!(basename, b"aoe" | b"agent-of-empires") && serve_subcommand_index(&args).is_some()
}

/// Whether `args` is `<any executable> [globals] serve --daemon-child`, the argv
/// `daemon_child_args` always emits.
fn renamed_daemon_child_argv(args: &[&[u8]]) -> bool {
    serve_subcommand_index(args)
        .is_some_and(|index| args.get(index + 1) == Some(&&b"--daemon-child"[..]))
}

/// A renamed release binary (`aoe-darwin-arm64`) has no trustworthy name, so it
/// is the daemon only when `serve.launch` records this PID with an instance id
/// the live process carries. Absent or mismatched metadata is not evidence.
fn renamed_daemon_evidence(launch: Option<&ServeLaunch>, pid: u32, instance_is_live: bool) -> bool {
    launch
        .is_some_and(|launch| launch.pid == pid && launch.instance_id.is_some() && instance_is_live)
}

/// `None` when `args` is not a daemon child. Otherwise `Verified` with launch
/// evidence, else `Indeterminate`, so a stale PID is never signalled and its
/// launch state is never deleted.
fn classify_renamed_daemon(pid: u32, args: &[&[u8]]) -> Option<DaemonProcessIdentity> {
    renamed_daemon_child_argv(args).then(|| {
        let launch = read_serve_launch().ok();
        let live = launch.as_ref().is_some_and(|l| instance_is_live(l, pid));
        if renamed_daemon_evidence(launch.as_ref(), pid, live) {
            DaemonProcessIdentity::Verified
        } else {
            DaemonProcessIdentity::Indeterminate
        }
    })
}

/// Cross-platform check that `pid` belongs to an `aoe serve` process.
/// PIDs get recycled, so a successful signal probe alone cannot authorize
/// process control.
fn inspect_daemon_process(pid: i32) -> DaemonProcessIdentity {
    // Linux fast path: read /proc directly, no subprocess.
    let proc_path = format!("/proc/{}/cmdline", pid);
    if std::path::Path::new(&proc_path).exists() {
        return match std::fs::read(&proc_path) {
            Ok(cmdline) if command_is_aoe_serve(&cmdline) => DaemonProcessIdentity::Verified,
            Ok(cmdline) => classify_renamed_daemon(pid as u32, &split_argv(&cmdline))
                .unwrap_or(DaemonProcessIdentity::Foreign),
            Err(_) => DaemonProcessIdentity::Indeterminate,
        };
    }

    // macOS / other: shell out to `ps`. `-o command=` prints the full
    // command (path + args) with no header, and `-ww` stops it being clipped
    // at the terminal width before `serve` shows up.
    match crate::process::run_with_timeout_process_group(
        std::process::Command::new("ps")
            .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null()),
        std::time::Duration::from_secs(3),
    ) {
        Ok(Some(out)) if !out.status.success() || out.stdout.trim_ascii().is_empty() => {
            DaemonProcessIdentity::Indeterminate
        }
        Ok(Some(out)) if command_is_aoe_serve(&out.stdout) => DaemonProcessIdentity::Verified,
        // `ps` flattens argv; macOS has the structured argv for the renamed check.
        Ok(Some(out)) => match crate::process::process_argv(pid as u32) {
            Some(argv) => {
                let args: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
                classify_renamed_daemon(pid as u32, &args)
                    .or_else(|| {
                        command_mentions_aoe_executable(&out.stdout)
                            .then_some(DaemonProcessIdentity::Indeterminate)
                    })
                    .unwrap_or(DaemonProcessIdentity::Foreign)
            }
            None if ps_line_may_be_aoe(&out.stdout) => DaemonProcessIdentity::Indeterminate,
            None => DaemonProcessIdentity::Foreign,
        },
        Ok(None) | Err(_) => DaemonProcessIdentity::Indeterminate,
    }
}

/// With no structured argv to check, a `ps` line that carries the daemon-child
/// tail or names an aoe executable is unverifiable, not foreign: `Foreign`
/// would clear the launch state of a daemon that is still running.
fn ps_line_may_be_aoe(command: &[u8]) -> bool {
    const TAIL: &[u8] = b" serve --daemon-child";
    command_mentions_aoe_executable(command)
        || command
            .windows(TAIL.len() + 1)
            .any(|window| window.starts_with(TAIL) && window[TAIL.len()].is_ascii_whitespace())
        || command.ends_with(TAIL)
}

/// Loose companion to `command_is_aoe_serve`, for the `ps` path only. `ps`
/// joins argv with spaces, so an executable path or option value that itself
/// contains a space cannot be split back into argv and the strict parse fails
/// on a genuine daemon. When the raw output still names an aoe executable,
/// report `Indeterminate` rather than `Foreign`: the two costs are not
/// symmetric, since `Foreign` deletes `serve.launch` and `serve.passphrase`
/// and so throws away the only way to restart a daemon that is still running.
/// A trailing space is required so a mention in an unrelated argument
/// (`vim src/aoe.rs`) still classifies as foreign.
fn command_mentions_aoe_executable(command: &[u8]) -> bool {
    command.windows(4).any(|window| window == b"aoe ")
        || command
            .windows(17)
            .any(|window| window == b"agent-of-empires ")
}

fn parse_positive_pid(raw: &str) -> Option<i32> {
    raw.trim().parse().ok().filter(|pid| *pid > 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonProbeDisposition {
    VerifyIdentity,
    Stale,
    Indeterminate,
}

fn classify_daemon_probe(
    result: std::result::Result<(), nix::errno::Errno>,
) -> DaemonProbeDisposition {
    match result {
        Ok(()) => DaemonProbeDisposition::VerifyIdentity,
        Err(nix::errno::Errno::ESRCH) => DaemonProbeDisposition::Stale,
        Err(_) => DaemonProbeDisposition::Indeterminate,
    }
}

const SERVE_STATE_FILES: [&str; 5] = [
    "serve.url",
    "serve.mode",
    "serve.passphrase",
    "serve.launch",
    "serve.funnel",
];

/// Separate from the lifetime lock a running server holds, which this state is
/// published and cleared under. Publishers hold it from before spawning until the pid
/// and launch files are written; cleanup holds it across its ownership check and deletion.
pub(crate) fn lock_serve_state() -> Result<std::fs::File> {
    use fs2::FileExt as _;
    let root = crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?;
    let (file, path) = root.open_lock("serve.state.lock".as_ref())?;
    crate::process::validate_recovery_file(&file)?;
    file.lock_exclusive()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

/// Deletes the serve state only while `serve.pid` still names `expected_pid`.
/// Returns whether it did.
fn clear_serve_state(expected_pid: i32) -> bool {
    let (Ok(_lock), Ok(pid_path), Ok(dir)) = (
        lock_serve_state(),
        pid_file_path(),
        crate::session::get_app_dir(),
    ) else {
        return false;
    };
    let recorded = crate::session::ResolvedDataFile::open(&pid_path)
        .and_then(|file| file.read())
        .ok()
        .flatten()
        .and_then(|raw| parse_positive_pid(&raw));
    if recorded != Some(expected_pid) {
        return false;
    }
    let _ = std::fs::remove_file(&pid_path);
    for name in SERVE_STATE_FILES {
        let _ = std::fs::remove_file(dir.join(name));
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DaemonStatus {
    Absent,
    Verified(u32),
    Unverified,
}

pub(crate) fn daemon_status() -> DaemonStatus {
    daemon_status_with(
        |pid| {
            classify_daemon_probe(nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                None,
            ))
        },
        inspect_daemon_process,
    )
}

fn daemon_status_with(
    probe: impl FnOnce(i32) -> DaemonProbeDisposition,
    inspect: impl FnOnce(i32) -> DaemonProcessIdentity,
) -> DaemonStatus {
    let pid_str = match launch_file("serve.pid").and_then(|file| file.read()) {
        Ok(Some(pid)) => pid,
        Ok(None) => return DaemonStatus::Absent,
        Err(_) => return DaemonStatus::Unverified,
    };
    let Some(pid) = parse_positive_pid(&pid_str) else {
        return DaemonStatus::Unverified;
    };

    match probe(pid) {
        DaemonProbeDisposition::VerifyIdentity => match inspect(pid) {
            DaemonProcessIdentity::Verified => DaemonStatus::Verified(pid as u32),
            DaemonProcessIdentity::Foreign => DaemonStatus::Absent,
            DaemonProcessIdentity::Indeterminate => DaemonStatus::Unverified,
        },
        DaemonProbeDisposition::Stale => DaemonStatus::Absent,
        // A pid we cannot signal (EPERM) is often a root process that reused it.
        // Only a positively foreign command clears it; anything else fails closed.
        DaemonProbeDisposition::Indeterminate => match inspect(pid) {
            DaemonProcessIdentity::Foreign => DaemonStatus::Absent,
            DaemonProcessIdentity::Verified | DaemonProcessIdentity::Indeterminate => {
                DaemonStatus::Unverified
            }
        },
    }
}

/// Verifying the daemon's identity spawns `ps`, so keep calls off the render path.
pub fn daemon_pid() -> Option<u32> {
    match daemon_status() {
        DaemonStatus::Verified(pid) => Some(pid),
        DaemonStatus::Absent | DaemonStatus::Unverified => None,
    }
}

/// The verified daemon's recorded launch, which a TUI restart replays.
pub(crate) fn recorded_launch() -> Option<ServeLaunch> {
    managed_launch(daemon_pid()?).ok()
}

/// The `serve.launch` record when it proves aoe launched `pid` and replay can use it. Replay
/// reconciles older schemas first, so judge the record in that upgraded shape.
fn replayable_launch(pid: u32) -> Result<Option<ServeLaunch>> {
    let raw = launch_file("serve.launch")?
        .read()?
        .context("Missing daemon launch record")?;
    let mut record: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw)?;
    crate::migrations::validate_serve_launch_schema(&record)?;
    record
        .entry("has_passphrase")
        .or_insert_with(|| false.into());
    let launch: ServeLaunch = serde_json::from_value(record.into())?;
    let live = instance_is_live(&launch, pid);
    Ok(launch_authorizes(&launch, pid, live).then_some(launch))
}

/// Who can restart the outdated Daemon at `pid`. A restart offer follows the
/// startup migration offer's rule, so `--no-autostart` only ever gets the command.
pub(crate) fn outdated_daemon_remedy(pid: u32) -> crate::daemon::OutdatedDaemonRemedy {
    use crate::daemon::{DaemonIncarnation, OutdatedDaemonRemedy};
    if !replayable_launch(pid).is_ok_and(|launch| launch.is_some()) {
        return OutdatedDaemonRemedy::External;
    }
    match DaemonIncarnation::of(pid) {
        Ok(Some(daemon)) if crate::cli::migrate::offer_allowed(true, true) => {
            OutdatedDaemonRemedy::Restart(daemon)
        }
        _ => OutdatedDaemonRemedy::Command,
    }
}

/// Call with the lifecycle transaction held, so `pid` is the Daemon that reported `error`.
fn pin_protocol_skew(error: crate::daemon::LocalRuntimeError, pid: Option<u32>) -> anyhow::Error {
    use crate::daemon::{OutdatedDaemonRemedy, PinnedProtocolSkew};
    let Some(skew) = error.protocol_skew() else {
        return error.into();
    };
    let remedy = skew
        .daemon_older
        .then(|| pid.map_or(OutdatedDaemonRemedy::External, outdated_daemon_remedy));
    PinnedProtocolSkew {
        message: error.to_string(),
        summary: skew.summary,
        remedy,
    }
    .into()
}

/// Whether the verified daemon already runs `passphrase`.
pub(crate) fn daemon_runs_passphrase(passphrase: &str) -> bool {
    recorded_launch()
        .and_then(|launch| recall_serve_passphrase(&launch).ok().flatten())
        .is_some_and(|running| running == passphrase)
}

/// Returns a verified daemon only when it exposes the web dashboard.
pub(crate) fn web_daemon_pid() -> Option<u32> {
    let pid = daemon_pid()?;
    (!managed_launch(pid).is_ok_and(|launch| launch.core_only)).then_some(pid)
}

/// Validate exposure and prerequisites before stopping a predecessor.
/// Replacement callers retain the lifecycle transaction through successor startup.
async fn validate_launch_args(profile: &str, args: &ServeArgs) -> Result<AuthMode> {
    crate::session::require_known_profile(profile)?;
    if !args.core_only
        && crate::cli::graft::web_disabled(&crate::session::config::Config::load_or_warn())
    {
        bail!(
            "Web serving is disabled; run `aoe plugin enable aoe.web` before starting a TCP daemon"
        );
    }
    let auth_mode = if args.core_only {
        AuthMode::None
    } else {
        resolve_auth_mode(args.auth, args.no_auth)
    };
    // Core-only serves the owner-only Unix socket and has no TCP listener to guard.
    if !args.core_only {
        validate_auth_combination(
            auth_mode,
            args.passphrase.is_some(),
            host_is_localhost(&args.host),
            args.behind_proxy || args.tailnet,
            args.remote,
            &args.host,
        )?;
    }
    validate_behind_proxy_allowlist(args.behind_proxy, args.remote, &args.allowed_host)?;
    validate_allowed_hosts(&args.allowed_host)?;
    validate_allowed_origins(&args.allowed_origin)?;
    if args.tunnel_name.is_some() && args.tunnel_url.is_none() {
        bail!("Named tunnels require --tunnel-url (`[serve] tunnel_url`) to specify the hostname");
    }
    if args.tunnel_url.is_some() && args.tunnel_name.is_none() {
        bail!("--tunnel-url (`[serve] tunnel_url`) requires --tunnel-name (`[serve] tunnel_name`)");
    }
    if args.remote {
        validate_remote_passphrase(args.passphrase.as_deref())?;
        let dev_plugins: Vec<String> = crate::plugin::registry()
            .active()
            .filter(|p| p.validation == crate::plugin::registry::ValidationState::Dev)
            .map(|p| p.id().to_string())
            .collect();
        if !dev_plugins.is_empty() {
            bail!(
                "Remote exposure is refused while dev plugins are active: {}. Disable or uninstall them first.",
                dev_plugins.join(", ")
            );
        }
        // The same decision `start_server` makes, so a wedged Tailscale fails here with the
        // probe's `--no-tailscale` advice rather than the cloudflared install error below.
        use crate::server::tunnel::{skips_tailscale, tailscale_probe};
        let tailscale_ok = if skips_tailscale(
            args.no_tailscale,
            args.tunnel_name.as_deref(),
            args.tunnel_url.as_deref(),
        ) {
            false
        } else {
            tailscale_probe().await.use_funnel()?
        };
        if cloudflared_required(args.no_tailscale, args.tunnel_name.is_some(), tailscale_ok) {
            tokio::task::spawn_blocking(|| {
                crate::server::tunnel::check_cloudflared(
                    &tokio_util::sync::CancellationToken::new(),
                )
            })
            .await??;
        }
    }
    Ok(auth_mode)
}

/// Dispatch lifecycle controls before startup migrations and profile validation.
pub async fn run_control(args: &ServeArgs) -> Option<Result<()>> {
    if args.stop {
        Some(stop_daemon().await)
    } else if args.status {
        Some(print_status().await)
    } else if args.restart {
        Some(restart_daemon().await)
    } else if args.rollback {
        Some(rollback_daemon().await)
    } else {
        None
    }
}
#[tracing::instrument(target = "cli.serve", skip_all, fields(profile = %profile))]
pub async fn run(profile: &str, mut args: ServeArgs, startup: Option<ServeStartup>) -> Result<()> {
    let startup = match startup {
        Some(startup) => startup,
        None => lock_for_startup(profile, &mut args, true)
            .await?
            .context("serve startup guard missing")?,
    };
    let ServeStartup {
        lock: serve_lock,
        transaction,
        ..
    } = startup;

    let auth_mode = validate_launch_args(profile, &args).await?;
    if args.remote {
        crate::plugin::set_remote_exposure();
    }
    let is_localhost = host_is_localhost(&args.host);

    if args.behind_proxy && args.remote {
        let msg = "--behind-proxy is ignored when --remote is set; \
             --remote already enables the equivalent cookie-Secure and \
             trusted-XFF behavior and manages its own ingress.";
        eprintln!("Note: {msg}");
        tracing::warn!(target: "serve", "{msg}");
    }

    let host = if args.remote || args.tailnet {
        "127.0.0.1".to_string()
    } else {
        args.host.clone()
    };

    // Warn about security implications of network binding (non-remote, non-localhost)
    if !is_localhost && !args.remote && !args.tailnet {
        eprintln!("==========================================================");
        eprintln!("  SECURITY WARNING: Binding to {}", args.host);
        eprintln!("==========================================================");
        eprintln!();
        eprintln!("  This exposes terminal access to your network.");
        eprintln!("  Anyone with the auth token can execute commands");
        eprintln!("  as your user on this machine.");
        eprintln!();
        if args.dangerously_allow_plaintext_remote {
            eprintln!("  Traffic is NOT encrypted (HTTP, not HTTPS), and");
            eprintln!("  --dangerously-allow-plaintext-remote lets remote clients");
            eprintln!("  send credentials in the clear.");
        } else {
            eprintln!("  Plain-HTTP requests from other machines are refused");
            eprintln!("  (426). Put a TLS proxy in front of a loopback bind");
            eprintln!("  (--behind-proxy), or pass");
            eprintln!("  --dangerously-allow-plaintext-remote to accept them.");
        }
        eprintln!("  Use a VPN (Tailscale, WireGuard) or SSH tunnel");
        eprintln!("  for remote access. Do NOT expose this to the");
        eprintln!("  public internet without TLS termination.");
        eprintln!();
        eprintln!("  Or use: aoe serve --remote");
        eprintln!("  for automatic HTTPS via Tailscale Funnel");
        eprintln!("  (preferred) or Cloudflare Tunnel.");
        eprintln!();
        if args.read_only {
            eprintln!("  Read-only mode is ON: terminal input is disabled.");
            eprintln!();
        }
        // A wildcard bind trusts loopback + any routable IP literal (which
        // cannot be DNS-rebound), so the by-IP URLs printed below work as-is.
        // Only access by a HOSTNAME/mDNS name still needs an allowlist entry.
        // See #2735.
        if crate::server::is_wildcard_bind(&args.host) && args.allowed_host.is_empty() {
            let msg = "Wildcard bind: the LAN/VPN IP URLs above work as-is. \
                       To reach this server by a HOSTNAME or mDNS name \
                       (e.g. my-box.local), re-run with --allowed-host <name> \
                       (repeatable).";
            eprintln!("  {msg}");
            eprintln!();
            tracing::info!(target: "serve", "{msg}");
        }
        if std::env::var_os("AOE_CITYHALL_MODE").is_some() {
            eprintln!("  CityHall client mode is ON: dashboard is locked to a");
            eprintln!("  composer + structured-view end-user client. Requires an");
            eprintln!("  ACP-capable default agent; session creation is rejected");
            eprintln!("  otherwise.");
            eprintln!();
        }
        eprintln!("==========================================================");
        eprintln!();
    }

    // Passphrase strength check
    if let Some(ref passphrase) = args.passphrase {
        if let Some(warning) = crate::server::login::check_passphrase_strength(passphrase) {
            eprintln!("{}", warning);
            eprintln!();
        }
    }

    if args.daemon {
        eprintln!(
            "Note: --daemon is now the default and will be removed; drop it, adding \
             --no-open to keep the browser closed. --foreground keeps aoe in this terminal."
        );
    }
    let background = detaches(&args, crate::process::supervisor()).unwrap_or_else(|reason| {
        // An inherited marker, such as NOTIFY_SOCKET in a tmux pane, would otherwise hold
        // the terminal without saying why.
        eprintln!("Staying in the foreground because {reason}.");
        false
    });
    if background {
        drop(serve_lock);
        start_daemon(profile, &args, &transaction, true).await?;
        // The child owns the Daemon now; a text browser can block for as long as it runs.
        drop(transaction);
        if args.opens_browser() && !args.remote && !args.tailnet && cfg!(feature = "web") {
            if let Some(url) =
                browser_url(&read_serve_urls(), args.dangerously_allow_plaintext_remote)
            {
                if let Err(e) = crate::util::open_url::open_url(&url) {
                    tracing::info!(target: "serve.daemon", "browser open skipped: {e}");
                }
            }
        }
        return Ok(());
    }
    let _serve_lock = serve_lock;

    let _lifetime = transaction.lifetime()?;
    apply_cityhall_bundle().await?;

    tracing::info!(
        target: "serve.daemon",
        profile = %profile,
        host = %host,
        port = args.resolved_port(),
        mode = if args.remote {
            "remote"
        } else if args.tailnet {
            "tailnet"
        } else {
            "local"
        },
        auth = ?auth_mode,
        "starting foreground serve",
    );

    // Write PID file for non-daemon mode too (so --stop works either way)
    if let Ok(path) = pid_file_path() {
        let _lock = lock_serve_state()?;
        let _ = std::fs::write(&path, std::process::id().to_string());
        tracing::debug!(target: "serve.lifecycle", path = %path.display(), pid = std::process::id(), "wrote pid file");
    }

    let result = crate::server::start_server(
        crate::server::ServerConfig {
            profile,
            core_only: args.core_only,
            read_acquisition: args.read_acquisition,
            host: &host,
            port: args.resolved_port(),
            auth_mode,
            read_only: args.read_only,
            remote: args.remote,
            tunnel_name: args.tunnel_name.as_deref(),
            tunnel_url: args.tunnel_url.as_deref(),
            no_tailscale: args.no_tailscale,
            funnel_port: args.funnel_port.unwrap_or_default().number(),
            tailnet: args.tailnet,
            is_daemon: args.daemon_child,
            passphrase: args.passphrase.as_deref(),
            behind_proxy: args.behind_proxy,
            allow_plaintext_remote: args.dangerously_allow_plaintext_remote,
            open_browser: args.opens_browser(),
            extra_allowed_hosts: args.allowed_host.clone(),
            extra_allowed_origins: args.allowed_origin.clone(),
        },
        transaction,
    )
    .await;

    clear_serve_state(std::process::id() as i32);

    result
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

/// URL a CityHall-hosted workspace fetches its config bundle from. Unset means
/// this install is not CityHall-managed and the fetch is skipped entirely.
const BUNDLE_URL_ENV: &str = "AOE_CITYHALL_BUNDLE_URL";
/// Bearer token for [`BUNDLE_URL_ENV`]. CityHall issues one per workspace.
const BUNDLE_TOKEN_ENV: &str = "AOE_CITYHALL_BUNDLE_TOKEN";
/// The bundle is small and the workspace cannot serve until it lands, so a short
/// ceiling is better than a slow start behind an unresponsive CityHall.
const BUNDLE_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Fetch and apply the CityHall config bundle when this install is pointed at
/// one. See `crate::session::cityhall_bundle`.
///
/// Failure is deliberately asymmetric:
///
/// - **No cached bundle** means this is a first boot. Continuing would leave the
///   user in a workspace with default settings and no projects, which is the
///   exact confusion the bundle exists to remove, so the boot fails loudly and
///   CityHall surfaces it as a workspace that would not start.
/// - **A cached bundle exists**, meaning a bundle was applied before, even if
///   some projects failed to clone. A transient CityHall outage must not brick
///   the workspace, so this warns and serves with what is on disk.
///
/// A bundle that arrives but is malformed or carries an unknown settings key is
/// fatal either way: that is an admin error, and swallowing it would leave the
/// admin believing a broken document had been applied.
async fn apply_cityhall_bundle() -> Result<()> {
    use crate::session::cityhall_bundle::{self, CityHallBundle};

    let Some(url) = std::env::var(BUNDLE_URL_ENV)
        .ok()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
    else {
        return Ok(());
    };
    let token = std::env::var(BUNDLE_TOKEN_ENV).unwrap_or_default();
    let cache = cityhall_bundle::cache_path()?;

    let raw = match fetch_cityhall_bundle(&url, &token).await {
        Ok(raw) => raw,
        Err(e) if cache.exists() => {
            tracing::warn!(
                target: "serve.cityhall",
                error = %e,
                "could not refresh the CityHall config bundle; serving the cached configuration"
            );
            return Ok(());
        }
        Err(e) => {
            return Err(e.context(
                "fetching the CityHall config bundle. The workspace has no cached configuration, so it cannot start.",
            ))
        }
    };

    let bundle = CityHallBundle::from_toml(&raw)
        .map_err(|_| anyhow::anyhow!("Invalid CityHall config bundle"))?;
    let report = cityhall_bundle::apply(&bundle)?;
    tracing::info!(
        target: "serve.cityhall",
        settings = report.settings_applied,
        cloned = ?report.cloned,
        registered = ?report.registered,
        preserved = ?report.preserved,
        mcp_servers = ?report.mcp_servers,
        "applied the CityHall config bundle"
    );
    for failure in &report.failures {
        tracing::warn!(target: "serve.cityhall", "{failure}");
    }

    // Soft failures stay in the report; the cache only marks that an apply completed.
    // Owner-only: it holds the git token and MCP headers.
    if let Err(e) = cityhall_bundle::write_owner_only(&cache, &raw) {
        tracing::warn!(target: "serve.cityhall", error = %e, "could not cache the bundle");
    }
    Ok(())
}

async fn fetch_cityhall_bundle(url: &str, token: &str) -> Result<String> {
    use crate::daemon::{self, ApiErrorCode, DaemonClientError};
    let url = daemon::native_url(url)?;
    let authorization = daemon::authorization_header((!token.is_empty()).then_some(token))?;
    let client = daemon::native_http_client(&url, authorization.is_some())?;
    let mut request = client.get(url).timeout(BUNDLE_FETCH_TIMEOUT);
    if let Some(authorization) = authorization {
        request = request.header(reqwest::header::AUTHORIZATION, authorization);
    }
    let request = request.build().map_err(|_| DaemonClientError::Transport)?;
    let response = daemon::transport::execute(&client, request).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(DaemonClientError::Status {
            status,
            code: ApiErrorCode::from_headers(status, response.headers(), false),
            body: String::new(),
            truncated: false,
        }
        .into());
    }
    Ok(daemon::decode_text(response).await?)
}

/// `None` selects read acquisition; `Some` preserves native profile admission.
pub(crate) async fn ensure_local_daemon(
    native_profile: Option<&str>,
    allow_start: bool,
) -> Result<(crate::daemon::DaemonEndpoint, Option<u32>)> {
    use clap::Parser;
    let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
    let existing = match daemon_status() {
        DaemonStatus::Verified(pid) => {
            if transaction.try_lifetime()?.is_some() {
                return Err(pin_protocol_skew(
                    crate::daemon::LocalRuntimeError::PredatesTransport { pid },
                    Some(pid),
                ));
            }
            Some(pid)
        }
        DaemonStatus::Unverified => {
            bail!("Cannot verify the existing daemon; refusing local runtime startup")
        }
        DaemonStatus::Absent => None,
    };
    let started = if existing.is_none() {
        anyhow::ensure!(
            allow_start,
            "Local daemon autostart is disabled; start one with `aoe serve --core-only`"
        );
        let transaction = tokio::task::spawn_blocking(move || {
            let lock = try_lock_serve()?.context("Another daemon or migration owns serve.lock")?;
            crate::migrations::run_migrations_under_exclusion(None, false, &transaction, &lock)?;
            Ok::<_, anyhow::Error>(transaction)
        })
        .await??;
        let resolved_profile = if let Some(profile) = native_profile {
            crate::session::config::effective_profile(profile)
        } else {
            let default = crate::session::config::resolve_default_profile();
            let profiles = crate::session::list_profiles()?;
            if profiles.iter().any(|profile| profile == &default) {
                default
            } else {
                profiles.into_iter().next().unwrap_or(default)
            }
        };
        let profile = resolved_profile.as_str();
        crate::session::require_known_profile(profile)?;
        let cli = crate::cli::Cli::try_parse_from(["aoe", "serve"])?;
        let Some(crate::cli::Commands::Serve(mut args)) = cli.command else {
            unreachable!()
        };
        args.read_acquisition = native_profile.is_none();
        args.resolve_launch(None)?;
        validate_launch_args(profile, &args).await?;
        start_daemon(profile, &args, &transaction, false).await?;
        daemon_pid()
    } else {
        None
    };
    let endpoint = crate::acp::client::discovery::local_unix_endpoint(
        crate::daemon::host_transport::local_socket_path()?,
    );
    let client = endpoint.daemon_client()?;
    if let Some(profile) = native_profile {
        crate::daemon::local_runtime_ready(&client, (!profile.is_empty()).then_some(profile))
            .await
            .map_err(|error| pin_protocol_skew(error, existing))?;
    } else {
        let pid = existing
            .or(started)
            .context("Local daemon has no verified owner after startup")?;
        anyhow::ensure!(
            crate::daemon::local_daemon_ready(&client, pid).await?,
            "Local daemon runtime identity or protocol is incompatible"
        );
    }
    Ok((endpoint, started))
}
pub(crate) struct TuiDashboardLaunch {
    pub(crate) runtime: (
        crate::daemon::RuntimeConnection,
        crate::daemon::DaemonClient,
    ),
    pub(crate) target: TuiControlTarget,
}

#[derive(Debug)]
pub(crate) struct TuiDashboardLaunchFailure {
    pub(crate) error: anyhow::Error,
    pub(crate) target: Option<TuiControlTarget>,
}

pub(crate) async fn start_dashboard_for_tui(
    profile: &str,
    mut args: ServeArgs,
    predecessor_epoch: Option<&str>,
    restart: Option<TuiControlLease>,
) -> std::result::Result<TuiDashboardLaunch, TuiDashboardLaunchFailure> {
    let launch = async {
        let launch = if let Some(lease) = restart {
            lease.restart(args).await?
        } else {
            let startup = lock_for_startup(profile, &mut args, false)
                .await?
                .context("Dashboard startup guard is unavailable")?;
            let startup = tokio::task::spawn_blocking(move || {
                startup.run_migrations(None)?;
                Ok::<_, anyhow::Error>(startup)
            })
            .await??;
            let ServeStartup {
                lock, transaction, ..
            } = startup;
            validate_launch_args(profile, &args).await?;
            drop(lock);
            start_daemon(profile, &args, &transaction, false).await?;
            tokio::task::spawn_blocking(|| {
                managed_launch(daemon_pid().context("Dashboard successor is unavailable")?)
            })
            .await??
        };
        Ok::<_, anyhow::Error>(launch)
    }
    .await
    .map_err(|error| TuiDashboardLaunchFailure {
        error,
        target: None,
    })?;
    connect_owned_dashboard(profile, predecessor_epoch, launch).await
}

async fn connect_owned_dashboard(
    profile: &str,
    predecessor_epoch: Option<&str>,
    launch: ServeLaunch,
) -> std::result::Result<TuiDashboardLaunch, TuiDashboardLaunchFailure> {
    let target = async {
        anyhow::ensure!(!launch.core_only, "Successor did not enable the dashboard");
        let instance = launch
            .instance_id
            .as_deref()
            .context("Successor instance proof is missing")?;
        let target = tokio::task::spawn_blocking(tui_control_target).await??;
        anyhow::ensure!(
            target.process.as_ref().is_some_and(|(pid, _, owner)| {
                *pid == launch.pid && owner.as_deref() == Some(instance)
            }),
            "Dashboard successor identity changed before reconnect"
        );
        Ok::<_, anyhow::Error>(target)
    }
    .await
    .map_err(|error| TuiDashboardLaunchFailure {
        error,
        target: None,
    })?;
    drop(launch);
    let runtime = async {
        let instance = target
            .process
            .as_ref()
            .and_then(|(_, _, owner)| owner.as_deref())
            .context("Successor instance proof is missing")?;
        let endpoint = crate::acp::client::discovery::local_unix_endpoint(
            crate::daemon::host_transport::local_socket_path()?,
        );
        let connection = crate::daemon::RuntimeConnection::connect(
            &endpoint,
            (!profile.is_empty()).then_some(profile),
        )
        .await?;
        anyhow::ensure!(
            connection.info().owner_instance_id.as_deref() == Some(instance),
            "Dashboard successor identity changed before reconnect"
        );
        anyhow::ensure!(
            predecessor_epoch.is_none_or(|epoch| epoch != connection.info().epoch),
            "Dashboard successor reused the predecessor epoch"
        );
        let client = endpoint.daemon_client()?;
        anyhow::ensure!(
            tokio::task::spawn_blocking(tui_control_target).await?? == target,
            "Dashboard successor identity changed before observation"
        );
        Ok::<_, anyhow::Error>((connection, client))
    }
    .await;
    match runtime {
        Ok(runtime) => Ok(TuiDashboardLaunch { runtime, target }),
        Err(error) => Err(TuiDashboardLaunchFailure {
            error,
            target: Some(target),
        }),
    }
}

/// The `aoe serve --daemon-child` argv that replays `args`; the passphrase travels in the
/// environment instead.
fn daemon_child_args(args: &ServeArgs, profile: &str) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| argv.extend(items.iter().map(|item| item.to_string()));
    push(&["serve", "--daemon-child"]);
    if args.read_acquisition {
        push(&["--read-acquisition"]);
    }
    if args.core_only {
        push(&["--core-only"]);
    } else {
        push(&[
            "--port",
            &args.resolved_port().to_string(),
            "--host",
            &args.host,
        ]);
    }
    if args.no_auth {
        push(&["--no-auth"]);
    }
    if let Some(mode) = args.auth {
        push(&["--auth", mode.as_cli_str()]);
    }
    if args.behind_proxy {
        push(&["--behind-proxy"]);
    }
    if args.dangerously_allow_plaintext_remote {
        push(&["--dangerously-allow-plaintext-remote"]);
    }
    if args.read_only {
        push(&["--read-only"]);
    }
    if args.cityhall {
        push(&["--cityhall"]);
    }
    if args.remote {
        push(&["--remote"]);
    }
    if args.tailnet {
        push(&["--tailnet"]);
    }
    if let Some(ref name) = args.tunnel_name {
        push(&["--tunnel-name", name]);
    }
    if let Some(ref url) = args.tunnel_url {
        push(&["--tunnel-url", url]);
    }
    if args.no_tailscale {
        push(&["--no-tailscale"]);
    }
    if let Some(port) = args.funnel_port {
        push(&["--funnel-port", &port.number().to_string()]);
    }
    for h in &args.allowed_host {
        push(&["--allowed-host", h]);
    }
    for o in &args.allowed_origin {
        push(&["--allowed-origin", o]);
    }
    if !profile.is_empty() {
        push(&["--profile", profile]);
    }
    argv
}

/// The retained launch to roll back to. A record from before `funnel_port` ran its Funnel on
/// 443, the only port those builds used, so it gets 443 here rather than the setting, and the
/// new `serve.launch` records it.
fn rollback_args(launch: &ServeLaunch, passphrase: Option<String>) -> Result<ServeArgs> {
    let mut args = launch.to_serve_args(passphrase);
    args.fill_funnel_port(|| Ok(crate::session::config::FunnelPort::Port443))?;
    Ok(args)
}

async fn start_daemon(
    profile: &str,
    args: &ServeArgs,
    transaction: &crate::daemon::lifecycle::Transaction,
    announce: bool,
) -> Result<()> {
    use std::process::{Command, Stdio};

    let resolved_profile = profile
        .is_empty()
        .then(crate::session::config::resolve_default_profile);
    let profile = resolved_profile.as_deref().unwrap_or(profile);

    let _state_lock = lock_serve_state()?;
    if let Some(existing) = tokio::task::spawn_blocking(daemon_pid).await? {
        bail!("aoe serve daemon already running (PID {existing}); not starting another");
    }
    crate::daemon::host_transport::ensure_socket_path_fits(
        &crate::daemon::host_transport::local_socket_path()?,
    )?;
    let exe = std::env::current_exe()?;
    let instance_id = uuid::Uuid::new_v4().to_string();
    let mut cmd = Command::new(exe);
    cmd.env(SERVE_INSTANCE_ENV, &instance_id);
    cmd.env_remove("AOE_CITYHALL_MODE")
        .env_remove("AOE_SERVE_PASSPHRASE");
    cmd.args(daemon_child_args(args, profile));
    if let Some(ref passphrase) = args.passphrase {
        // Pass via env var to avoid exposing the passphrase in the process list
        cmd.env("AOE_SERVE_PASSPHRASE", passphrase);
    }

    cmd.stdin(transaction.handoff()?);

    // Create a new session so the daemon is not killed by SIGHUP when the
    // parent terminal closes. setsid() is async-signal-safe.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid() is async-signal-safe per POSIX, which is the
        // only requirement for pre_exec closures.
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid().map_err(std::io::Error::other)?;
                Ok(())
            });
        }
    }

    // Route the child's stdout/stderr into the configured log file so panic
    // backtraces and stray prints land alongside structured tracing rather
    // than disappearing into /dev/null. The tracing subscriber inside the
    // child resolves the same path via `logging::resolve_log_path`, so the
    // two streams interleave in one file. Inherited fds may go stale across
    // a rotation; that is best-effort behavior.
    let stdio_path = stdio_redirect_path().ok();
    match stdio_path.as_ref().and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
    }) {
        Some(log_file) => {
            let stdout = log_file.try_clone()?;
            let stderr = log_file;
            cmd.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
        }
        None => {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let birth = match crate::process::process_birth_identity(pid)
        .and_then(|birth| birth.context("Spawned daemon has no provable kernel birth"))
    {
        Ok(birth) => birth,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    };

    tracing::info!(
        target: "serve.daemon",
        pid,
        profile = %profile,
        port = args.resolved_port(),
        host = %args.host,
        remote = args.remote,
        "daemon child spawned",
    );

    let launch = ServeLaunch {
        schema: SERVE_LAUNCH_SCHEMA,
        pid,
        instance_id: Some(instance_id),
        profile: profile.to_string(),
        core_only: args.core_only,
        host: args.host.clone(),
        port: args.resolved_port(),
        auth_mode: if args.core_only {
            AuthMode::None
        } else {
            resolve_auth_mode(args.auth, args.no_auth)
        },
        has_passphrase: args.passphrase.is_some(),
        behind_proxy: args.behind_proxy,
        allow_plaintext_remote: args.dangerously_allow_plaintext_remote,
        read_only: args.read_only,
        cityhall: args.cityhall,
        remote: args.remote,
        tunnel_name: args.tunnel_name.clone(),
        tunnel_url: args.tunnel_url.clone(),
        no_tailscale: args.no_tailscale,
        tailnet: args.tailnet,
        funnel_port: args.funnel_port,
        allowed_host: args.allowed_host.clone(),
        allowed_origin: args.allowed_origin.clone(),
        birth: Some(birth.clone()),
        additional_fields: serde_json::Map::new(),
    };
    if let Err(error) = write_serve_launch(&launch) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    drop(_state_lock);
    let endpoint = crate::acp::client::discovery::local_unix_endpoint(
        crate::daemon::host_transport::local_socket_path()?,
    );
    let client = endpoint.daemon_client()?;
    // A remote child stops itself at the tunnel deadline with the reason in the log, so wait
    // past it rather than killing it first with nothing to say.
    let readiness = if args.remote || args.tailnet {
        crate::server::startup::TUNNEL_STARTUP_DEADLINE + std::time::Duration::from_secs(15)
    } else {
        std::time::Duration::from_secs(60)
    };
    let log = stdio_redirect_path()
        .map(|p| format!(" See {}.", p.display()))
        .unwrap_or_default();
    let owner = std::sync::Arc::new((launch.instance_id, birth));
    let ready = await_daemon_ready(
        pid,
        &log,
        tokio::time::Instant::now() + readiness,
        || Ok(child.try_wait()?),
        || {
            let owner = std::sync::Arc::clone(&owner);
            let client = &client;
            Box::pin(async move {
                if !crate::daemon::local_daemon_ready(client, pid)
                    .await
                    .unwrap_or(false)
                {
                    return Ok(false);
                }
                tokio::task::spawn_blocking(move || {
                    let (instance_id, birth) = owner.as_ref();
                    daemon_pid() == Some(pid)
                        && instance_id.as_deref().is_some_and(|instance| {
                            live_daemon_instance_matches(pid, instance, Some(birth))
                        })
                        && crate::process::process_birth_identity(pid)
                            .is_ok_and(|current| current.as_ref() == Some(birth))
                })
                .await
                .map_err(Into::into)
            })
        },
    )
    .await;
    if let Err(error) = ready {
        stop_unready_daemon(&mut child).await;
        return Err(error);
    }

    if announce {
        println!("aoe is running in the background (PID {pid}).");
        let urls = read_serve_urls();
        let remote = args.remote || args.tailnet;
        if remote {
            if let Some(url) = urls.first() {
                crate::server::tunnel::print_qr_code(&url.url);
            }
        } else if args.dangerously_allow_plaintext_remote {
            for url in &urls {
                println!("  {}", url.url);
            }
        } else if let Some(url) = local_browser_url(&urls) {
            println!("  {url}");
        }
        println!("Stop it with `aoe serve --stop`.");
    }
    Ok(())
}

/// Propagates probe failures; deadline expiry alone leaves startup unconfirmed.
async fn await_daemon_ready<'a>(
    pid: u32,
    log: &str,
    deadline: tokio::time::Instant,
    mut exited: impl FnMut() -> Result<Option<std::process::ExitStatus>>,
    mut ready: impl FnMut() -> std::pin::Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>>,
) -> Result<()> {
    let started = tokio::time::Instant::now();
    let wait = tokio::time::timeout_at(deadline, async {
        loop {
            if let Some(status) = exited()? {
                anyhow::bail!("Daemon exited before readiness ({status}).{log}");
            }
            if ready()
                .await
                .with_context(|| format!("Failed to check Daemon readiness (PID {pid}).{log}"))?
            {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    wait.unwrap_or_else(|_| {
        Err(anyhow::anyhow!(
            "Daemon startup remains unconfirmed after {}s (PID {pid}); stopping it.{log}",
            started.elapsed().as_secs()
        ))
    })
}

/// Covers the Funnel guard's two sequential cleanup commands, each bounded by
/// `FUNNEL_OFF_TIMEOUT`, plus margin.
const UNREADY_DAEMON_GRACE: std::time::Duration = crate::server::tunnel::FUNNEL_OFF_TIMEOUT
    .saturating_mul(2)
    .saturating_add(std::time::Duration::from_secs(2));

/// SIGTERM, then SIGKILL after the grace.
async fn stop_unready_daemon(child: &mut std::process::Child) {
    stop_child_within(child, UNREADY_DAEMON_GRACE).await;
}

async fn stop_child_within(child: &mut std::process::Child, grace: std::time::Duration) {
    // A reaped child's pid may be reused, so signal only one `try_wait` shows still running.
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    );
    let deadline = tokio::time::Instant::now() + grace;
    while !matches!(child.try_wait(), Ok(Some(_))) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
}

async fn migrate_managed_launch(
    transaction: crate::daemon::lifecycle::Transaction,
    full: bool,
) -> Result<crate::daemon::lifecycle::Transaction> {
    migrate_managed_launch_reporting(transaction, full, crate::cli::migrate::stderr_reporter())
        .await
}

async fn migrate_managed_launch_reporting(
    transaction: crate::daemon::lifecycle::Transaction,
    full: bool,
    reporter: crate::migrations::progress::Reporter,
) -> Result<crate::daemon::lifecycle::Transaction> {
    tokio::task::spawn_blocking(move || {
        crate::migrations::ensure_schema_supported()?;
        if full {
            let serve = try_lock_serve()?.context("serve or migration is still running")?;
            crate::migrations::run_migrations_under_exclusion(
                Some(reporter),
                false,
                &transaction,
                &serve,
            )?;
        } else {
            crate::migrations::reconcile_serve_launch_under_transaction(&transaction)?;
        }
        Ok(transaction)
    })
    .await?
}

/// Replay the managed launch with the current executable, retaining it before stop.
#[tracing::instrument(target = "serve.lifecycle", skip_all)]
pub async fn restart_daemon() -> Result<()> {
    restart_daemon_with_receipt(None, true).await.map(|_| ())
}

pub(crate) async fn restart_daemon_with_receipt(
    override_args: Option<ServeArgs>,
    announce: bool,
) -> Result<ServeLaunch> {
    let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
    replay_managed_launch(transaction, override_args, announce, None).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TuiRestart {
    Restarted,
    /// The Daemon the offer was made for is gone; nothing was touched.
    DaemonChanged,
}

/// `aoe serve --restart` for the TUI, which must not write to the terminal it
/// owns, limited to the Daemon `expected` that the offer was made for.
pub(crate) async fn restart_daemon_for_tui(
    expected: crate::daemon::DaemonIncarnation,
    progress: crate::migrations::progress::Reporter,
) -> Result<TuiRestart> {
    restart_daemon_if_current(expected, daemon_status, progress).await
}

async fn restart_daemon_if_current(
    expected: crate::daemon::DaemonIncarnation,
    status: impl FnOnce() -> DaemonStatus,
    progress: crate::migrations::progress::Reporter,
) -> Result<TuiRestart> {
    let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
    let current = match status() {
        DaemonStatus::Verified(pid) => crate::daemon::DaemonIncarnation::of(pid)?,
        DaemonStatus::Absent | DaemonStatus::Unverified => None,
    };
    if current != Some(expected) {
        return Ok(TuiRestart::DaemonChanged);
    }
    replay_managed_launch(transaction, None, false, Some(progress)).await?;
    Ok(TuiRestart::Restarted)
}

fn replay_args(
    launch: &ServeLaunch,
    override_args: Option<ServeArgs>,
    predecessor_passphrase: Option<&str>,
    resolve_port: impl FnOnce(&mut ServeArgs) -> Result<()>,
) -> Result<ServeArgs> {
    let mut args = match override_args {
        Some(requested) => launch.overlay_tui_args(requested),
        None => launch.to_serve_args(None),
    };
    args.passphrase =
        resolve_launch_passphrase(args.passphrase.take(), Some(predecessor_passphrase), || {
            None
        });
    // A core-only record has no port to replay when the request enables the dashboard.
    resolve_port(&mut args)?;
    Ok(args)
}

async fn replay_managed_launch(
    transaction: crate::daemon::lifecycle::Transaction,
    override_args: Option<ServeArgs>,
    announce: bool,
    progress: Option<crate::migrations::progress::Reporter>,
) -> Result<ServeLaunch> {
    let stage = |message: &str| {
        if let Some(progress) = &progress {
            progress(crate::migrations::progress::Event::Step(message.to_owned()));
        }
    };
    let Some(pid) = tokio::task::spawn_blocking(daemon_pid).await? else {
        bail!(
            "No running aoe serve daemon to restart.\n\
             Start one with: aoe serve"
        );
    };
    let transaction = migrate_managed_launch(transaction, false).await?;

    let (launch, predecessor_passphrase) = tokio::task::spawn_blocking(move || {
        let launch = managed_launch(pid)?;
        let passphrase = recall_serve_passphrase(&launch)?;
        Ok::<_, anyhow::Error>((launch, passphrase))
    })
    .await??;
    let args = replay_args(
        &launch,
        override_args,
        predecessor_passphrase.as_deref(),
        |args| {
            args.resolve_port(|| crate::session::config::DEFAULT_SERVE_PORT)?;
            args.resolve_funnel_port()
        },
    )?;
    validate_launch_args(&launch.profile, &args).await?;
    // Refuse a disallowed Funnel port before the running Daemon is stopped.
    if let Some(port) = args.funnel_port {
        use crate::server::tunnel::{preflight_funnel_port, skips_tailscale, tailscale_probe};
        let skipped = skips_tailscale(
            args.no_tailscale,
            args.tunnel_name.as_deref(),
            args.tunnel_url.as_deref(),
        );
        if !skipped && tailscale_probe().await.use_funnel()? {
            preflight_funnel_port(port.number()).await?;
        }
    }
    retain_rollback_launch(&transaction, &launch, predecessor_passphrase.as_deref())?;

    if announce {
        println!("Restarting aoe serve daemon (PID {pid})…");
    }
    tracing::info!(target: "serve.lifecycle", old_pid = pid, "restarting daemon");
    let replaced = async {
        stage("Stopping the old Daemon");
        stop_daemon_locked(&transaction, AfterStop::Replacement, announce).await?;
        stage("Applying data migrations");
        let reporter = progress
            .clone()
            .unwrap_or_else(crate::cli::migrate::stderr_reporter);
        let transaction = migrate_managed_launch_reporting(transaction, true, reporter).await?;
        stage("Starting the new Daemon");
        complete_rollback_after(
            start_daemon(&launch.profile, &args, &transaction, announce).await,
        )?;
        tokio::task::spawn_blocking(|| {
            managed_launch(daemon_pid().context("Restart successor is unavailable")?)
        })
        .await?
    }
    .await;
    let successor = match replaced {
        Ok(successor) => successor,
        Err(error) => {
            let core_only = args.core_only;
            return Err(
                tokio::task::spawn_blocking(move || report_if_stopped(error, core_only)).await?,
            );
        }
    };
    tracing::info!(target: "serve.lifecycle", old_pid = pid, new_pid = successor.pid, "daemon restarted");
    Ok(successor)
}

/// Says how to start AoE again when a failed restart left no Daemon behind.
fn report_if_stopped(error: anyhow::Error, core_only: bool) -> anyhow::Error {
    if daemon_status() != DaemonStatus::Absent {
        return error;
    }
    // A successor that became ready before it died has already consumed the retained launch.
    let command = if retained_launch().is_ok() {
        "aoe serve --rollback"
    } else if core_only {
        "aoe serve --core-only"
    } else {
        "aoe serve"
    };
    error.context(format!(
        "The restart failed and AoE is stopped. Start it again with `{command}`"
    ))
}

fn stale_cleanup_notice(pid: i32, announce: bool) -> Option<&'static str> {
    let cleared = clear_serve_state(pid);
    announce.then_some(if cleared {
        "Daemon was not running (stale PID file cleaned up)"
    } else {
        "Daemon was not running; serve state changed meanwhile and was preserved"
    })
}
/// Opaque Daemon incarnation observed before a TUI control request is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TuiControlTarget {
    process: Option<(u32, crate::process::ProcessBirthIdentity, Option<String>)>,
}

impl TuiControlTarget {
    pub(crate) fn is_running(&self) -> bool {
        self.process.is_some()
    }
}

struct TuiObservedDaemon {
    target: TuiControlTarget,
    dashboard: bool,
    passphrase: bool,
}

pub(crate) fn tui_control_target() -> Result<TuiControlTarget> {
    Ok(tui_observed_daemon()?.target)
}

fn tui_observed_daemon() -> Result<TuiObservedDaemon> {
    let mut dashboard = false;
    let mut passphrase = false;
    let process = match daemon_status() {
        DaemonStatus::Absent => None,
        DaemonStatus::Unverified => bail!("Cannot verify the Daemon; inspect `aoe serve --status`"),
        DaemonStatus::Verified(pid) => {
            let birth = crate::process::process_birth_identity(pid)?
                .context("Daemon exited while its identity was being observed")?;
            let launch = launch_file("serve.launch")?
                .read()?
                .map(|raw| serde_json::from_str::<ServeLaunch>(&raw))
                .transpose()?;
            let instance = match launch {
                Some(launch) if launch.pid == pid => {
                    anyhow::ensure!(
                        !launch_contradicts(&launch, pid, instance_is_live(&launch, pid)),
                        "Daemon launch identity contradicts its process; preserving serve state"
                    );
                    dashboard = !launch.core_only;
                    passphrase = launch.has_passphrase;
                    launch.instance_id
                }
                _ => {
                    dashboard = true;
                    passphrase = true;
                    None
                }
            };
            Some((pid, birth, instance))
        }
    };
    Ok(TuiObservedDaemon {
        target: TuiControlTarget { process },
        dashboard,
        passphrase,
    })
}

#[cfg(test)]
pub(crate) fn wait_for_test_daemon(child: &mut std::process::Child) -> TuiControlTarget {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = child.try_wait().expect("fixture process status");
        assert!(status.is_none(), "Daemon fixture exited: {status:?}");
        match tui_control_target() {
            Ok(target)
                if target
                    .process
                    .as_ref()
                    .is_some_and(|(pid, ..)| *pid == child.id()) =>
            {
                return target;
            }
            observed => assert!(
                std::time::Instant::now() < deadline,
                "Daemon fixture identity did not become observable: {observed:?}"
            ),
        }
        std::thread::yield_now();
    }
}

/// Holds lifecycle exclusion through a strictly incarnation-bound mutation.
pub(crate) struct TuiControlLease {
    transaction: crate::daemon::lifecycle::Transaction,
    target: TuiControlTarget,
}

impl TuiControlLease {
    pub(crate) async fn prepare(
        target: TuiControlTarget,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        let transaction = tui_lifecycle_transaction(cancel).await?;
        anyhow::ensure!(
            !cancel.is_cancelled()
                && tokio::task::spawn_blocking(tui_control_target).await?? == target
                && !cancel.is_cancelled(),
            "Daemon identity changed before control admission; preserving its successor"
        );
        Ok(Self {
            transaction,
            target,
        })
    }

    /// The Funnel port of the observed Daemon's launch record, so a `--funnel-port` launch is
    /// respected. A record from before `funnel_port` names 443. With no Daemon the `[serve]`
    /// setting names the port. A live Daemon whose port can't be established, or that doesn't
    /// run Funnel, is refused rather than guessed, so no unrelated port is touched.
    pub(crate) fn funnel_port(&self) -> Result<crate::session::config::FunnelPort> {
        let Some((pid, _, _)) = self.target.process.as_ref() else {
            return Ok(crate::session::config::ServeConfig::load_strict()?.funnel_port);
        };
        let launch = running_launch(*pid)
            .context("The Daemon has no launch record of its own; its Funnel port is unknown")?;
        let port = rollback_args(&launch, None)?
            .funnel_port
            .context("The Daemon's launch does not run Funnel")?;
        anyhow::ensure!(
            tui_control_target()? == self.target,
            "Daemon identity changed while resolving its Funnel port; preserving its successor"
        );
        Ok(port)
    }

    pub(crate) async fn stop(&self) -> Result<()> {
        if self.target.process.is_none() {
            return Ok(());
        }
        stop_daemon_locked(&self.transaction, AfterStop::Nothing, false).await
    }

    async fn restart(self, args: ServeArgs) -> Result<ServeLaunch> {
        replay_managed_launch(self.transaction, Some(args), false, None).await
    }
}

async fn tui_lifecycle_transaction(
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<crate::daemon::lifecycle::Transaction> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Serve operation cancelled before admission"),
        result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            crate::daemon::lifecycle::Transaction::acquire(),
        ) => result.context("Daemon lifecycle is busy; inspect status before retrying")?,
    }
}

/// Read-only observation can diagnose an exited owner, never adopt its replacement.
pub(crate) struct TuiObservationLease {
    _transaction: crate::daemon::lifecycle::Transaction,
    observed: TuiObservedDaemon,
    exited_process: Option<(u32, crate::process::ProcessBirthIdentity)>,
}

impl TuiObservationLease {
    pub(crate) async fn prepare(
        expected: Option<TuiControlTarget>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Self> {
        let transaction = tui_lifecycle_transaction(cancel).await?;
        anyhow::ensure!(!cancel.is_cancelled(), "Serve observation cancelled");
        let observed = tui_observed_daemon()?;
        let exited_process = match expected {
            Some(expected) if tui_observed_exit(&expected, &observed.target)?.is_some() => {
                expected.process.map(|(pid, birth, _)| (pid, birth))
            }
            _ => None,
        };
        Ok(Self {
            _transaction: transaction,
            observed,
            exited_process,
        })
    }

    pub(crate) fn is_running(&self) -> bool {
        self.observed.target.is_running()
    }

    pub(crate) fn has_dashboard(&self) -> bool {
        self.observed.dashboard
    }

    pub(crate) fn has_passphrase(&self) -> bool {
        self.observed.passphrase
    }

    pub(crate) fn recheck(&mut self) -> Result<()> {
        let current = tui_control_target()?;
        if tui_observed_exit(&self.observed.target, &current)?.is_some() {
            self.exited_process = self
                .observed
                .target
                .process
                .take()
                .map(|(pid, birth, _)| (pid, birth));
            self.observed.dashboard = false;
            self.observed.passphrase = false;
        }
        self.observed.target = current;
        Ok(())
    }

    pub(crate) fn into_target_and_tail(
        self,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> (TuiControlTarget, crate::acp::client::autostart::LogContext) {
        let Self {
            _transaction,
            observed,
            exited_process,
        } = self;
        // Diagnostic scans must not retain lifecycle exclusion after the identity recheck.
        drop(_transaction);
        let tail = exited_process
            .as_ref()
            .map(|(pid, birth)| {
                crate::acp::client::autostart::startup_log_tail(*pid, birth, cancel)
            })
            .unwrap_or_default();
        (observed.target, tail)
    }

    pub(crate) fn into_target(self) -> TuiControlTarget {
        self.observed.target
    }
}

fn tui_observed_exit(
    expected: &TuiControlTarget,
    current: &TuiControlTarget,
) -> Result<Option<u32>> {
    if expected == current {
        return Ok(None);
    }
    let changed = "Daemon identity changed during observation; preserving its successor";
    anyhow::ensure!(!current.is_running(), "{changed}");
    let Some((pid, birth, instance)) = &expected.process else {
        bail!("{changed}");
    };
    anyhow::ensure!(
        !crate::process::process_birth_is_live(*pid, birth)?,
        "{changed}"
    );
    anyhow::ensure!(
        crate::process::process_birth_identity(*pid)?
            .as_ref()
            .is_none_or(|now| now == birth),
        "{changed}"
    );
    if let Some(raw) = launch_file("serve.pid")?.read()? {
        anyhow::ensure!(parse_positive_pid(&raw) == Some(*pid as i32), "{changed}");
    }
    if let Some(raw) = launch_file("serve.launch")?.read()? {
        let launch: ServeLaunch = serde_json::from_str(&raw)?;
        anyhow::ensure!(
            launch.pid == *pid && launch.instance_id == *instance,
            "{changed}"
        );
    }
    Ok(Some(*pid))
}

fn bail_foreign_pid(pid: i32) -> Result<()> {
    if clear_serve_state(pid) {
        bail!("PID {pid} belongs to a different process (stale PID file). Cleaned up.");
    }
    bail!("PID {pid} belongs to a different process; serve state changed meanwhile and was preserved.");
}

#[tracing::instrument(target = "serve.shutdown", skip_all)]
pub(crate) async fn stop_daemon() -> Result<()> {
    let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
    stop_daemon_locked(&transaction, AfterStop::Nothing, true).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterStop {
    Nothing,
    /// A new Daemon, which cannot start while `serve.lock` is held.
    Replacement,
}

/// How long a lock may outlive the observed exit of the Daemon that held it.
const LOCK_RELEASE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// The lifetime lease of a Daemon that exited, or `None` while another process keeps it.
/// macOS hides an exiting process before it closes its files, the lowest descriptor last, so the
/// lease and then `serve.lock` can still be held for a moment. A `serve.lock` held past the
/// deadline refuses only a replacement: the lease alone proves that the state has no owner.
async fn lifetime_after_exit(
    transaction: &crate::daemon::lifecycle::Transaction,
    next: AfterStop,
) -> Result<Option<crate::daemon::lifecycle::Lifetime>> {
    let deadline = std::time::Instant::now() + LOCK_RELEASE_GRACE;
    let mut lifetime = None;
    let mut reported = None;
    loop {
        if lifetime.is_none() {
            lifetime = transaction.try_lifetime()?;
        }
        let held = if lifetime.is_none() {
            "daemon/lifetime.lock"
        } else if matches!(try_lock_serve(), Ok(None)) {
            "serve.lock"
        } else {
            return Ok(lifetime);
        };
        if std::time::Instant::now() >= deadline {
            anyhow::ensure!(
                lifetime.is_none() || next == AfterStop::Nothing,
                "Daemon exited, but another process holds serve.lock; preserving serve state"
            );
            return Ok(lifetime);
        }
        if reported.replace(held) != Some(held) {
            tracing::info!(target: "serve.lifecycle", "{held} is still held after the Daemon exited; waiting");
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// A lease that cannot be taken after the exit must be refused while the Daemon still runs.
fn check_lifetime_lock(
    transaction: &crate::daemon::lifecycle::Transaction,
    pid: u32,
) -> Result<()> {
    transaction.try_lifetime().with_context(|| {
        format!("Cannot use the lifetime lock; the Daemon (PID {pid}) was left running")
    })?;
    Ok(())
}

async fn stop_daemon_locked(
    transaction: &crate::daemon::lifecycle::Transaction,
    next: AfterStop,
    announce: bool,
) -> Result<()> {
    let path = pid_file_path()?;

    if !path.exists() {
        tracing::warn!(target: "serve.shutdown", path = %path.display(), "no pid file; daemon not running");
        bail!(
            "No running daemon found (no PID file at {})",
            path.display()
        );
    }

    let pid_str = crate::session::ResolvedDataFile::open(&path)?
        .read()?
        .with_context(|| format!("PID file disappeared at {}", path.display()))?;
    let pid = parse_positive_pid(&pid_str)
        .ok_or_else(|| anyhow::anyhow!("Invalid PID in {}: {}", path.display(), pid_str.trim()))?;
    let probe = classify_daemon_probe(nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        None,
    ));
    if probe == DaemonProbeDisposition::Stale {
        if let Some(notice) = stale_cleanup_notice(pid, announce) {
            println!("{notice}");
        }
        return Ok(());
    }
    // A pid we cannot signal has no capturable handle below, so settle a foreign
    // owner here without signalling.
    if probe == DaemonProbeDisposition::Indeterminate
        && inspect_daemon_process(pid) == DaemonProcessIdentity::Foreign
    {
        return bail_foreign_pid(pid);
    }

    // Capture before inspecting custody, so process exit or PID reuse during
    // inspection can never redirect a later signal to another incarnation.
    let birth = crate::process::process_birth_identity(pid as u32)?
        .context("Daemon exited before its physical identity could be captured; retry stop")?;
    let process = crate::process::CapturedProcess::capture(pid as u32, &birth)?
        .context("Daemon incarnation changed before shutdown; preserving serve state")?;
    let (identity, contradicts) = tokio::task::spawn_blocking(move || {
        let identity = inspect_daemon_process(pid);
        let contradicts = matches!(identity, DaemonProcessIdentity::Verified)
            && serve_launch_contradicts(pid as u32);
        (identity, contradicts)
    })
    .await?;
    match identity {
        DaemonProcessIdentity::Verified => {
            if contradicts {
                bail!(
                    "PID {} is an aoe serve process, but not the daemon recorded in \
                     serve.launch (recycled PID); preserving serve state.",
                    pid
                );
            }
        }
        DaemonProcessIdentity::Foreign => return bail_foreign_pid(pid),
        DaemonProcessIdentity::Indeterminate => {
            bail!(
                "Could not verify whether PID {} is an aoe serve daemon; \
                 preserving serve state. Retry once process inspection works.",
                pid
            );
        }
    }
    check_lifetime_lock(transaction, pid as u32)?;
    anyhow::ensure!(
        crate::process::process_birth_identity(pid as u32)?.as_ref() == Some(&birth)
            && !process.exited()?,
        "Daemon incarnation changed during authorization; preserving serve state"
    );
    tracing::info!(target: "serve.shutdown", pid, "sending SIGTERM to daemon");
    process.signal(nix::libc::SIGTERM)?;
    let term_deadline = std::time::Instant::now() + std::time::Duration::from_secs(7);
    let mut kill_deadline = None;
    while !process.exited()? {
        let now = std::time::Instant::now();
        match kill_deadline {
            Some(deadline) => anyhow::ensure!(
                now < deadline,
                "Daemon physical exit remains unproven after shutdown; preserving serve state"
            ),
            None if now >= term_deadline => {
                // Authority stays with the handle captured before SIGTERM.
                // A zombie has exited even while kill(pid, 0) still succeeds.
                process.signal(nix::libc::SIGKILL)?;
                kill_deadline = Some(now + std::time::Duration::from_secs(2));
            }
            None => {}
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // Held so the state is deleted only while nothing else owns the namespace.
    let _lifetime = lifetime_after_exit(transaction, next).await?.context(
        "Daemon exited, but another process holds the serve lifetime lease; preserving serve state",
    )?;
    clear_serve_state(pid);
    if announce {
        println!("Stopped aoe serve daemon (PID {})", pid);
    }
    Ok(())
}

/// Print the running daemon's PID, mode, URLs, and log path. Exits
/// non-zero (via `bail!`) when no daemon is running so shell scripts
/// can branch on it (`aoe serve --status && …`).
async fn print_status() -> Result<()> {
    // `AOE_DAEMON_URL` retargets every `aoe` invocation at a remote
    // daemon (see docs/acp.md). `--status` follows the same rule:
    // when the env override is set, report the remote endpoint's
    // health instead of the local PID file.
    if let Some(endpoint) = crate::acp::client::discovery::discover_env() {
        let client = crate::acp::client::HttpClient::new(endpoint.clone())
            .map_err(|e| anyhow::anyhow!("http client init failed: {e}"))?;
        match client.health_check().await {
            Ok(()) => {
                println!("Daemon: reachable (remote via AOE_DAEMON_URL)");
                println!(
                    "Token:  {}",
                    if endpoint.has_token() { "set" } else { "unset" }
                );
                Ok(())
            }
            Err(e) => bail!(
                "AOE_DAEMON_URL is set but the daemon is unreachable ({e}); check the address or unset to use a local daemon"
            ),
        }
    } else {
        print_local_status()
    }
}

fn print_local_status() -> Result<()> {
    let Some(pid) = daemon_pid() else {
        bail!("Daemon: not running\nStart one with: aoe serve");
    };

    let mode = read_serve_mode_label().unwrap_or("unknown");
    let urls = read_serve_urls();
    // Resolve the configured log path (default debug.log under app_dir).
    // The daemon's tracing and stdout/stderr both land here post-consolidation;
    // `serve.log` is retired.
    let log_path = stdio_redirect_path().ok();

    println!("Daemon: running (PID {})", pid);
    println!("Mode:   {}", mode);
    if let Some(primary) = urls.first() {
        println!("URL:    {}", primary.url);
        for u in urls.iter().skip(1) {
            let label = u.label.as_deref().unwrap_or("alt");
            println!("        {} {}", label, u.url);
        }
    } else {
        println!("URL:    (serve.url missing)");
    }
    if let Some(line) = funnel_status_line(mode, read_serve_funnel()) {
        println!("{line}");
    }
    if let Some(p) = log_path {
        println!("Log:    {}", p.display());
    }
    Ok(())
}

/// Cached label of the running daemon's serve mode, refreshed by pid.
pub fn cached_serve_mode_label() -> Option<&'static str> {
    static CACHE: Mutex<Option<(u32, Option<&'static str>)>> = Mutex::new(None);

    let pid = daemon_pid()?;
    if let Ok(mut guard) = CACHE.lock() {
        if let Some((cached_pid, cached_label)) = *guard {
            if cached_pid == pid {
                return cached_label;
            }
        }
        let label = read_serve_mode_label();
        *guard = Some((pid, label));
        label
    } else {
        read_serve_mode_label()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hooks_are_never_asked_from_the_tui_a_daemon_child_or_foreground() {
        use clap::Parser;
        let parse = |argv: &[&str]| {
            let mut full = vec!["aoe", "serve"];
            full.extend_from_slice(argv);
            match crate::cli::Cli::try_parse_from(full)
                .expect("argv parses")
                .command
            {
                Some(crate::cli::Commands::Serve(args)) => args,
                _ => panic!("expected a serve invocation"),
            }
        };
        for (argv, announce, expected) in [
            (&[][..], true, true),
            (&[][..], false, false),
            (&["--foreground"][..], true, false),
            (&["--daemon-child"][..], true, false),
        ] {
            assert_eq!(
                super::may_ask_about_hooks(&parse(argv), announce),
                expected,
                "{argv:?} announce={announce}"
            );
        }
    }

    #[test]
    fn hooks_are_asked_only_when_the_launch_starts_a_daemon() {
        use super::{launch_starts_daemon, DaemonStatus};
        let other = std::process::id().wrapping_add(1);
        for (status, running_core_only, core_only, expected) in [
            (DaemonStatus::Absent, false, false, true),
            (DaemonStatus::Unverified, false, false, false),
            (DaemonStatus::Verified(other), false, false, false),
            (DaemonStatus::Verified(other), true, false, true),
            (DaemonStatus::Verified(other), true, true, false),
        ] {
            assert_eq!(
                launch_starts_daemon(status, |_| running_core_only, core_only),
                expected,
                "{status:?} running_core_only={running_core_only} core_only={core_only}"
            );
        }
    }

    #[test]
    fn funnel_status_line_uses_cli_wording() {
        use crate::server::tunnel::FunnelReach;
        let lost = super::funnel_status_line("tailscale", FunnelReach::Lost).unwrap();
        assert!(lost.starts_with("Funnel: "));
        assert!(lost.contains("aoe serve"));
        assert!(!lost.contains("Remote Access"));

        let unknown = super::funnel_status_line("tailscale", FunnelReach::Unknown).unwrap();
        assert!(unknown.starts_with("Funnel: Tailscale isn't answering"));

        assert_eq!(
            super::funnel_status_line("tailscale", FunnelReach::Ours),
            None
        );
        assert_eq!(super::funnel_status_line("local", FunnelReach::Lost), None);
        assert_eq!(super::funnel_status_line("tunnel", FunnelReach::Lost), None);
    }

    #[test]
    fn serve_detaches_unless_foreground_or_supervised() {
        use clap::Parser;
        // (flags, supervisor, result)
        for (flags, supervisor, want) in [
            (&[][..], None, Ok(true)),
            (&[], Some("it runs as PID 1"), Err("it runs as PID 1")),
            (&["--foreground"], Some("it runs as PID 1"), Ok(false)),
            (&["--daemon"], None, Ok(true)),
            (
                &["--daemon"],
                Some("NOTIFY_SOCKET is set"),
                Err("NOTIFY_SOCKET is set"),
            ),
        ] {
            let mut argv = vec!["aoe", "serve"];
            argv.extend(flags);
            let Some(crate::cli::Commands::Serve(args)) =
                crate::cli::Cli::try_parse_from(&argv).unwrap().command
            else {
                unreachable!()
            };
            assert_eq!(super::detaches(&args, supervisor), want, "{argv:?}");
        }
    }

    #[test]
    fn open_picks_the_loopback_url_unless_plaintext_remote_and_clients_skip_plaintext_lan() {
        let url = |label: Option<&str>, url: &str| super::ServeUrl {
            label: label.map(str::to_string),
            url: url.to_string(),
        };
        // (urls, plaintext remote allowed, opened, a Client's local browser URL)
        for (urls, plaintext, want, local) in [
            (
                vec![url(None, "http://127.0.0.1:8080/?token=t")],
                false,
                Some("http://127.0.0.1:8080/?token=t"),
                Some("http://127.0.0.1:8080/?token=t"),
            ),
            (
                vec![url(None, "http://[::1]:8080/?token=t")],
                false,
                Some("http://[::1]:8080/?token=t"),
                Some("http://[::1]:8080/?token=t"),
            ),
            (
                vec![
                    url(None, "http://192.168.1.2:8080/"),
                    url(Some("localhost"), "http://localhost:8080/"),
                ],
                false,
                Some("http://localhost:8080/"),
                Some("http://localhost:8080/"),
            ),
            (
                vec![url(None, "https://box.ts.net/")],
                false,
                None,
                Some("https://box.ts.net/"),
            ),
            (
                vec![url(None, "http://192.168.1.2:8080/")],
                true,
                Some("http://192.168.1.2:8080/"),
                None,
            ),
            (vec![], true, None, None),
        ] {
            assert_eq!(
                super::browser_url(&urls, plaintext).as_deref(),
                want,
                "{urls:?} {plaintext}"
            );
            assert_eq!(
                super::local_browser_url(&urls).as_deref(),
                local,
                "{urls:?}"
            );
        }
    }

    #[test]
    fn tailnet_notices_treat_a_private_route_as_normal() {
        use super::NoticeSurface::{Cli, Tui};
        use super::{funnel_notice, funnel_status_line};
        use crate::server::tunnel::FunnelReach::{self, *};
        // (reach, tailnet mode, notice present, words it must contain)
        let cases: [(FunnelReach, bool, bool, &str); 8] = [
            (Tailnet, true, false, ""),
            (Tailnet, false, true, "Funnel is off"),
            (Ours, false, false, ""),
            (Public, true, true, "public internet"),
            (Lost, true, true, "Tailscale Serve"),
            (Lost, false, true, "Tailscale Funnel"),
            (Unknown, true, true, "tailnet link"),
            (Unknown, false, true, "Funnel link"),
        ];
        for (reach, tailnet, present, words) in cases {
            for surface in [Tui, Cli] {
                let notice = funnel_notice(reach, tailnet, surface);
                assert_eq!(notice.is_some(), present, "{reach:?} tailnet={tailnet}");
                if let Some(notice) = notice {
                    assert!(
                        notice.contains(words),
                        "{reach:?} tailnet={tailnet}: {notice}"
                    );
                }
            }
        }
        assert_eq!(funnel_status_line("tailnet", Tailnet), None);
        let serve = funnel_status_line("tailnet", Lost).unwrap();
        assert!(serve.starts_with("Serve: "), "{serve}");
        let funnel = funnel_status_line("tailscale", Lost).unwrap();
        assert!(funnel.starts_with("Funnel: "), "{funnel}");
    }

    #[tokio::test(start_paused = true)]
    async fn daemon_readiness_outcomes() {
        use std::os::unix::process::ExitStatusExt;
        let pid = 42_424_242;
        let log_path = "/private/readiness-fixture-e7f9.log";
        let log = format!("\nLog: {log_path}");
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(105);
        let mut polls = 0;
        let mut observed_ready = false;
        await_daemon_ready(
            pid,
            &log,
            far,
            || Ok(None),
            || {
                polls += 1;
                observed_ready = polls >= 3;
                Box::pin(std::future::ready(Ok(observed_ready)))
            },
        )
        .await
        .unwrap();
        assert!(observed_ready);
        assert!(tokio::time::Instant::now() < far);

        let started = tokio::time::Instant::now();
        let err = await_daemon_ready(
            pid,
            &log,
            far,
            || Ok(Some(std::process::ExitStatus::from_raw(1 << 8))),
            || panic!("readiness must not be probed after child exit"),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(log_path), "{err:#}");
        assert_eq!(tokio::time::Instant::now(), started);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(105);
        let err = await_daemon_ready(
            pid,
            &log,
            deadline,
            || Ok(None),
            || Box::pin(async { Ok(false) }),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(log_path), "{err:#}");
        assert!(err.to_string().contains(&pid.to_string()), "{err:#}");
        assert_eq!(tokio::time::Instant::now(), deadline);

        const PROBE_FAILURE: &str = "readiness fixture failure";
        let mut probe = Some(tokio::task::spawn_blocking(|| -> bool {
            panic!("{PROBE_FAILURE}");
        }));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(105);
        let err = await_daemon_ready(
            pid,
            &log,
            deadline,
            || Ok(None),
            || {
                let probe = probe.take();
                Box::pin(async move {
                    match probe {
                        Some(probe) => Ok(probe.await?),
                        None => Ok(false),
                    }
                })
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.downcast_ref::<tokio::task::JoinError>()
                .is_some_and(|error| error.is_panic()),
            "{err:#}"
        );
        assert!(err.to_string().contains(log_path), "{err:#}");
        assert!(err.to_string().contains(&pid.to_string()), "{err:#}");
        assert!(format!("{err:#}").contains(PROBE_FAILURE), "{err:#}");
        assert!(tokio::time::Instant::now() < deadline);
    }

    use super::*;

    #[tokio::test]
    async fn an_already_exited_daemon_is_not_signalled() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Reap it as the readiness loop does, then keep the pid from a stale signal.
        while child.try_wait().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline, "child never exited");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let started = std::time::Instant::now();
        stop_child_within(&mut child, std::time::Duration::from_secs(30)).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn an_unready_daemon_is_stopped_within_the_grace() {
        // The ready file is touched once the shell has installed its trap.
        for (trap, kill_expected) in [("exit 0", false), ("", true)] {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let mut child = std::process::Command::new("sh")
                .args([
                    "-c",
                    r#"trap "$2" TERM; touch "$1"; while :; do sleep 0.05; done"#,
                    "sh",
                ])
                .arg(&ready)
                .arg(trap)
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !ready.exists() {
                assert!(std::time::Instant::now() < deadline, "shell never started");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let grace = std::time::Duration::from_millis(500);
            let started = std::time::Instant::now();
            stop_child_within(&mut child, grace).await;
            let elapsed = started.elapsed();
            assert!(child.try_wait().unwrap().is_some(), "child must be reaped");
            if kill_expected {
                assert!(elapsed >= grace, "{elapsed:?}");
            } else {
                assert!(elapsed < grace, "{elapsed:?}");
            }
        }
    }

    #[tokio::test]
    async fn cityhall_refusal_cannot_reflect_the_bearer_into_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let token = "cityhall-secret-for-reflection";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let read = stream.read(&mut request).await.unwrap();
            assert!(read > 0, "the client must send its request");
            stream.write_all(format!("HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token}", token.len()).as_bytes()).await.unwrap();
        });
        let error = fetch_cityhall_bundle(&format!("http://{address}/api/cityhall/bundle"), token)
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(!format!("{error:#} {error:?}").contains(token));
        assert!(
            matches!(error.downcast_ref::<crate::daemon::DaemonClientError>(),
            Some(crate::daemon::DaemonClientError::Status { status, .. }) if *status == reqwest::StatusCode::FORBIDDEN)
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cityhall_cache_survives_a_failed_project_clone_and_an_outage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let _home = crate::session::test_support::isolate_app_dir();
        let cache = crate::session::cityhall_bundle::cache_path().unwrap();

        // No cache and no server: a first boot must fail.
        let down = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let down_url = format!("http://{}/bundle", down.local_addr().unwrap());
        drop(down);
        let _env = crate::session::test_support::EnvGuard::set(&[(BUNDLE_URL_ENV, down_url)])
            .and_set(BUNDLE_TOKEN_ENV, "t");
        assert!(apply_cityhall_bundle().await.is_err());
        assert!(!cache.exists());

        // Boot 1: the bundle applies but its project cannot be cloned.
        let missing = _home.path().join("no-such-remote");
        let body = format!(
            "schema_version = 1\n[[projects]]\nname = \"p\"\nremote = \"{}\"\n",
            missing.display()
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/bundle", listener.local_addr().unwrap());
        let served = body.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{served}",
                served.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
        });
        let boot1 = crate::session::test_support::EnvGuard::set(&[(BUNDLE_URL_ENV, url)]);
        apply_cityhall_bundle().await.unwrap();
        server.await.unwrap();
        assert!(!crate::session::get_app_dir()
            .unwrap()
            .join("repos/p")
            .exists());
        assert_eq!(std::fs::read_to_string(&cache).unwrap(), body);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cache).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Boot 2: the service is down, the cache lets the workspace start.
        drop(boot1);
        apply_cityhall_bundle().await.unwrap();
    }

    #[test]
    fn cloudflared_skipped_when_tailscale_available_and_default_flags() {
        // Regression: aoe serve --remote with Tailscale up and cloudflared
        // missing was failing because of the unconditional check. Tailscale
        // alone is enough.
        assert!(!cloudflared_required(false, false, true));
    }

    #[test]
    fn cloudflared_required_when_no_tailscale_flag_set() {
        assert!(cloudflared_required(true, false, true));
    }

    #[test]
    fn serve_port_prefers_environment_over_config() {
        let os = |value: &str| Some(std::ffi::OsString::from(value));
        let cases: [(Option<std::ffi::OsString>, Option<u16>); 7] = [
            (None, Some(9000)),
            (os(""), Some(9000)),
            (os("8090"), Some(8090)),
            (os(" 65535 "), Some(65535)),
            (os("0"), None),
            (os("65536"), None),
            (os("abc"), None),
        ];
        for (env, expected) in cases {
            assert_eq!(
                resolve_serve_port(env.clone(), || Ok(9000)).ok(),
                expected,
                "{env:?}"
            );
        }
        assert!(resolve_serve_port(None, || Ok(0)).is_err());
        assert!(resolve_serve_port(None, || anyhow::bail!("bad config")).is_err());
    }

    #[test]
    fn daemon_probe_only_marks_missing_process_as_stale() {
        let cases = [
            (Ok(()), DaemonProbeDisposition::VerifyIdentity),
            (Err(nix::errno::Errno::ESRCH), DaemonProbeDisposition::Stale),
            (
                Err(nix::errno::Errno::EPERM),
                DaemonProbeDisposition::Indeterminate,
            ),
            (
                Err(nix::errno::Errno::EIO),
                DaemonProbeDisposition::Indeterminate,
            ),
        ];
        for (result, expected) in cases {
            assert_eq!(classify_daemon_probe(result), expected);
        }
    }

    #[test]
    fn daemon_command_requires_exact_executable_and_serve_subcommand() {
        let cases: &[(&[u8], bool)] = &[
            (b"/usr/local/bin/aoe\0serve\0--daemon\0", true),
            (b"agent-of-empires serve --daemon", true),
            (b"aoe --profile work serve --daemon", true),
            (b"aoe --profile=work serve --daemon", true),
            (b"aoe --no-autostart serve --daemon", true),
            (b"aoe update", false),
            (b"aoe --profile serve update", false),
            (b"aoe --some-option serve update", false),
            (b"/tmp/aoe-helper serve", false),
            (b"runner --label aoe serve", false),
        ];
        for (command, expected) in cases {
            assert_eq!(command_is_aoe_serve(command), *expected, "{command:?}");
        }
    }

    #[test]
    fn renamed_binary_is_the_daemon_only_with_launch_evidence() {
        let argv: &[(&[&[u8]], bool)] = &[
            (&[b"/x/aoe-darwin-arm64", b"serve", b"--daemon-child"], true),
            (
                &[
                    b"/x/aoe-darwin-arm64",
                    b"-p",
                    b"work",
                    b"serve",
                    b"--daemon-child",
                ],
                true,
            ),
            // A path with spaces is still one argument.
            (
                &[
                    b"/Users/me/My Apps/aoe-darwin-arm64",
                    b"serve",
                    b"--daemon-child",
                ],
                true,
            ),
            (&[b"/x/aoe-darwin-arm64", b"serve", b"--daemon"], false),
            (&[b"/x/aoe-darwin-arm64", b"serve"], false),
            (
                &[
                    b"/x/aoe-darwin-arm64",
                    b"serve",
                    b"--daemon",
                    b"--daemon-child",
                ],
                false,
            ),
            (&[b"worker", b"serve", b"--daemon-children"], false),
            (
                &[b"/usr/bin/worker", b"--label", b"serve --daemon-child"],
                false,
            ),
        ];
        for (args, expected) in argv {
            assert_eq!(renamed_daemon_child_argv(args), *expected, "{args:?}");
        }

        let launch = |pid, instance: Option<&str>| ServeLaunch {
            pid,
            instance_id: instance.map(str::to_string),
            ..sample_launch()
        };
        // (launch record, instance is live, evidence)
        let cases = [
            (None, true, false),
            (Some(launch(4242, Some("i"))), false, false),
            (Some(launch(99, Some("i"))), true, false),
            (Some(launch(4242, None)), true, false),
            (Some(launch(4242, Some("i"))), true, true),
        ];
        for (record, live, expected) in cases {
            assert_eq!(
                renamed_daemon_evidence(record.as_ref(), 4242, live),
                expected,
                "{record:?} live {live}"
            );
        }
    }

    #[test]
    fn serve_and_migrate_exclude_each_other_in_both_orders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serve.lock");
        let daemon = try_lock_serve_at(&path).unwrap().expect("first holder");
        assert!(try_lock_serve_at(&path).unwrap().is_none());
        drop(daemon);
        let migrate = try_lock_serve_at(&path)
            .unwrap()
            .expect("free after release");
        assert!(try_lock_serve_at(&path).unwrap().is_none());
        drop(migrate);
    }

    #[test]
    fn daemon_pid_must_be_positive() {
        let cases = [
            ("42", Some(42)),
            (" 7\n", Some(7)),
            ("0", None),
            ("-1", None),
            ("x", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(parse_positive_pid(raw), expected, "{raw:?}");
        }
    }

    #[test]
    fn cloudflared_required_when_named_tunnel_pinned() {
        assert!(cloudflared_required(false, true, true));
    }

    #[test]
    fn cloudflared_required_when_tailscale_unavailable() {
        assert!(cloudflared_required(false, false, false));
    }

    #[test]
    fn host_is_localhost_accepts_loopback_forms() {
        assert!(host_is_localhost("localhost"));
        assert!(host_is_localhost("127.0.0.1"));
        assert!(host_is_localhost("::1"));
    }

    #[test]
    fn host_is_localhost_rejects_routable_addresses() {
        assert!(!host_is_localhost("0.0.0.0"));
        assert!(!host_is_localhost("192.168.1.1"));
        assert!(!host_is_localhost("aoe.example.com"));
    }

    #[test]
    fn resolve_auth_mode_defaults_to_token() {
        assert_eq!(resolve_auth_mode(None, false), AuthMode::Token);
    }

    #[test]
    fn resolve_auth_mode_no_auth_alias_maps_to_none() {
        assert_eq!(resolve_auth_mode(None, true), AuthMode::None);
    }

    #[test]
    fn resolve_auth_mode_explicit_wins() {
        assert_eq!(
            resolve_auth_mode(Some(AuthMode::Passphrase), false),
            AuthMode::Passphrase
        );
        assert_eq!(
            resolve_auth_mode(Some(AuthMode::None), false),
            AuthMode::None
        );
    }

    #[test]
    fn validate_token_mode_loopback_ok() {
        assert!(
            validate_auth_combination(AuthMode::Token, false, true, false, false, "127.0.0.1")
                .is_ok()
        );
    }

    #[test]
    fn validate_passphrase_without_passphrase_fails() {
        let err =
            validate_auth_combination(AuthMode::Passphrase, false, true, false, false, "127.0.0.1")
                .unwrap_err();
        assert!(err.to_string().contains("--auth=passphrase requires"));
    }

    #[test]
    fn validate_passphrase_with_passphrase_loopback_ok() {
        assert!(validate_auth_combination(
            AuthMode::Passphrase,
            true,
            true,
            false,
            false,
            "127.0.0.1"
        )
        .is_ok());
    }

    #[test]
    fn validate_none_with_passphrase_rejected() {
        let err = validate_auth_combination(AuthMode::None, true, true, false, false, "127.0.0.1")
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("--auth=none does not honor --passphrase"));
        assert!(msg.contains("--auth=passphrase"));
    }

    #[test]
    fn validate_passphrase_non_loopback_needs_behind_proxy() {
        let err =
            validate_auth_combination(AuthMode::Passphrase, true, false, false, false, "0.0.0.0")
                .unwrap_err();
        assert!(err.to_string().contains("--behind-proxy"));
    }

    #[test]
    fn validate_passphrase_non_loopback_with_behind_proxy_ok() {
        assert!(validate_auth_combination(
            AuthMode::Passphrase,
            true,
            false,
            true,
            false,
            "0.0.0.0"
        )
        .is_ok());
    }

    #[test]
    fn validate_none_non_loopback_needs_behind_proxy() {
        let err = validate_auth_combination(AuthMode::None, false, false, false, false, "0.0.0.0")
            .unwrap_err();
        assert!(err.to_string().contains("--behind-proxy"));
    }

    #[test]
    fn validate_none_needs_behind_proxy_even_on_loopback() {
        // A loopback peer is not proof of a host process: Docker Desktop,
        // OrbStack and Podman machine forward container traffic to host
        // 127.0.0.1, so TCP no-auth would hand owner authority to sandboxes.
        let err = validate_auth_combination(AuthMode::None, false, true, false, false, "127.0.0.1")
            .unwrap_err();
        assert!(err.to_string().contains("--behind-proxy"));
        assert!(
            validate_auth_combination(AuthMode::None, false, true, true, false, "127.0.0.1")
                .is_ok()
        );
    }

    #[test]
    fn validate_passphrase_with_remote_rejected() {
        let err =
            validate_auth_combination(AuthMode::Passphrase, true, true, false, true, "127.0.0.1")
                .unwrap_err();
        assert!(err.to_string().contains("in remote mode"));
    }

    #[test]
    fn remote_passphrase_needs_eight_characters_counted_raw() {
        let err = validate_remote_passphrase(Some("%G"))
            .unwrap_err()
            .to_string();
        for needle in [
            "'$X%G&TEST.demo'",
            "AOE_SERVE_PASSPHRASE='...'",
            "--passphrase-stdin",
            "aoe serve --stop",
        ] {
            assert!(err.contains(needle), "missing {needle:?}: {err}");
        }

        for (passphrase, chars) in [("%G", 2), ("abcdefg", 7), ("ääää", 4), ("  ab", 4)] {
            let err = validate_remote_passphrase(Some(passphrase))
                .expect_err(passphrase)
                .to_string();
            assert!(
                err.contains(&format!("at least 8 characters, got {chars}")),
                "{passphrase:?}: {err}"
            );
        }

        for passphrase in [None, Some(""), Some("   "), Some("        ")] {
            let err = validate_remote_passphrase(passphrase)
                .expect_err("blank passphrase")
                .to_string();
            assert!(
                err.contains("[serve] remote") && err.contains("non-empty"),
                "{passphrase:?}: {err}"
            );
        }

        for passphrase in ["abcdefgh", "ääääääää", "  ab    "] {
            validate_remote_passphrase(Some(passphrase)).expect(passphrase);
        }
    }

    #[test]
    fn validate_none_with_remote_rejected() {
        let err = validate_auth_combination(AuthMode::None, false, true, false, true, "127.0.0.1")
            .unwrap_err();
        assert!(err.to_string().contains("in remote mode"));
    }

    #[test]
    fn validate_token_with_remote_ok() {
        // --remote requires token + passphrase; the passphrase requirement
        // is enforced separately. Token + remote alone is the existing
        // valid combination and must keep passing.
        assert!(
            validate_auth_combination(AuthMode::Token, true, true, false, true, "127.0.0.1")
                .is_ok()
        );
    }

    #[test]
    fn auth_mode_cli_str_matches_clap() {
        // Drift guard: `as_cli_str()` and clap's `value(rename_all =
        // "lowercase")` derive must agree. If someone renames a variant
        // or changes the rename_all rule without updating the match,
        // this round-trip fails. Catches the silent split where
        // `--auth=passphrase` parses but the daemon respawn emits
        // `--auth Passphrase`.
        for variant in <AuthMode as ValueEnum>::value_variants() {
            let cli_str = variant.as_cli_str();
            let parsed = AuthMode::from_str(cli_str, true).unwrap_or_else(|_| {
                panic!("clap rejects as_cli_str() output {:?}", cli_str);
            });
            assert_eq!(parsed, *variant);
            let pv = variant
                .to_possible_value()
                .expect("non-skipped variant has a PossibleValue");
            assert_eq!(pv.get_name(), cli_str);
        }
    }

    #[test]
    fn auth_mode_serde_matches_cli_str() {
        // serve.launch persists the auth mode as JSON; the serde
        // representation must match clap's `--auth=<mode>` spelling so a
        // restart replays the same flag. Guards the serde `rename_all`
        // against drift from `as_cli_str()`.
        for variant in <AuthMode as ValueEnum>::value_variants() {
            let json = serde_json::to_string(variant).expect("serialize AuthMode");
            assert_eq!(json, format!("\"{}\"", variant.as_cli_str()));
            let back: AuthMode = serde_json::from_str(&json).expect("deserialize AuthMode");
            assert_eq!(back, *variant);
        }
    }

    #[test]
    fn passphrase_stdin_reader_trims_line_ending_and_rejects_empty() {
        for (input, expected) in [
            ("secret\n", Some("secret")),
            ("secret\r\n", Some("secret")),
            ("secret", Some("secret")),
            ("pw\r\r\n", None),
            ("pw\r", None),
            ("a\0b\n", None),
            ("a b \nignored\n", Some("a b ")),
            ("", None),
            ("\n", None),
            ("  \r\n", None),
        ] {
            let got = read_passphrase_line(input.as_bytes()).ok();
            assert_eq!(got.as_deref(), expected, "input={input:?}");
        }
    }

    #[test]
    fn cli_secrets_warn_only_for_argv_and_stdin_sets_passphrase() {
        use clap::Parser;
        for (extra, stdin, warned, expected) in [
            (&["--passphrase", "pw"][..], "ignored\n", true, Some("pw")),
            (&["--passphrase-stdin"], "secret\n", false, Some("secret")),
            (&[], "ignored\n", false, None),
        ] {
            let mut argv = vec!["aoe", "serve"];
            argv.extend(extra);
            let crate::cli::Cli {
                command: Some(crate::cli::Commands::Serve(mut args)),
                ..
            } = crate::cli::Cli::try_parse_from(argv).unwrap()
            else {
                panic!("not serve");
            };
            assert_eq!(
                args.take_cli_secrets_from(stdin.as_bytes()).unwrap(),
                warned,
                "{extra:?}"
            );
            assert!(!args.passphrase_stdin, "{extra:?}");
            assert_eq!(args.passphrase.as_deref(), expected, "{extra:?}");
        }
    }

    #[test]
    fn serve_opens_the_browser_unless_no_open() {
        use clap::Parser;
        for (extra, want) in [
            (&[][..], true),
            (&["--no-open"], false),
            (&["--daemon"], false),
        ] {
            let mut argv = vec!["aoe", "serve"];
            argv.extend(extra);
            let Some(crate::cli::Commands::Serve(args)) =
                crate::cli::Cli::try_parse_from(argv).unwrap().command
            else {
                panic!("not serve");
            };
            assert_eq!(args.opens_browser(), want, "{extra:?}");
        }
    }

    #[test]
    fn passphrase_stdin_flag_parses_and_conflicts_with_passphrase() {
        use clap::Parser;
        let parse = |extra: &[&str]| {
            let mut argv = vec!["aoe", "serve"];
            argv.extend(extra);
            crate::cli::Cli::try_parse_from(argv)
        };
        assert!(parse(&["--passphrase-stdin"]).is_ok());
        for extra in [
            &["--passphrase-stdin", "--passphrase", "pw"][..],
            &["--passphrase-stdin", "--core-only"],
            &["--passphrase-stdin", "--status"],
            &["--passphrase-stdin", "--restart"],
            &["--passphrase-stdin", "--rollback"],
        ] {
            assert!(parse(extra).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn launch_passphrase_precedence_is_explicit() {
        let cases = [
            (
                Some("rotated"),
                Some(Some("recorded")),
                Some("env"),
                Some("rotated"),
            ),
            (None, Some(Some("recorded")), Some("env"), Some("recorded")),
            // A predecessor that ran without a gate must not inherit one from
            // the restarting process.
            (None, Some(None), Some("env"), None),
            // Fresh starts and core promotion still honor the environment.
            (None, None, Some("env"), Some("env")),
            (None, None, None, None),
        ];
        for (requested, recorded, environment, expected) in cases {
            let resolved =
                resolve_launch_passphrase(requested.map(str::to_string), recorded, || {
                    environment.map(str::to_string)
                });
            assert_eq!(
                resolved.as_deref(),
                expected,
                "requested={requested:?} recorded={recorded:?} environment={environment:?}"
            );
        }
    }

    fn sample_launch() -> ServeLaunch {
        ServeLaunch {
            schema: SERVE_LAUNCH_SCHEMA,
            pid: 4242,
            instance_id: Some("instance-1".to_string()),
            profile: "work".to_string(),
            core_only: false,
            host: "0.0.0.0".to_string(),
            port: 9090,
            auth_mode: AuthMode::Passphrase,
            has_passphrase: true,
            behind_proxy: true,
            allow_plaintext_remote: true,
            read_only: true,
            cityhall: true,
            remote: false,
            tunnel_name: Some("named".to_string()),
            tunnel_url: Some("aoe.example.com".to_string()),
            no_tailscale: true,
            tailnet: false,
            funnel_port: None,
            allowed_host: vec!["aoe.example.com".to_string()],
            allowed_origin: vec!["https://aoe.example.com:8443".to_string()],
            birth: None,
            additional_fields: serde_json::Map::new(),
        }
    }

    /// Like the TCP port, a Funnel port is read from `[serve]` alone, so a bad unrelated
    /// section doesn't block `aoe serve`.
    #[test]
    #[serial_test::serial]
    fn a_funnel_port_resolves_from_serve_alone() {
        use clap::Parser;
        let _home = crate::session::test_support::isolate_app_dir();
        let path = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "[updates]\nupdate_check_mode = 5\n\n[serve]\nfunnel_port = \"8443\"\n",
        )
        .unwrap();
        assert!(crate::session::config::Config::load().is_err());
        let Some(crate::cli::Commands::Serve(mut args)) =
            crate::cli::Cli::try_parse_from(["aoe", "serve", "--remote"])
                .unwrap()
                .command
        else {
            unreachable!()
        };
        args.resolve_funnel_port().unwrap();
        assert_eq!(
            args.funnel_port,
            Some(crate::session::config::FunnelPort::Port8443)
        );
    }

    #[test]
    fn funnel_port_comes_from_the_flag_then_the_setting_and_only_where_funnel_runs() {
        use crate::session::config::FunnelPort::{self, Port10000, Port8443};
        use clap::Parser;
        let parse = |argv: &[&str]| {
            crate::cli::Cli::try_parse_from(argv).map(|cli| match cli.command {
                Some(crate::cli::Commands::Serve(args)) => args,
                _ => unreachable!(),
            })
        };
        for argv in [
            &["aoe", "serve", "--funnel-port", "8443"][..],
            &[
                "aoe",
                "serve",
                "--remote",
                "--no-tailscale",
                "--funnel-port",
                "8443",
            ],
            &[
                "aoe",
                "serve",
                "--remote",
                "--tunnel-name",
                "t",
                "--tunnel-url",
                "a.example.com",
                "--funnel-port",
                "8443",
            ],
            &["aoe", "serve", "--remote", "--funnel-port", "8080"],
            &["aoe", "serve", "--status", "--funnel-port", "8443"],
            &["aoe", "serve", "--restart", "--funnel-port", "8443"],
        ] {
            assert!(parse(argv).is_err(), "{argv:?}");
        }
        let setting = || -> Result<FunnelPort> { Ok(Port10000) };
        let unread = || -> Result<FunnelPort> { bail!("the setting isn't read") };
        // (argv, resolved Funnel port)
        for (argv, want) in [
            (&["aoe", "serve", "--remote"][..], Some(Port10000)),
            (
                &["aoe", "serve", "--remote", "--funnel-port", "8443"],
                Some(Port8443),
            ),
            (&["aoe", "serve", "--remote", "--no-tailscale"], None),
            (&["aoe", "serve"], None),
        ] {
            let mut args = parse(argv).unwrap();
            args.fill_funnel_port(setting).unwrap();
            assert_eq!(args.funnel_port, want, "{argv:?}");
        }
        let mut explicit = parse(&["aoe", "serve", "--remote", "--funnel-port", "8443"]).unwrap();
        explicit.fill_funnel_port(unread).unwrap();

        // A TUI restart keeps the recorded port while it stays on Funnel.
        let mut recorded = sample_launch();
        (recorded.remote, recorded.no_tailscale) = (true, false);
        (recorded.tunnel_name, recorded.tunnel_url) = (None, None);
        recorded.funnel_port = Some(Port8443);
        for (tui, want) in [
            (
                &[
                    "aoe",
                    "serve",
                    "--daemon",
                    "--remote",
                    "--host",
                    "127.0.0.1",
                ][..],
                Some(Port8443),
            ),
            (
                &[
                    "aoe",
                    "serve",
                    "--daemon",
                    "--remote",
                    "--host",
                    "127.0.0.1",
                    "--no-tailscale",
                ],
                None,
            ),
            (&["aoe", "serve", "--daemon", "--host", "0.0.0.0"], None),
        ] {
            let mut args = recorded.overlay_tui_args(parse(tui).unwrap());
            args.fill_funnel_port(unread).unwrap();
            assert_eq!(args.funnel_port, want, "{tui:?}");
        }
        assert_eq!(recorded.to_serve_args(None).funnel_port, Some(Port8443));

        // `serve.launch` records it as a string; a record from before the flag reads as None.
        let written = serde_json::to_value(&recorded).unwrap();
        assert_eq!(written["funnel_port"], "8443");
        let old = serde_json::to_value(sample_launch()).unwrap();
        assert!(old.get("funnel_port").is_none(), "{old}");
        let read: ServeLaunch = serde_json::from_value(old).unwrap();
        assert_eq!(read.funnel_port, None);
    }

    #[test]
    fn tailnet_conflicts_with_other_exposure_and_is_replayed_by_every_launch_path() {
        use clap::Parser;
        for other in [
            &["--remote"][..],
            &["--behind-proxy"],
            &["--no-tailscale"],
            &["--tunnel-name", "t"],
            &["--funnel-port", "8443"],
            &["--status"],
            &["--restart"],
            &["--rollback"],
            &["--core-only"],
        ] {
            let mut argv = vec!["aoe", "serve", "--tailnet"];
            argv.extend(other);
            assert!(crate::cli::Cli::try_parse_from(&argv).is_err(), "{argv:?}");
        }
        // Reduced auth is accepted, as with --behind-proxy.
        for auth in [&["--auth=passphrase"][..], &["--auth=none"], &["--no-auth"]] {
            let mut argv = vec!["aoe", "serve", "--tailnet"];
            argv.extend(auth);
            assert!(crate::cli::Cli::try_parse_from(&argv).is_ok(), "{argv:?}");
        }
        let parsed = crate::cli::Cli::try_parse_from(["aoe", "serve", "--tailnet"]).unwrap();
        let Some(crate::cli::Commands::Serve(args)) = parsed.command else {
            unreachable!();
        };
        assert!(args.tailnet);
        assert!(daemon_child_args(&args, "").contains(&"--tailnet".to_owned()));

        let mut recorded = sample_launch();
        recorded.tailnet = true;
        let written = serde_json::to_value(&recorded).unwrap();
        let read: ServeLaunch = serde_json::from_value(written).unwrap();
        assert!(read.to_serve_args(None).tailnet);
        let mut old = serde_json::to_value(sample_launch()).unwrap();
        old.as_object_mut().unwrap().remove("tailnet");
        assert!(!serde_json::from_value::<ServeLaunch>(old).unwrap().tailnet);
    }

    #[test]
    fn the_daemon_child_and_a_restart_carry_the_funnel_port() {
        use crate::session::config::{FunnelPort::*, ServeConfig};
        use clap::Parser;
        let parse = |argv: &[&str]| match crate::cli::Cli::try_parse_from(argv).unwrap().command {
            Some(crate::cli::Commands::Serve(args)) => args,
            _ => unreachable!(),
        };
        // The child's argv parses back to the same Funnel port, and names none without one.
        for (argv, want) in [
            (
                &["aoe", "serve", "--remote", "--funnel-port", "8443"][..],
                Some(Port8443),
            ),
            (&["aoe", "serve", "--remote", "--no-tailscale"], None),
        ] {
            let child = daemon_child_args(&parse(argv), "");
            let replayed = parse(
                &[
                    &["aoe"][..],
                    &child.iter().map(String::as_str).collect::<Vec<_>>(),
                ]
                .concat(),
            );
            assert_eq!(replayed.funnel_port, want, "{child:?}");
            assert_eq!(
                child.iter().any(|a| a == "--funnel-port"),
                want.is_some(),
                "{child:?}"
            );
        }

        // A restart keeps a recorded port over a changed setting, as `[serve] port` does, and
        // fills one only when the record has none.
        let setting = || -> Result<ServeConfig> {
            Ok(ServeConfig {
                port: 9000,
                funnel_port: Port10000,
                ..ServeConfig::default()
            })
        };
        let mut funnel = sample_launch();
        (funnel.remote, funnel.no_tailscale) = (true, false);
        (funnel.tunnel_name, funnel.tunnel_url) = (None, None);
        funnel.funnel_port = Some(Port8443);
        let cloudflare = ServeLaunch {
            no_tailscale: true,
            funnel_port: None,
            ..funnel.clone()
        };
        let tui_funnel = &[
            "aoe",
            "serve",
            "--daemon",
            "--remote",
            "--host",
            "127.0.0.1",
        ][..];
        let tui_cloudflare = &[tui_funnel, &["--no-tailscale"]].concat();
        // (record, TUI request, Funnel port, TCP port)
        for (record, request, want, port) in [
            (&funnel, Some(tui_funnel), Some(Port8443), 9090),
            (&funnel, None, Some(Port8443), 9090),
            (&cloudflare, Some(tui_funnel), Some(Port10000), 9090),
            (&funnel, Some(&tui_cloudflare[..]), None, 9090),
        ] {
            let args = replay_args(record, request.map(parse), Some("pw"), |args| {
                args.fill_port(None, || Ok(setting()?.port))?;
                args.fill_funnel_port(|| Ok(setting()?.funnel_port))
            })
            .unwrap();
            assert_eq!(args.funnel_port, want, "{request:?}");
            assert_eq!(args.port, Some(port), "{request:?}");
        }

        // A record from before `funnel_port` ran on 443. A restart takes the changed setting, but
        // a rollback of the same record restores 443; explicit ports and Cloudflare are kept.
        let mut written = serde_json::to_value(&funnel).unwrap();
        written.as_object_mut().unwrap().remove("funnel_port");
        let legacy: ServeLaunch = serde_json::from_value(written).unwrap();
        let successor = replay_args(&legacy, None, Some("pw"), |args| {
            args.fill_port(None, || Ok(setting()?.port))?;
            args.fill_funnel_port(|| Ok(setting()?.funnel_port))
        })
        .unwrap();
        assert_eq!(successor.funnel_port, Some(Port10000));
        // (record, rollback's Funnel port)
        for (record, want) in [
            (&legacy, Some(Port443)),
            (&funnel, Some(Port8443)),
            (&cloudflare, None),
        ] {
            let args = rollback_args(record, None).unwrap();
            assert_eq!(args.funnel_port, want, "{record:?}");
            let child = daemon_child_args(&args, "");
            let want = want.map(|port| port.number().to_string());
            let recorded = child
                .iter()
                .position(|arg| arg == "--funnel-port")
                .map(|at| child[at + 1].clone());
            assert_eq!(recorded, want, "{child:?}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_dashboard_reconnect_retains_only_the_receipt_owner() {
        use std::os::unix::process::CommandExt;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    let _ = self.0.kill();
                }
                let _ = self.0.wait();
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("work").unwrap();
        let fixture = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &fixture.path().join("serve"),
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let spawn = |instance: &str| {
            ChildGuard(
                std::process::Command::new("cat")
                    .arg0("aoe")
                    .arg("serve")
                    .env(SERVE_INSTANCE_ENV, instance)
                    .current_dir(fixture.path())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        };
        let publish = |child: &mut ChildGuard, instance: &str| {
            let mut launch = sample_launch();
            launch.pid = child.0.id();
            launch.birth = crate::process::process_birth_identity(launch.pid).unwrap();
            launch.instance_id = Some(instance.to_owned());
            write_serve_launch(&launch).unwrap();
            std::fs::write(
                crate::session::get_app_dir().unwrap().join("serve.pid"),
                child.0.id().to_string(),
            )
            .unwrap();
            let target = wait_for_test_daemon(&mut child.0);
            (launch, target)
        };
        let mut original = spawn("receipt-owner");
        let (receipt, original_target) = publish(&mut original, "receipt-owner");
        let socket = crate::daemon::host_transport::local_socket_path().unwrap();
        assert!(socket.starts_with(
            crate::session::get_app_dir()
                .unwrap()
                .canonicalize()
                .unwrap()
        ));
        assert!(
            !socket.exists(),
            "Reconnect must hit the isolated missing socket"
        );
        let failure = match connect_owned_dashboard("work", None, receipt).await {
            Err(failure) => failure,
            Ok(_) => panic!("A missing runtime socket cannot establish a Client"),
        };
        let owned_target = failure
            .target
            .expect("Client reconnect failure must retain the verified launch owner");
        assert_eq!(owned_target, original_target);

        original.0.kill().unwrap();
        original.0.wait().unwrap();
        let mut successor = spawn("unrelated-successor");
        let (_, successor_target) = publish(&mut successor, "unrelated-successor");
        assert_ne!(owned_target, successor_target);
        let cancel = tokio_util::sync::CancellationToken::new();
        assert!(TuiControlLease::prepare(owned_target, &cancel)
            .await
            .is_err());
        let mut stale_receipt = sample_launch();
        stale_receipt.pid = original.0.id();
        stale_receipt.instance_id = Some("receipt-owner".to_owned());
        let rejected = match connect_owned_dashboard("work", None, stale_receipt).await {
            Err(failure) => failure,
            Ok(_) => panic!("An unrelated Daemon cannot satisfy the launch receipt"),
        };
        assert!(
            rejected.target.is_none(),
            "A receipt mismatch cannot grant authority over the successor"
        );
        assert!(successor.0.try_wait().unwrap().is_none());
        assert_eq!(tui_control_target().unwrap(), successor_target);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn lease_funnel_port_never_falls_back_to_an_unrelated_port() {
        use std::os::unix::process::CommandExt;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("work").unwrap();
        let config = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[serve]\nfunnel_port = \"8443\"\n").unwrap();
        let fixture = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &fixture.path().join("serve"),
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let cases: [(
            &str,
            bool,
            Option<crate::session::config::FunnelPort>,
            Option<&str>,
        ); 4] = [
            // (case, remote funnel launch, recorded port, expected port or refusal)
            (
                "recorded",
                true,
                Some(crate::session::config::FunnelPort::Port10000),
                Some("10000"),
            ),
            ("legacy", true, None, Some("443")),
            ("no funnel", false, None, None),
            (
                "recorded no funnel",
                false,
                Some(crate::session::config::FunnelPort::Port10000),
                None,
            ),
        ];
        for (case, remote, recorded, want) in cases {
            let mut child = ChildGuard(
                std::process::Command::new("cat")
                    .arg0("aoe")
                    .arg("serve")
                    .env(SERVE_INSTANCE_ENV, "lease-owner")
                    .current_dir(fixture.path())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let mut launch = sample_launch();
            launch.pid = child.0.id();
            launch.birth = crate::process::process_birth_identity(launch.pid).unwrap();
            launch.instance_id = Some("lease-owner".to_owned());
            launch.remote = remote;
            launch.tunnel_name = None;
            launch.tunnel_url = None;
            launch.no_tailscale = false;
            launch.funnel_port = recorded;
            write_serve_launch(&launch).unwrap();
            std::fs::write(
                crate::session::get_app_dir().unwrap().join("serve.pid"),
                child.0.id().to_string(),
            )
            .unwrap();
            let target = wait_for_test_daemon(&mut child.0);
            let lease = TuiControlLease::prepare(target, &cancel).await.unwrap();
            let port = lease.funnel_port().map(|port| port.number().to_string());
            match want {
                Some(want) => assert_eq!(port.unwrap(), want, "{case}"),
                None => assert!(port.is_err(), "{case}: {port:?}"),
            }
            // The Daemon exiting after the record was read must fail, not retarget.
            drop(lease);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn lease_funnel_port_without_daemon_refuses_a_broken_config() {
        let _home = crate::session::test_support::isolate_app_dir();
        let config = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        // (config.toml content, wanted port or None for an error); None content = absent file
        for (content, want) in [
            (None, Some("443")),
            (Some("[serve]\nfunnel_port = \"8443\"\n"), Some("8443")),
            (Some("[serve\nfunnel_port = "), None),
        ] {
            match content {
                Some(content) => std::fs::write(&config, content).unwrap(),
                None => drop(std::fs::remove_file(&config)),
            }
            let lease = TuiControlLease::prepare(tui_control_target().unwrap(), &cancel)
                .await
                .unwrap();
            let port = lease.funnel_port().map(|port| port.number().to_string());
            match want {
                Some(want) => assert_eq!(port.unwrap(), want, "{content:?}"),
                None => assert!(port.is_err(), "{content:?}: {port:?}"),
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn lease_funnel_port_fails_when_the_daemon_exits_before_resolution() {
        use std::os::unix::process::CommandExt;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    let _ = self.0.kill();
                }
                let _ = self.0.wait();
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::get_profile_dir("work").unwrap();
        let config = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "[serve]\nfunnel_port = \"8443\"\n").unwrap();
        let fixture = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &fixture.path().join("serve"),
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let mut child = ChildGuard(
            std::process::Command::new("cat")
                .arg0("aoe")
                .arg("serve")
                .env(SERVE_INSTANCE_ENV, "lease-owner")
                .current_dir(fixture.path())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut launch = sample_launch();
        launch.pid = child.0.id();
        launch.birth = crate::process::process_birth_identity(launch.pid).unwrap();
        launch.instance_id = Some("lease-owner".to_owned());
        launch.remote = true;
        launch.tunnel_name = None;
        launch.no_tailscale = false;
        launch.funnel_port = Some(crate::session::config::FunnelPort::Port10000);
        write_serve_launch(&launch).unwrap();
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("serve.pid"),
            child.0.id().to_string(),
        )
        .unwrap();
        let target = wait_for_test_daemon(&mut child.0);
        let cancel = tokio_util::sync::CancellationToken::new();
        let lease = TuiControlLease::prepare(target, &cancel).await.unwrap();
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        let port = lease.funnel_port();
        assert!(
            port.is_err(),
            "an exited Daemon must not retarget: {port:?}"
        );
    }
    #[test]
    fn tui_restart_overlay_keeps_recorded_policy() {
        use clap::Parser;
        let tui_args = |argv: &[&str]| {
            let parsed = crate::cli::Cli::try_parse_from(argv).unwrap();
            let Some(crate::cli::Commands::Serve(args)) = parsed.command else {
                unreachable!();
            };
            args
        };
        let mut recorded = sample_launch();
        recorded.auth_mode = AuthMode::Token;
        let local = recorded.overlay_tui_args(tui_args(&[
            "aoe", "serve", "--daemon", "--port", "8080", "--host", "0.0.0.0",
        ]));
        let tunnel = recorded.overlay_tui_args(tui_args(&[
            "aoe",
            "serve",
            "--daemon",
            "--port",
            "8080",
            "--remote",
            "--host",
            "127.0.0.1",
            "--no-tailscale",
        ]));
        for args in [&local, &tunnel] {
            assert!(args.read_only && args.behind_proxy && args.cityhall);
            assert!(args.dangerously_allow_plaintext_remote);
            assert_eq!(args.allowed_host, recorded.allowed_host);
            assert_eq!(args.allowed_origin, recorded.allowed_origin);
            assert_eq!(args.auth, Some(AuthMode::Token));
            assert_eq!(args.port, Some(8080));
        }
        assert!(!local.remote && local.host == "0.0.0.0");
        assert!(tunnel.remote && tunnel.host == "127.0.0.1");
        let portless = recorded.overlay_tui_args(tui_args(&["aoe", "serve", "--daemon"]));
        assert_eq!(portless.port, Some(recorded.port));

        let mut tailnet = sample_launch();
        tailnet.tailnet = true;
        tailnet.remote = false;
        let request = |argv: &[&str]| tailnet.overlay_tui_args(tui_args(argv));
        let kept = request(&[
            "aoe",
            "serve",
            "--daemon",
            "--remote",
            "--host",
            "127.0.0.1",
        ]);
        assert!(kept.tailnet && !kept.remote);
        // Choosing Cloudflare replaces the recorded tailnet; clap rejects both together.
        let cloudflare = request(&[
            "aoe",
            "serve",
            "--daemon",
            "--remote",
            "--host",
            "127.0.0.1",
            "--no-tailscale",
        ]);
        assert!(!cloudflare.tailnet && cloudflare.remote && cloudflare.no_tailscale);
        let child = daemon_child_args(&cloudflare, "");
        let argv = [
            &["aoe"][..],
            &child.iter().map(String::as_str).collect::<Vec<_>>(),
        ]
        .concat();
        assert!(tui_args(&argv).remote, "{child:?}");
        let local = request(&["aoe", "serve", "--daemon", "--host", "0.0.0.0"]);
        assert!(!local.tailnet && !local.remote);
        // clap requires `--remote` for the tunnel flags, so a Local restart must not replay them.
        assert_eq!((&local.tunnel_name, &local.tunnel_url), (&None, &None));
        assert_eq!(tunnel.tunnel_name, recorded.tunnel_name);
        assert_eq!(tunnel.tunnel_url, recorded.tunnel_url);

        let mut core = sample_launch();
        core.core_only = true;
        let dashboard = core.overlay_tui_args(tui_args(&[
            "aoe", "serve", "--daemon", "--port", "8080", "--host", "0.0.0.0",
        ]));
        assert!(!dashboard.core_only);
        assert_eq!((dashboard.port, dashboard.auth), (Some(8080), None));
    }

    #[test]
    fn replay_into_dashboard_resolves_a_missing_port() {
        use clap::Parser;
        let parse = |argv: &[&str]| {
            let parsed = crate::cli::Cli::try_parse_from(argv).unwrap();
            let Some(crate::cli::Commands::Serve(args)) = parsed.command else {
                unreachable!();
            };
            args
        };
        let mut core = sample_launch();
        core.core_only = true;
        let env = |value: &str| Some(std::ffi::OsString::from(value));
        let replay = |argv: &[&str], env: Option<std::ffi::OsString>, configured: u16| {
            replay_args(&core, Some(parse(argv)), None, |args| {
                args.fill_port(env, || Ok(configured))
            })
            .unwrap()
        };

        let cases: [(&[&str], _, u16, Option<u16>); 4] = [
            (&["aoe", "serve", "--daemon"], env("9100"), 9000, Some(9100)),
            (&["aoe", "serve", "--daemon"], None, 9000, Some(9000)),
            (
                &["aoe", "serve", "--daemon", "--port", "8095"],
                env("9100"),
                9000,
                Some(8095),
            ),
            (
                &["aoe", "serve", "--daemon", "--core-only"],
                env("9100"),
                9000,
                None,
            ),
        ];
        for (argv, env, configured, expected) in cases {
            assert_eq!(replay(argv, env, configured).port, expected, "{argv:?}");
        }
    }

    #[test]
    fn rollback_policy_is_private_and_consumed_only_after_readiness() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let launch = launch_file("serve.rollback.launch")?;
        let secret = launch_file("serve.rollback.passphrase")?;
        launch.replace(br#"{"schema":1}"#)?;
        secret.replace(br#"{"passphrase":"secret"}"#)?;
        assert_eq!(
            std::fs::metadata(crate::session::get_app_dir()?.join("serve.rollback.passphrase"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let readiness = complete_rollback_after(Err(anyhow::anyhow!("not ready"))).unwrap_err();
        assert!(readiness.to_string().contains("not ready"));
        assert!(
            launch.read()?.is_some(),
            "failed readiness retains rollback launch"
        );
        assert!(
            secret.read()?.is_some(),
            "failed readiness retains credentials"
        );

        complete_rollback_after(Ok(()))?;
        assert!(launch.read()?.is_none());
        assert!(secret.read()?.is_none());
        assert!(complete_rollback_after(Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn a_stopped_restart_names_rollback_only_while_the_retained_pair_is_usable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let transaction = crate::daemon::lifecycle::Transaction::try_acquire()?;
        let report = |core_only| {
            format!(
                "{:#}",
                report_if_stopped(anyhow::anyhow!("not ready"), core_only)
            )
        };
        let expected = |command: &str| {
            format!(
                "The restart failed and AoE is stopped. Start it again with `{command}`: not ready"
            )
        };

        retain_rollback_launch(&transaction, &sample_launch(), Some("secret"))?;
        assert_eq!(report(false), expected("aoe serve --rollback"));
        assert_eq!(report(true), expected("aoe serve --rollback"));

        launch_file("serve.rollback.passphrase")?.remove()?;
        assert_eq!(report(false), expected("aoe serve"), "credentials are gone");

        retain_rollback_launch(&transaction, &sample_launch(), Some("secret"))?;
        complete_rollback_after(Ok(()))?;
        assert_eq!(
            report(false),
            expected("aoe serve"),
            "the pair was consumed"
        );
        assert_eq!(report(true), expected("aoe serve --core-only"));
        Ok(())
    }

    /// `command_is_aoe_serve` hand-parses the top-level globals to find the
    /// subcommand position in a raw command line. A global added to `Cli`
    /// without being taught there stops a real daemon's command line from
    /// parsing, which classifies it `Foreign` and deletes its lifecycle state,
    /// so derive the set from clap and fail here instead.
    #[test]
    fn parser_knows_every_top_level_global() {
        use clap::CommandFactory;
        let mut globals: Vec<(String, Option<char>)> = crate::cli::definition::Cli::command()
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .map(|arg| {
                (
                    arg.get_long().unwrap_or_default().to_string(),
                    arg.get_short(),
                )
            })
            .collect();
        globals.sort();
        assert_eq!(
            globals,
            vec![
                ("daemon-url".to_string(), None),
                ("no-autostart".to_string(), None),
                ("profile".to_string(), Some('p')),
            ],
            "a top-level global changed; teach command_is_aoe_serve about it before \
             updating this list, or an `aoe serve` command line carrying the new \
             option will be classified as a foreign process",
        );
    }

    #[test]
    fn space_joined_ps_output_is_unverifiable_not_foreign() {
        let cases = [
            // `ps` cannot round-trip these back into argv, so the strict parse
            // fails; they must not reach the state-destroying Foreign branch.
            (&b"/Users/me/My Apps/aoe serve --daemon-child"[..], true),
            (
                &b"/usr/local/bin/aoe -p my profile serve --daemon-child"[..],
                true,
            ),
            // Clipped before `serve` (what `ps` did without `-ww`).
            (
                &b"/usr/local/bin/aoe --profile work --host 0.0.0.0 --port"[..],
                true,
            ),
            (&b"/opt/homebrew/bin/agent-of-empires serve"[..], true),
            // An unrelated process that merely mentions aoe is still foreign.
            (&b"/usr/bin/vim src/aoe.rs"[..], false),
            (&b"/usr/bin/python3 manage.py runserver"[..], false),
        ];
        for (command, expected) in cases {
            assert_eq!(
                command_mentions_aoe_executable(command),
                expected,
                "{}",
                String::from_utf8_lossy(command)
            );
        }
    }

    #[test]
    fn unreadable_argv_is_unverifiable_only_for_aoe_like_ps_lines() {
        let cases: &[(&[u8], bool)] = &[
            (
                b"/Users/me/My Apps/aoe-darwin-arm64 serve --daemon-child --port 1",
                true,
            ),
            (b"/usr/local/bin/aoe serve --daemon-child", true),
            (b"/x/aoe-darwin-arm64 serve --daemon-child", true),
            (b"/usr/bin/worker serve --daemon-children", false),
            (b"/usr/bin/worker serve --daemon-child-x --port 1", false),
            (b"/usr/bin/vim src/aoe.rs", false),
            (b"/usr/bin/python3 manage.py runserver", false),
        ];
        for (command, expected) in cases {
            assert_eq!(
                ps_line_may_be_aoe(command),
                *expected,
                "{}",
                String::from_utf8_lossy(command)
            );
        }
    }

    #[test]
    fn launch_contradiction_only_flags_recycled_pids() {
        // (recorded pid, recorded instance, instance is live, contradicts, authorizes)
        let cases = [
            // Recorded PID, live instance gone: the PID was recycled by another
            // aoe serve, so refuse to signal it.
            (4242, Some("instance-1"), false, true, false),
            (4242, Some("instance-1"), true, false, true),
            // A launch record for a different PID says nothing about this one, so
            // it is not a contradiction, but it authorizes nothing either.
            (99, Some("instance-1"), false, false, false),
            // No instance ID recorded (a record written before instance IDs
            // existed): the PID match is all the evidence there is, and it is
            // what pre-upgrade builds acted on.
            (4242, None, false, false, true),
        ];
        for (launch_pid, instance_id, live, contradicts, authorizes) in cases {
            let launch = ServeLaunch {
                pid: launch_pid,
                instance_id: instance_id.map(str::to_string),
                ..sample_launch()
            };
            let label = format!("pid {launch_pid} instance {instance_id:?} live {live}");
            assert_eq!(
                launch_contradicts(&launch, 4242, live),
                contradicts,
                "contradicts: {label}"
            );
            assert_eq!(
                launch_authorizes(&launch, 4242, live),
                authorizes,
                "authorizes: {label}"
            );
        }
    }

    #[test]
    fn behind_proxy_without_allowed_host_errors_at_startup() {
        let err = validate_behind_proxy_allowlist(true, false, &[])
            .expect_err("behind-proxy with no allowed host must be rejected");
        assert!(err.to_string().contains("--allowed-host"));
    }

    #[test]
    fn behind_proxy_with_allowed_host_ok() {
        validate_behind_proxy_allowlist(true, false, &["aoe.example.com".to_string()])
            .expect("behind-proxy with an allowed host starts");
    }

    #[test]
    fn behind_proxy_remote_is_exempt_from_allowed_host() {
        validate_behind_proxy_allowlist(true, true, &[])
            .expect("remote auto-injects the tunnel host, so no flag is required");
    }

    #[test]
    fn schemeless_allowed_origin_errors_at_startup() {
        assert!(validate_allowed_origins(&["aoe.example.com:8443".to_string()]).is_err());
        assert!(validate_allowed_origins(&["".to_string()]).is_err());
    }

    #[test]
    fn hostless_allowed_origin_errors_at_startup() {
        assert!(validate_allowed_origins(&["https://".to_string()]).is_err());
        assert!(validate_allowed_origins(&["https:///".to_string()]).is_err());
        assert!(validate_allowed_origins(&["https://:8443".to_string()]).is_err());
    }

    #[test]
    fn malformed_allowed_origin_errors_at_startup() {
        assert!(validate_allowed_origins(&["https://aoe.example.com/app".to_string()]).is_err());
        assert!(validate_allowed_origins(&["https://aoe.example.com?x".to_string()]).is_err());
        assert!(validate_allowed_origins(&["https://user@aoe.example.com".to_string()]).is_err());
    }

    #[test]
    fn scheme_qualified_allowed_origin_ok() {
        validate_allowed_origins(&[
            "https://aoe.example.com:8443".to_string(),
            "http://localhost:3000".to_string(),
            "HTTPS://aoe.example.com".to_string(),
            "https://aoe.example.com/".to_string(),
            "https://[::1]".to_string(),
        ])
        .expect("full scheme://host[:port] origins (incl. IPv6, trailing slash) are accepted");
    }

    #[test]
    fn allowed_hosts_accept_bare_host_and_port() {
        validate_allowed_hosts(&[
            "aoe.example.com".to_string(),
            "aoe.example.com:8443".to_string(),
            "192.168.1.5".to_string(),
            "2001:db8::1".to_string(),
            "[::1]:8080".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ])
        .expect("a bare host or host:port (incl. IPv6 and loopback) is a valid --allowed-host");
    }

    #[test]
    fn allowed_hosts_reject_untrusted_ip_literals() {
        for host in [
            "0.0.0.0",
            "0.0.0.0:8080",
            "::",
            "[::]:8080",
            "169.254.169.254",
            "fe80::1",
            "[fe80::1]:8080",
            "::ffff:169.254.169.254",
            "224.0.0.1",
            "ff02::1",
        ] {
            assert!(
                validate_allowed_hosts(&[host.to_string()]).is_err(),
                "{host} must be rejected as an untrusted IP literal"
            );
        }
    }

    #[test]
    fn allowed_origins_reject_untrusted_ip_literals() {
        for origin in [
            "http://0.0.0.0:8080",
            "https://[::]",
            "http://169.254.169.254",
            "https://[fe80::1]:8443",
            "http://224.0.0.1",
        ] {
            assert!(
                validate_allowed_origins(&[origin.to_string()]).is_err(),
                "{origin} must be rejected as an untrusted IP-literal origin"
            );
        }
        validate_allowed_origins(&[
            "http://127.0.0.1:3000".to_string(),
            "https://[::1]".to_string(),
            "https://192.168.1.5:8443".to_string(),
        ])
        .expect("loopback and routable IP-literal origins stay valid");
    }

    #[test]
    fn allowed_hosts_reject_malformed_authorities() {
        // pasted URL / path / query / userinfo
        assert!(validate_allowed_hosts(&["https://aoe.example.com".to_string()]).is_err());
        assert!(validate_allowed_hosts(&["aoe.example.com/app".to_string()]).is_err());
        assert!(validate_allowed_hosts(&["aoe.example.com?x".to_string()]).is_err());
        assert!(validate_allowed_hosts(&["user@aoe.example.com".to_string()]).is_err());
        // port-only: satisfies --behind-proxy's non-empty check but normalizes
        // to nothing, silently allowlisting no host (the #2735 guard defeat).
        assert!(validate_allowed_hosts(&[":8080".to_string()]).is_err());
        assert!(validate_allowed_hosts(&[":".to_string()]).is_err());
    }

    #[test]
    fn allowed_hosts_reject_empty() {
        assert!(validate_allowed_hosts(&["   ".to_string()]).is_err());
    }

    /// Parses real argv and dispatches like `main`, pinning which `serve`
    /// shapes consume `--profile` (#148).
    mod serve_state_cleanup {
        use super::super::*;
        use serial_test::serial;

        fn publish(dir: &std::path::Path, pid: u32) {
            std::fs::write(dir.join("serve.pid"), pid.to_string()).unwrap();
            for name in SERVE_STATE_FILES {
                std::fs::write(dir.join(name), format!("{name} of {pid}")).unwrap();
            }
        }

        fn assert_published(dir: &std::path::Path, pid: u32) {
            assert_eq!(
                std::fs::read_to_string(dir.join("serve.pid")).unwrap(),
                pid.to_string()
            );
            for name in SERVE_STATE_FILES {
                assert_eq!(
                    std::fs::read_to_string(dir.join(name)).unwrap(),
                    format!("{name} of {pid}")
                );
            }
        }

        #[test]
        #[serial]
        fn status_probe_leaves_the_published_state_alone() {
            let _guard = crate::session::test_support::isolate_app_dir();
            let dir = crate::session::get_app_dir().unwrap();

            let mut exited = std::process::Command::new("true").spawn().unwrap();
            exited.wait().unwrap();
            let mut foreign = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();

            for (name, pid) in [("exited", exited.id()), ("foreign", foreign.id())] {
                publish(&dir, pid);
                assert_eq!(daemon_status(), DaemonStatus::Absent, "{name}");
                assert_published(&dir, pid);
            }

            let _ = foreign.kill();
            let _ = foreign.wait();
        }

        #[test]
        #[serial]
        fn unsignalable_pid_is_absent_only_when_its_command_is_foreign() {
            let _guard = crate::session::test_support::isolate_app_dir();
            let dir = crate::session::get_app_dir().unwrap();
            publish(&dir, 4242);

            for (identity, expected) in [
                (DaemonProcessIdentity::Foreign, DaemonStatus::Absent),
                (DaemonProcessIdentity::Verified, DaemonStatus::Unverified),
                (
                    DaemonProcessIdentity::Indeterminate,
                    DaemonStatus::Unverified,
                ),
            ] {
                let status =
                    daemon_status_with(|_| DaemonProbeDisposition::Indeterminate, |_| identity);
                assert_eq!(status, expected, "{identity:?}");
            }
        }

        #[test]
        #[serial]
        fn replacement_survives_a_probe_held_across_its_publication() {
            let _guard = crate::session::test_support::isolate_app_dir();
            let dir = crate::session::get_app_dir().unwrap();

            for (name, disposition) in [
                ("foreign", DaemonProbeDisposition::VerifyIdentity),
                ("exited", DaemonProbeDisposition::Stale),
            ] {
                publish(&dir, 4242);
                let (observed_tx, observed_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

                let status = std::thread::scope(|scope| {
                    let old_probe = scope.spawn(move || {
                        daemon_status_with(
                            |_| {
                                observed_tx.send(()).unwrap();
                                release_rx.recv().unwrap();
                                disposition
                            },
                            |_| DaemonProcessIdentity::Foreign,
                        )
                    });
                    observed_rx.recv().unwrap();
                    {
                        let _lock = lock_serve_state().unwrap();
                        publish(&dir, 4343);
                    }
                    release_tx.send(()).unwrap();
                    old_probe.join().unwrap()
                });

                assert_eq!(status, DaemonStatus::Absent, "{name}");
                assert!(!clear_serve_state(4242), "{name}: stale cleaner must skip");
                assert_published(&dir, 4343);
                assert_eq!(
                    read_serve_urls().first().map(|u| u.url.as_str()),
                    Some("serve.url of 4343"),
                    "{name}: discovery"
                );
            }
        }

        #[test]
        #[serial]
        fn state_publication_and_cleanup_run_under_the_server_lifetime_lock() {
            let _guard = crate::session::test_support::isolate_app_dir();
            let dir = crate::session::get_app_dir().unwrap();
            let lifetime = try_lock_serve().unwrap().expect("lifetime lock is free");

            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                {
                    let _lock = lock_serve_state().unwrap();
                    publish(&dir, 4242);
                }
                let cleared = clear_serve_state(4242);
                done_tx.send(cleared).unwrap();
            });
            let cleared = done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("state lock must not wait on the lifetime lock");
            assert!(cleared);
            worker.join().unwrap();
            drop(lifetime);
        }

        #[test]
        #[serial]
        fn stale_cleanup_is_silent_unless_announced() {
            let _guard = crate::session::test_support::isolate_app_dir();
            let dir = crate::session::get_app_dir().unwrap();

            publish(&dir, 4242);
            assert_eq!(stale_cleanup_notice(4242, false), None);
            assert!(!dir.join("serve.pid").exists());

            publish(&dir, 4242);
            assert_eq!(
                stale_cleanup_notice(4242, true),
                Some("Daemon was not running (stale PID file cleaned up)")
            );
            assert!(!dir.join("serve.pid").exists());
        }

        #[test]
        #[serial]
        fn cleanup_deletes_only_the_state_it_inspected() {
            let _guard = crate::session::test_support::isolate_app_dir();
            let dir = crate::session::get_app_dir().unwrap();

            publish(&dir, 4242);
            assert!(!clear_serve_state(4243));
            assert_published(&dir, 4242);

            assert!(clear_serve_state(4242));
            for name in [
                "serve.pid",
                "serve.url",
                "serve.mode",
                "serve.passphrase",
                "serve.launch",
            ] {
                assert!(!dir.join(name).exists(), "{name} should be removed");
            }
        }
    }
    mod dev_plugin_refusal {
        use super::super::validate_launch_args;
        use crate::cli::{Cli, Commands};
        use crate::session::{update_config, CapabilityGrant, PluginConfig};
        use clap::Parser;
        use serial_test::serial;

        fn serve_args(argv: &[&str]) -> super::super::ServeArgs {
            match Cli::try_parse_from(argv).expect("argv parses").command {
                Some(Commands::Serve(args)) => args,
                _ => panic!("expected a serve invocation"),
            }
        }

        fn install_dev_plugin(id: &str, enabled: bool) {
            let manifest =
                format!("id = \"{id}\"\nname = \"Dev\"\nversion = \"1.0.0\"\napi_version = 2\n");
            let dir = crate::plugin::plugins_dir().unwrap().join(id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("aoe-plugin.toml"), &manifest).unwrap();
            update_config(|config| {
                config.plugins.insert(
                    id.to_string(),
                    PluginConfig {
                        enabled,
                        source: Some("/src/dev".to_string()),
                        dev: true,
                        grant: Some(CapabilityGrant {
                            manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                                manifest.as_bytes(),
                            ),
                            capabilities: vec![],
                            env_policy: None,
                            granted_at: crate::time::Timestamp::now(),
                        }),
                        ..PluginConfig::default()
                    },
                );
            })
            .unwrap();
            crate::plugin::reload_registry();
        }

        #[tokio::test]
        #[serial]
        async fn remote_exposure_is_refused_only_while_a_dev_plugin_is_active() {
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _guard = crate::session::test_support::isolate_app_dir();
            std::fs::create_dir_all(
                crate::session::get_app_dir()
                    .unwrap()
                    .join("profiles/default"),
            )
            .unwrap();
            let remote =
                serve_args(&["aoe", "serve", "--remote", "--passphrase", "long-enough-pw"]);
            let short_remote = serve_args(&["aoe", "serve", "--remote", "--passphrase", "pw"]);
            let local = serve_args(&["aoe", "serve", "--passphrase", "pw"]);

            install_dev_plugin("acme.dev", true);
            let err = validate_launch_args("default", &remote)
                .await
                .expect_err("remote with an active dev plugin must be refused");
            assert!(
                err.to_string().contains("dev plugins are active: acme.dev"),
                "{err}"
            );
            let err = validate_launch_args("default", &short_remote)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("at least 8 characters"), "{err}");
            validate_launch_args("default", &local).await.unwrap();

            install_dev_plugin("acme.dev", false);
            if let Err(err) = validate_launch_args("default", &remote).await {
                assert!(!err.to_string().contains("dev plugins"), "{err}");
            }
        }
    }
    mod autostart_tunnel_settings {
        use super::super::{validate_launch_args, ServeArgs};
        use crate::cli::{Cli, Commands};
        use crate::session::config::{FunnelPort, ServeConfig, DEFAULT_SERVE_PORT};
        use clap::Parser;
        use serial_test::serial;

        fn serve_args(argv: &[&str]) -> ServeArgs {
            match Cli::try_parse_from(argv).expect("argv parses").command {
                Some(Commands::Serve(args)) => args,
                _ => panic!("expected a serve invocation"),
            }
        }

        fn remote_config() -> ServeConfig {
            ServeConfig {
                remote: true,
                ..ServeConfig::default()
            }
        }

        #[test]
        fn config_fills_tunnel_fields_only_while_remote_is_on() {
            let mut off = serve_args(&["aoe", "serve", "--daemon"]);
            off.fill_tunnel(ServeConfig {
                no_tailscale: true,
                tunnel_name: Some("aoe".into()),
                tunnel_url: Some("aoe.example.com".into()),
                ..ServeConfig::default()
            });
            assert!(!off.remote && !off.no_tailscale);
            assert!(off.tunnel_name.is_none() && off.tunnel_url.is_none());

            let mut named = serve_args(&["aoe", "serve", "--daemon"]);
            named.fill_tunnel(ServeConfig {
                tunnel_name: Some("aoe".into()),
                tunnel_url: Some("aoe.example.com".into()),
                ..remote_config()
            });
            assert!(named.remote && !named.no_tailscale);
            assert_eq!(named.tunnel_name.as_deref(), Some("aoe"));
            assert_eq!(named.tunnel_url.as_deref(), Some("aoe.example.com"));

            let mut blank = serve_args(&["aoe", "serve", "--daemon"]);
            blank.fill_tunnel(ServeConfig {
                no_tailscale: true,
                tunnel_name: Some("  ".into()),
                tunnel_url: Some(String::new()),
                ..remote_config()
            });
            assert!(blank.remote && blank.no_tailscale);
            assert!(blank.tunnel_name.is_none() && blank.tunnel_url.is_none());

            let mut padded = serve_args(&["aoe", "serve", "--daemon"]);
            padded.fill_tunnel(ServeConfig {
                tunnel_name: Some(" aoe ".into()),
                tunnel_url: Some(" aoe.example.com ".into()),
                ..remote_config()
            });
            assert_eq!(padded.tunnel_name.as_deref(), Some("aoe"));
            assert_eq!(padded.tunnel_url.as_deref(), Some("aoe.example.com"));
        }

        #[test]
        fn filled_tunnel_fields_drop_the_funnel_port() {
            // (config, keeps a Funnel port)
            for (config, funnel) in [
                (remote_config(), true),
                (
                    ServeConfig {
                        no_tailscale: true,
                        ..remote_config()
                    },
                    false,
                ),
                (
                    ServeConfig {
                        tunnel_name: Some("aoe".into()),
                        tunnel_url: Some("aoe.example.com".into()),
                        ..remote_config()
                    },
                    false,
                ),
            ] {
                let mut args = serve_args(&["aoe", "serve", "--daemon"]);
                args.fill_tunnel(config);
                args.fill_funnel_port(|| Ok(FunnelPort::Port8443)).unwrap();
                assert_eq!(args.funnel_port.is_some(), funnel);
            }
        }

        fn write_config(toml: &str) {
            std::fs::write(crate::session::config::config_path().unwrap(), toml).unwrap();
        }

        const CONFIG: &str = "[mcp]\nenabled = true\n[serve]\nremote = true\nno_tailscale = true\n";

        #[test]
        #[serial]
        fn only_a_fresh_web_autostart_reads_the_tunnel_settings() {
            let _guard = crate::session::test_support::isolate_app_dir();
            write_config(CONFIG);
            let _env = crate::session::test_support::EnvGuard::unset(&[
                "AOE_SERVE_PASSPHRASE",
                "AOE_SERVE_PORT",
            ]);
            let saved_port = 49152;
            let app_dir = crate::session::get_app_dir().unwrap();
            std::fs::write(app_dir.join("serve.last_port"), saved_port.to_string()).unwrap();

            let mut fresh = serve_args(&["aoe", "serve", "--daemon"]);
            fresh.resolve_launch(None).unwrap();
            assert!(!fresh.core_only && fresh.remote && fresh.no_tailscale);
            assert_eq!(fresh.port, Some(saved_port));

            for requested in [
                super::super::LaunchMode::Tcp,
                super::super::LaunchMode::CoreOnly,
            ] {
                let mut explicit = serve_args(&["aoe", "serve", "--daemon"]);
                explicit.resolve_launch(Some(requested)).unwrap();
                assert!(!explicit.remote && !explicit.no_tailscale);
                assert_eq!(explicit.resolved_port(), DEFAULT_SERVE_PORT);
            }

            write_config("[serve]\nremote = true\n");
            let mut core = serve_args(&["aoe", "serve", "--daemon"]);
            core.resolve_launch(None).unwrap();
            assert!(core.core_only && !core.remote);
        }

        #[tokio::test]
        #[serial]
        async fn config_filled_tunnel_settings_are_validated_like_flags() {
            let _guard = crate::session::test_support::isolate_app_dir();
            std::fs::create_dir_all(
                crate::session::get_app_dir()
                    .unwrap()
                    .join("profiles/default"),
            )
            .unwrap();
            let fill = |config: ServeConfig, passphrase: Option<&str>| {
                let mut args = serve_args(&["aoe", "serve", "--daemon"]);
                args.passphrase = passphrase.map(str::to_string);
                args.fill_tunnel(config);
                args
            };

            let url_only = fill(
                ServeConfig {
                    tunnel_url: Some("aoe.example.com".into()),
                    ..remote_config()
                },
                Some("pw"),
            );
            let err = validate_launch_args("default", &url_only)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("requires --tunnel-name"), "{err}");

            let name_only = fill(
                ServeConfig {
                    tunnel_name: Some("aoe".into()),
                    ..remote_config()
                },
                Some("pw"),
            );
            let err = validate_launch_args("default", &name_only)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("require --tunnel-url"), "{err}");

            let no_passphrase = fill(remote_config(), None);
            let err = validate_launch_args("default", &no_passphrase)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("[serve] remote"), "{err}");

            let short_passphrase = fill(remote_config(), Some("pw"));
            let err = validate_launch_args("default", &short_passphrase)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("at least 8 characters"), "{err}");
        }
    }
    mod profile_guard {
        use super::super::{run, run_control};
        use crate::cli::{Cli, Commands};
        use clap::Parser;
        use serial_test::serial;
        use std::path::PathBuf;

        fn dispatch_argv(argv: &[&str]) -> (String, super::super::ServeArgs) {
            let cli = Cli::try_parse_from(argv).expect("argv parses");
            let profile = cli.profile.unwrap_or_default();
            match cli.command {
                Some(Commands::Serve(args)) => (profile, args),
                _ => panic!("expected a serve invocation"),
            }
        }

        /// Isolated app dir with one profile, so the guard is armed.
        fn armed_profiles_dir() -> (crate::session::test_support::AppDirGuard, PathBuf) {
            let guard = crate::session::test_support::isolate_app_dir();
            let profiles = crate::session::get_app_dir().unwrap().join("profiles");
            std::fs::create_dir_all(profiles.join("real")).unwrap();
            (guard, profiles)
        }

        #[tokio::test]
        #[serial]
        async fn lifecycle_verbs_never_consult_the_profile() {
            let (_guard, profiles) = armed_profiles_dir();
            for verb in ["--stop", "--status", "--restart"] {
                let (_, args) = dispatch_argv(&["aoe", "serve", verb, "-p", "ghost-profile"]);
                if let Some(Err(e)) = run_control(&args).await {
                    let msg = e.to_string();
                    assert!(
                        !msg.contains("does not exist") && !msg.contains("aoe profile create"),
                        "`serve {verb}` must not check the profile, got: {msg}"
                    );
                }
                assert!(
                    !profiles.join("ghost-profile").exists(),
                    "`serve {verb}` must not mint profiles/ghost-profile"
                );
            }
        }

        #[tokio::test]
        #[serial]
        async fn fresh_start_refuses_unknown_profile_before_any_side_effect() {
            let (_guard, profiles) = armed_profiles_dir();
            // `--behind-proxy` without `--allowed-host` fails right after the
            // guard, so no port is ever bound.
            let (profile, args) =
                dispatch_argv(&["aoe", "serve", "--behind-proxy", "-p", "ghost-profile"]);
            let msg = run(&profile, args, None)
                .await
                .expect_err("unknown profile must refuse a fresh start")
                .to_string();
            assert!(
                msg.contains("Profile 'ghost-profile' does not exist")
                    && msg.contains("aoe profile create ghost-profile"),
                "expected the unknown-profile error first, got: {msg}"
            );
            assert!(!profiles.join("ghost-profile").exists());
            assert!(
                !super::super::pid_file_path().unwrap().exists(),
                "a refused start must leave no PID file behind"
            );
        }

        #[tokio::test]
        #[serial]
        async fn fresh_start_lets_a_known_profile_through_to_argument_validation() {
            let (_guard, _profiles) = armed_profiles_dir();
            let (profile, args) = dispatch_argv(&["aoe", "serve", "--behind-proxy", "-p", "real"]);
            let msg = run(&profile, args, None)
                .await
                .expect_err("--behind-proxy without --allowed-host is refused")
                .to_string();
            assert!(
                msg.contains("--behind-proxy requires --allowed-host"),
                "a known profile must reach the next validation, got: {msg}"
            );
        }
    }

    fn launch_record(schema: u32, pid: u32, instance_id: Option<&str>) -> serde_json::Value {
        let launch = ServeLaunch {
            schema,
            pid,
            instance_id: instance_id.map(str::to_owned),
            profile: "default".into(),
            core_only: true,
            host: "127.0.0.1".into(),
            port: 0,
            auth_mode: AuthMode::None,
            has_passphrase: false,
            behind_proxy: false,
            allow_plaintext_remote: false,
            read_only: false,
            cityhall: false,
            remote: false,
            tunnel_name: None,
            tunnel_url: None,
            no_tailscale: false,
            tailnet: false,
            funnel_port: None,
            allowed_host: Vec::new(),
            allowed_origin: Vec::new(),
            birth: None,
            additional_fields: serde_json::Map::new(),
        };
        let mut record = serde_json::to_value(launch).unwrap();
        if schema < SERVE_LAUNCH_SCHEMA {
            record.as_object_mut().unwrap().remove("has_passphrase");
        }
        record
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_accepted_hooks_prompt_is_recorded_after_legacy_app_state_moves() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        std::fs::write(app.join(".schema_version"), "20")?;
        std::fs::write(
            app.join("config.toml"),
            "[app_state]\nhas_seen_welcome = true\n",
        )?;
        let startup = ServeStartup {
            transaction: crate::daemon::lifecycle::Transaction::acquire().await?,
            lock: try_lock_serve()?.context("serve lock")?,
            approve_hooks: true,
        };
        tokio::task::spawn_blocking(move || startup.run_migrations(None)).await??;
        let state = crate::session::config::AppStateConfig::load()?;
        assert!(state.has_seen_welcome, "v021 moved the legacy table first");
        assert!(state.has_acknowledged_agent_hooks);
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn outdated_remedy_recognizes_replayable_history_and_keeps_identity_checks() -> Result<()>
    {
        use crate::daemon::{DaemonIncarnation, OutdatedDaemonRemedy as R};
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        std::fs::write(
            app.join(".schema_version"),
            crate::migrations::current_schema_version().to_string(),
        )?;
        let me = std::process::id();
        let daemon = DaemonIncarnation::of(me)?.unwrap();
        let write = |record: &serde_json::Value| -> Result<()> {
            launch_file("serve.launch")?.replace(record.to_string().as_bytes())
        };

        let incomplete = serde_json::json!({"schema": 1, "pid": me});
        let cases = [
            (launch_record(1, me, None), R::Restart(daemon)),
            (launch_record(2, me, None), R::Restart(daemon)),
            (launch_record(3, me, None), R::Restart(daemon)),
            (
                launch_record(SERVE_LAUNCH_SCHEMA, me, None),
                R::Restart(daemon),
            ),
            // The identity checks still apply to a historical record.
            (launch_record(3, me, Some("not-this-process")), R::External),
            (launch_record(1, me + 1, None), R::External),
            // Replay could not use these.
            (
                launch_record(SERVE_LAUNCH_SCHEMA + 1, me, None),
                R::External,
            ),
            (incomplete, R::External),
        ];
        for (record, expected) in &cases {
            write(record)?;
            assert_eq!(outdated_daemon_remedy(me), *expected, "{record}");
        }
        launch_file("serve.launch")?.remove()?;
        assert_eq!(outdated_daemon_remedy(me), R::External);

        // The record classified as restartable is one the replay path then accepts.
        write(&launch_record(1, me, None))?;
        let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
        assert!(managed_launch(me).is_err(), "not yet reconciled");
        // The hooks question before the lock counts it as the core-only Daemon it replaces.
        assert!(replayable_launch(me)?.is_some_and(|launch| launch.core_only));
        drop(migrate_managed_launch(transaction, false).await?);
        assert_eq!(managed_launch(me)?.schema, SERVE_LAUNCH_SCHEMA);

        // --no-autostart keeps its opt-out but still names the working command.
        crate::acp::client::daemon_manager::set_autostart_disabled(true);
        let opted_out = outdated_daemon_remedy(me);
        crate::acp::client::daemon_manager::set_autostart_disabled(false);
        assert_eq!(opted_out, R::Command);
        Ok(())
    }

    #[test]
    fn only_a_pinned_older_daemon_is_judged() {
        use crate::daemon::{LocalRuntimeError as E, OutdatedDaemonRemedy, PinnedProtocolSkew};
        let remedy = |error: E, pid| {
            pin_protocol_skew(error, pid)
                .downcast_ref::<PinnedProtocolSkew>()
                .map(|pinned| pinned.remedy)
        };
        let protocol = |actual| E::Protocol {
            expected: 4,
            actual,
        };
        // A newer Daemon is never offered a restart, so ownership isn't probed.
        assert_eq!(remedy(protocol(5), Some(std::process::id())), Some(None));
        assert_eq!(
            remedy(protocol(3), None),
            Some(Some(OutdatedDaemonRemedy::External))
        );
        assert_eq!(remedy(E::Identity, None), None);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tui_restart_leaves_a_changed_daemon_alone() -> Result<()> {
        use crate::daemon::DaemonIncarnation;
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let me = std::process::id();
        let record = launch_record(1, me, None).to_string();
        launch_file("serve.launch")?.replace(record.as_bytes())?;
        let progress = || -> crate::migrations::progress::Reporter { std::sync::Arc::new(|_| {}) };
        let classified = DaemonIncarnation::of(me)?.unwrap();
        // The same PID with another birth is a successor, not the classified Daemon.
        let successor = DaemonIncarnation {
            birth: DaemonIncarnation::sample("successor").birth,
            ..classified
        };

        for (expected, status) in [
            (successor, DaemonStatus::Verified(me)),
            (classified, DaemonStatus::Absent),
            (classified, DaemonStatus::Unverified),
        ] {
            let outcome = restart_daemon_if_current(expected, || status, progress()).await?;
            assert_eq!(outcome, TuiRestart::DaemonChanged, "{status:?}");
            assert_eq!(
                launch_file("serve.launch")?.read()?.unwrap(),
                record,
                "revalidation precedes every mutation"
            );
        }

        // The classified Daemon proceeds to replay, which stops at the real (absent) PID file.
        let replay =
            restart_daemon_if_current(classified, || DaemonStatus::Verified(me), progress())
                .await
                .unwrap_err();
        assert!(
            replay.to_string().contains("No running aoe serve daemon"),
            "{replay}"
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn newer_data_schema_preserves_managed_launch_and_credentials() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let version = (crate::migrations::current_schema_version() + 1).to_string();
        std::fs::write(app.join(".schema_version"), &version)?;
        let original = serde_json::to_string(&serde_json::json!({
            "schema": 1,
            "pid": std::process::id(),
            "instance_id": "retained-launch",
            "auth_mode": "passphrase"
        }))?;
        for name in ["serve.launch", "serve.rollback.launch"] {
            launch_file(name)?.replace(original.as_bytes())?;
        }
        let credential = "retained-credential";
        launch_file("serve.passphrase")?.replace(credential.as_bytes())?;
        let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;

        assert!(migrate_managed_launch(transaction, false).await.is_err());
        for name in ["serve.launch", "serve.rollback.launch"] {
            assert_eq!(launch_file(name)?.read()?.unwrap(), original);
        }
        assert_eq!(
            launch_file("serve.passphrase")?.read()?.unwrap(),
            credential
        );
        assert_eq!(
            std::fs::read_to_string(app.join(".schema_version"))?,
            version
        );
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tui_control_refuses_a_successor_before_stop_or_reset_admission() -> Result<()> {
        use std::future::Future;
        use std::os::unix::process::CommandExt;
        use std::task::Poll;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    let _ = self.0.kill();
                }
                let _ = self.0.wait();
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        let fixture = tempfile::tempdir()?;
        nix::unistd::mkfifo(
            &fixture.path().join("serve"),
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )?;
        let spawn = || -> Result<ChildGuard> {
            Ok(ChildGuard(
                std::process::Command::new("cat")
                    .arg0("aoe")
                    .arg("serve")
                    .current_dir(fixture.path())
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()?,
            ))
        };
        let pid_path = pid_file_path()?;
        for had_predecessor in [false, true] {
            let mut predecessor = if had_predecessor {
                Some(spawn()?)
            } else {
                None
            };
            if let Some(child) = &predecessor {
                std::fs::write(&pid_path, child.0.id().to_string())?;
            }
            let target = tui_control_target()?;
            let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut waiting = Box::pin(TuiControlLease::prepare(target, &cancel));
            std::future::poll_fn(|cx| {
                assert!(matches!(waiting.as_mut().poll(cx), Poll::Pending));
                Poll::Ready(())
            })
            .await;
            if let Some(child) = &mut predecessor {
                child.0.kill()?;
                child.0.wait()?;
            }
            let mut successor = spawn()?;
            std::fs::write(&pid_path, successor.0.id().to_string())?;
            drop(transaction);
            assert!(waiting.await.is_err());
            assert!(
                successor.0.try_wait()?.is_none(),
                "stale admission affected the successor"
            );
            assert_eq!(
                std::fs::read_to_string(&pid_path)?,
                successor.0.id().to_string(),
            );
            let lease = TuiControlLease::prepare(tui_control_target()?, &cancel).await?;
            lease.stop().await?;
            successor.0.wait()?;
            assert!(
                !pid_path.exists(),
                "the freshly authorized stop must finish cleanup"
            );
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tui_control_cancellation_releases_a_queued_lifecycle_request() -> Result<()> {
        use std::future::Future;
        use std::task::Poll;
        let _home = crate::session::test_support::isolate_app_dir();
        let target = tui_control_target()?;
        let transaction = crate::daemon::lifecycle::Transaction::acquire().await?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut waiting = Box::pin(TuiControlLease::prepare(target, &cancel));
        std::future::poll_fn(|cx| {
            assert!(matches!(waiting.as_mut().poll(cx), Poll::Pending));
            Poll::Ready(())
        })
        .await;
        cancel.cancel();
        assert!(waiting.await.is_err());
        drop(transaction);
        let lease = TuiControlLease::prepare(
            tui_control_target()?,
            &tokio_util::sync::CancellationToken::new(),
        )
        .await?;
        lease.stop().await?;
        Ok(())
    }

    #[test]
    #[cfg_attr(
        target_os = "linux",
        ignore = "requires private user, mount and PID namespaces; run with --ignored"
    )]
    #[serial_test::serial]
    fn tui_control_inspection_keeps_the_async_executor_reactive() -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixDatagram;
        use std::os::unix::process::CommandExt;

        let python = std::process::Command::new("python3")
            .args([
                "-c",
                "import os,sys; print(os.path.realpath(sys.executable))",
            ])
            .output()
            .context("process-inspection fixture requires python3")?;
        anyhow::ensure!(
            python.status.success(),
            "python3 fixture interpreter failed"
        );
        let python = String::from_utf8(python.stdout)?.trim().to_owned();
        #[cfg(target_os = "linux")]
        if std::env::var_os("AOE_TUI_PS_TEST_CHILD").is_none() {
            let name = format!(
                "{}::tui_control_inspection_keeps_the_async_executor_reactive",
                module_path!().split_once("::").unwrap().1
            );
            let output = std::process::Command::new("unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--pid",
                    "--fork",
                    "--mount-proc",
                ])
                .arg(std::env::current_exe()?)
                .args(["--exact", &name, "--ignored", "--nocapture"])
                .env("AOE_TUI_PS_TEST_CHILD", "1")
                .env("TMPDIR", "/tmp")
                .output()?;
            anyhow::ensure!(
                output.status.success(),
                "private process-inspection fixture failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            std::io::stdout().write_all(&output.stdout)?;
            std::io::stderr().write_all(&output.stderr)?;
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            let map = std::fs::read_to_string("/proc/self/uid_map")?;
            anyhow::ensure!(
                std::process::id() == 1
                    && map
                        .lines()
                        .all(|line| line.split_whitespace().last() == Some("1")),
                "process-inspection fixture requires its private namespaces"
            );
            anyhow::ensure!(
                std::process::Command::new("mount")
                    .args(["-t", "tmpfs", "-o", "mode=0700", "tmpfs", "/tmp"])
                    .status()?
                    .success(),
                "could not create a trusted private runtime directory"
            );
            let jail = std::path::Path::new("/tmp/process-inspection-root");
            std::fs::create_dir(jail)?;
            let interpreter_root = std::path::Path::new(&python)
                .components()
                .nth(1)
                .context("fixture interpreter has no absolute root")?
                .as_os_str();
            for name in ["usr", "bin", "lib", "lib64", "etc", "dev", "proc", "home"]
                .into_iter()
                .map(std::ffi::OsStr::new)
                .chain(std::iter::once(interpreter_root))
            {
                let destination = jail.join(name);
                if destination.exists() {
                    continue;
                }
                std::fs::create_dir(&destination)?;
                anyhow::ensure!(
                    std::process::Command::new("mount")
                        .arg("--rbind")
                        .arg(std::path::Path::new("/").join(name))
                        .arg(&destination)
                        .status()?
                        .success(),
                    "could not bind private fixture dependency {name:?}"
                );
            }
            std::fs::create_dir(jail.join("tmp"))?;
            std::fs::create_dir(jail.join("run"))?;
            nix::unistd::chroot(jail)?;
            std::env::set_current_dir("/")?;
        }

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        #[cfg(target_os = "linux")]
        struct ProcMask(std::path::PathBuf);
        #[cfg(target_os = "linux")]
        impl Drop for ProcMask {
            fn drop(&mut self) {
                let _ = std::process::Command::new("umount").arg(&self.0).status();
            }
        }

        let _home = crate::session::test_support::isolate_app_dir();
        let fixture = tempfile::TempDir::new_in("/tmp")?;
        let fifo = fixture.path().join("serve");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )?;
        let child = ChildGuard(
            std::process::Command::new("cat")
                .arg0("aoe")
                .arg("serve")
                .current_dir(fixture.path())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn()?,
        );
        let birth = crate::process::process_birth_identity(child.0.id())?
            .context("fixture has no kernel birth identity")?;
        let target = TuiControlTarget {
            process: Some((child.0.id(), birth, None)),
        };
        std::fs::write(pid_file_path()?, child.0.id().to_string())?;
        #[cfg(target_os = "linux")]
        let _mask = {
            let proc = std::path::PathBuf::from(format!("/proc/{}", child.0.id()));
            let shadow = fixture.path().join("proc");
            std::fs::create_dir(&shadow)?;
            std::fs::copy(proc.join("stat"), shadow.join("stat"))?;
            anyhow::ensure!(
                std::process::Command::new("mount")
                    .args(["--bind"])
                    .arg(&shadow)
                    .arg(&proc)
                    .status()?
                    .success(),
                "could not isolate the fixture's process-inspection fallback"
            );
            ProcMask(proc)
        };
        let started_path = fixture.path().join("started.sock");
        let started = UnixDatagram::bind(&started_path)?;
        started.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        let release_path = fixture.path().join("release");
        nix::unistd::mkfifo(
            &release_path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )?;
        let release = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&release_path)?;
        let program = fixture.path().join("ps");
        std::fs::write(&program, format!(
            "#!{python}\nimport os,socket\ns=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM)\ns.sendto(str(os.getpid()).encode(),{started_path:?})\nwith open({release_path:?}) as gate: gate.readline()\nprint('aoe serve')\n",
        ))?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        let mut path = vec![fixture.path().to_path_buf()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let _path =
            crate::session::test_support::EnvGuard::set(&[("PATH", std::env::join_paths(path)?)]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        for cancel_during_inspection in [false, true] {
            let started = started.try_clone()?;
            let mut release = release.try_clone()?;
            let cancel = tokio_util::sync::CancellationToken::new();
            let cancel_worker = cancel.clone();
            let (wake, entered) = tokio::sync::oneshot::channel();
            let (ticked, tick) = std::sync::mpsc::channel();
            let observer = std::thread::spawn(move || -> Result<(bool, bool)> {
                let mut bytes = [0; 32];
                let observed = started.recv(&mut bytes).ok().and_then(|length| {
                    std::str::from_utf8(&bytes[..length])
                        .ok()?
                        .parse::<i32>()
                        .ok()
                });
                let _ = wake.send(());
                let progressed = tick
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .is_ok();
                let alive = observed.is_some_and(|pid| {
                    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
                });
                if cancel_during_inspection {
                    cancel_worker.cancel();
                }
                release.write_all(b"continue\n")?;
                Ok((observed.is_some(), progressed && alive))
            });
            let result = runtime.block_on(async {
                let ticker = tokio::spawn(async move {
                    let _ = entered.await;
                    let _ = ticked.send(());
                });
                let result = TuiControlLease::prepare(target.clone(), &cancel).await;
                ticker.await.unwrap();
                result
            });
            let (entered, responsive) = observer.join().unwrap()?;
            assert!(
                entered,
                "retained ps fixture was not entered: {:?}",
                result.as_ref().err().map(|error| format!("{error:#}"))
            );
            assert!(
                responsive,
                "executor progressed only after the retained ps exited"
            );
            match result {
                Ok(lease) => {
                    assert!(!cancel_during_inspection);
                    assert_eq!(lease.target, target);
                }
                Err(error) => assert!(cancel_during_inspection, "{error:#}"),
            }
        }
        assert!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(child.0.id() as i32), None).is_ok()
        );
        Ok(())
    }
}
