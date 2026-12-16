//! Authentication policy for the Daemon's TCP exposure.

use anyhow::{bail, Result};

use super::login::{short_passphrase_length, MIN_PASSPHRASE_LENGTH};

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

pub(crate) fn host_is_localhost(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Validate the requested bind and exposure before starting or replacing a Daemon.
/// `behind_proxy` includes a private Tailscale Serve route.
pub(crate) fn validate_auth_combination(
    auth_mode: AuthMode,
    has_passphrase: bool,
    behind_proxy: bool,
    remote: bool,
    host: &str,
) -> Result<()> {
    if matches!(auth_mode, AuthMode::Passphrase) && !has_passphrase {
        bail!(
            "--auth=passphrase requires --passphrase <VALUE>, --passphrase-stdin, or AOE_SERVE_PASSPHRASE.\n\
             Without a passphrase there is no gate. Use --auth=none if that is intended."
        );
    }

    if matches!(auth_mode, AuthMode::None) && has_passphrase {
        bail!("--auth=none does not honor --passphrase; use --auth=passphrase instead.");
    }

    if matches!(auth_mode, AuthMode::None | AuthMode::Passphrase)
        && !host_is_localhost(host)
        && !behind_proxy
    {
        bail!(
            "Refusing to start with --auth={} on {}.\n\
             Reduced-auth modes on a non-loopback bind require --behind-proxy or --tailnet,\n\
             which signal that a proxy (an upstream reverse proxy or Tailscale\n\
             Serve) terminates TLS in front of aoe.",
            auth_mode.as_str(),
            host
        );
    }

    if matches!(auth_mode, AuthMode::None | AuthMode::Passphrase) && remote {
        bail!(
            "Refusing to start with --auth={} in remote mode.\n\
             --remote exposes the dashboard to the public internet and requires\n\
             both token auth and a passphrase. If you have an external reverse\n\
             proxy, use --behind-proxy instead of --remote.",
            auth_mode.as_str()
        );
    }

    // A TCP loopback peer may be a sandbox container or another local user.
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

pub(crate) fn validate_remote_passphrase(passphrase: Option<&str>) -> Result<()> {
    let Some(passphrase) = passphrase.filter(|p| !p.trim().is_empty()) else {
        bail!("Remote exposure (`--remote` or `[serve] remote`) requires a non-empty --passphrase, --passphrase-stdin, or AOE_SERVE_PASSPHRASE");
    };
    if let Some(length) = short_passphrase_length(passphrase) {
        bail!(
            "Remote exposure (`--remote` or `[serve] remote`) needs a passphrase of at least {} characters, got {length}. \
             If your shell expanded or split it, single-quote it \
             (`--passphrase '$X%G&TEST.demo'` or `AOE_SERVE_PASSPHRASE='...'`), \
             or read it from a file with --passphrase-stdin. \
             `--restart` and `--rollback` reuse the recorded passphrase: \
             run `aoe serve --stop`, then start again with a longer one.",
            MIN_PASSPHRASE_LENGTH
        );
    }
    Ok(())
}
