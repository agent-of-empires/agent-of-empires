//! Who may reach the dashboard: the host and origin allowlist, the
//! city-hall mutation gate, and the security headers every response carries.

use std::sync::Arc;

use super::state::AppState;
use crate::server::api;

/// True when `host` is a wildcard bind ("all interfaces") rather than a
/// concrete, routable name a browser would send back as `Host`.
pub(crate) fn is_wildcard_bind(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]")
}

/// Strip an optional `:port` and IPv6 brackets from a `Host`/authority value,
/// yielding the canonical bare host. `localhost:8080` -> `localhost`,
/// `[::1]:8080` -> `::1`, `127.0.0.1` -> `127.0.0.1`. A bare (unbracketed)
/// IPv6 literal has multiple colons and no port, so it is returned unchanged.
pub(super) fn strip_host_port(host: &str) -> &str {
    let host = host.trim();
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match host.rfind(':') {
        Some(idx) if !host[..idx].contains(':') => &host[..idx],
        _ => host,
    }
}

/// Canonical host key for the allowlist and for `Host` comparison: bare host,
/// ASCII-lowercased (DNS is case-insensitive), with a single trailing FQDN
/// root dot stripped so `example.com.` and `example.com` compare equal. Runs
/// on both the incoming `Host` and every allowlist entry, so the two stay
/// symmetric. `pub(crate)` so the CLI `--allowed-host` validator can reject an
/// entry that normalizes to nothing (e.g. `:8080`).
pub(crate) fn norm_host(host: &str) -> String {
    let bare = strip_host_port(host);
    bare.strip_suffix('.').unwrap_or(bare).to_ascii_lowercase()
}

/// True when a `norm_host`'d value is a routable IP literal accepted as a
/// `Host` without an allowlist entry. An IP literal is dialed directly and
/// never DNS-resolved, so it cannot be the target of DNS rebinding (see
/// `is_trusted_ip_literal`). Restoring `aoe serve --host 0.0.0.0`
/// reachability by LAN/tailnet IP with no `--allowed-host` does not trust an
/// arbitrary browser `Origin`: that must still be allowlisted or have the
/// exact same authority as `Host`. Hostnames always require an allowlist
/// entry. See #2735.
///
/// The excluded ranges are hygiene, not rebinding-necessity (IPs can't be
/// rebound): the unspecified address (`0.0.0.0` / `::`, also a Linux/macOS
/// rebinding bypass), multicast, and link-local (v4 `169.254.0.0/16`, which
/// contains the `169.254.169.254` cloud-metadata address; v6 `fe80::/10`) are
/// never a legitimate dashboard endpoint. Routable IPs (LAN, tailnet
/// `100.64.0.0/10`, ULA, global unicast) are trusted. IPv4-mapped IPv6 forms
/// (`::ffff:a.b.c.d`) are canonicalized first so those exclusions also cover
/// e.g. `::ffff:169.254.169.254`.
pub(super) fn is_trusted_ip_literal(host: &str) -> bool {
    use std::net::IpAddr;
    let Ok(ip) = host.parse::<IpAddr>() else {
        return false;
    };
    let ip = ip.to_canonical();
    if ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => !v4.is_link_local(),
        // `Ipv6Addr::is_unicast_link_local` is unstable; match `fe80::/10` by
        // hand (top 10 bits `1111111010`).
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
    }
}

/// True when a `norm_host`'d value parses as an IP literal the gate refuses to
/// trust: unspecified (`0.0.0.0` / `::`), link-local, or multicast. A hostname
/// is not an IP literal and returns false, so the CLI validators still accept
/// `aoe.example.com`. This is the inverse of `is_trusted_ip_literal` over the
/// values that actually parse as an IP; sharing the one predicate keeps the
/// `--allowed-host` / `--allowed-origin` validators from ever admitting an entry
/// that the gate's trust check excludes (the exact ordering bypass where an
/// allowlist match wins before `is_trusted_ip_literal` runs). See #2735.
pub(crate) fn is_untrusted_ip_literal(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok() && !is_trusted_ip_literal(host)
}

/// Wrap an IPv6 literal in brackets for use inside an origin authority;
/// hostnames and IPv4 literals pass through unchanged.
pub(super) fn bracket_if_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

pub(super) fn push_unique(list: &mut Vec<String>, item: String) {
    if !item.is_empty() && !list.contains(&item) {
        list.push(item);
    }
}

/// Canonicalize an `Origin` to the exact form a browser serializes: trimmed,
/// ASCII-lowercased, no trailing slash, and with the scheme's default port
/// elided (`https://x:443` -> `https://x`, `http://x:80` -> `http://x`). Runs
/// on both the allowlist build and the incoming header so the two never drift;
/// without it a copy-pasted `https://x/` or `https://x:443` would silently 403
/// every request. See #2735.
pub(super) fn norm_origin(origin: &str) -> String {
    let o = origin.trim().trim_end_matches('/').to_ascii_lowercase();
    // Strip a single trailing FQDN root dot from the host so `https://example.com.` ==
    // `https://example.com`, mirroring `norm_host`.
    let o = match o.strip_suffix('.') {
        Some(rest) => rest.to_string(),
        None => o.replacen(".:", ":", 1),
    };
    for (scheme, default_port) in [("http://", ":80"), ("https://", ":443")] {
        if let Some(host) = o
            .strip_prefix(scheme)
            .and_then(|r| r.strip_suffix(default_port))
        {
            return format!("{scheme}{host}");
        }
    }
    o
}

pub(super) fn push_origin(list: &mut Vec<String>, raw: String) {
    push_unique(list, norm_origin(&raw));
}

/// The `host[:port]` of a tunnel URL like `https://x.trycloudflare.com` or
/// `https://node.ts.net:8443`, lowercased.
pub(super) fn authority_from_url(url: &str) -> Option<String> {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    (!norm_host(authority).is_empty()).then(|| authority.to_ascii_lowercase())
}

/// Resolve the `(allowed_hosts, allowed_origins)` pair the DNS-rebinding gate
/// enforces. Pure so the defaulting, wildcard handling, and tunnel
/// auto-injection are unit-testable without a live server (#2735).
///
/// - Loopback trio (`localhost`, `127.0.0.1`, `::1`) is always trusted, plus
///   the concrete bind `host` (wildcards excluded: they mean "all interfaces",
///   not a routable Host).
/// - Each local host gets `http`/`https` origins on the actual bind `port`.
/// - Operator `--allowed-host` entries are trusted for direct access on the
///   bind port and for standard-port (proxy) access.
/// - A `tunnel_host` (Cloudflare/Tailscale public `host[:port]`) is auto-injected
///   with its `https` origin, so tunnels work with no operator flag.
/// - Operator `--allowed-origin` entries are normalized to the browser's
///   `Origin` form (lowercased, no trailing slash, default port elided) for
///   reverse proxies on nonstandard ports.
pub(super) fn resolve_access_policy(
    host: &str,
    port: u16,
    extra_hosts: &[String],
    extra_origins: &[String],
    tunnel_host: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut hosts: Vec<String> = Vec::new();
    let mut origins: Vec<String> = Vec::new();

    let mut local: Vec<String> = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    if !is_wildcard_bind(host) {
        push_unique(&mut local, norm_host(host));
    }
    for h in &local {
        push_unique(&mut hosts, h.clone());
        let hb = bracket_if_ipv6(h);
        push_origin(&mut origins, format!("http://{hb}:{port}"));
        push_origin(&mut origins, format!("https://{hb}:{port}"));
    }

    for h in extra_hosts {
        let nh = norm_host(h);
        if nh.is_empty() {
            continue;
        }
        push_unique(&mut hosts, nh.clone());
        let hb = bracket_if_ipv6(&nh);
        push_origin(&mut origins, format!("http://{hb}:{port}"));
        push_origin(&mut origins, format!("https://{hb}:{port}"));
        push_origin(&mut origins, format!("http://{hb}"));
        push_origin(&mut origins, format!("https://{hb}"));
    }

    if let Some(th) = tunnel_host {
        let nh = norm_host(th);
        if !nh.is_empty() {
            push_unique(&mut hosts, nh.clone());
            let hb = bracket_if_ipv6(&nh);
            push_origin(
                &mut origins,
                match host_port(th).and_then(|(_, port)| port) {
                    Some(port) => format!("https://{hb}:{port}"),
                    None => format!("https://{hb}"),
                },
            );
        }
    }

    for o in extra_origins {
        push_origin(&mut origins, o.clone());
    }

    (hosts, origins)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AccessDecision {
    Allow,
    DenyMissingHost,
    DenyHost,
    DenyOrigin,
}

/// Pure DNS-rebinding decision: reject a missing `Host`; accept a `Host` that
/// is allowlisted or a routable IP literal (IPs can't be rebound, see
/// `is_trusted_ip_literal`); exempt requests with no `Origin` (curl / native
/// TUI / non-browser WS). A present `Origin` must either be allowlisted or
/// have exactly the authority named by `Host`, including default-port and
/// bracketed-IPv6 equivalence. See #2735.
pub(super) fn evaluate_access(
    host_header: Option<&str>,
    origin_header: Option<&str>,
    allowed_hosts: &[String],
    allowed_origins: &[String],
) -> AccessDecision {
    let Some(raw_host) = host_header else {
        return AccessDecision::DenyMissingHost;
    };
    let host = norm_host(raw_host);
    if !allowed_hosts.contains(&host) && !is_trusted_ip_literal(&host) {
        return AccessDecision::DenyHost;
    }
    if let Some(origin) = origin_header {
        let origin = norm_origin(origin);
        if !allowed_origins.contains(&origin) && !origin_has_host_authority(&origin, raw_host) {
            return AccessDecision::DenyOrigin;
        }
    }
    AccessDecision::Allow
}

/// Split an HTTP `Host` authority into its normalized host and explicit port.
fn host_port(raw: &str) -> Option<(String, Option<u16>)> {
    let raw = raw.trim();
    let (host, port) = if let Some(end) = raw
        .strip_prefix('[')
        .and_then(|rest| rest.find(']'))
        .map(|index| 1 + index)
    {
        let host = &raw[1..end];
        let rest = &raw[end + 1..];
        if rest.is_empty() {
            (host, None)
        } else {
            (host, Some(rest.strip_prefix(':')?))
        }
    } else {
        match raw.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port)),
            _ => (raw, None),
        }
    };
    let port = match port {
        Some(value) => Some(value.parse().ok()?),
        None => None,
    };
    let host = norm_host(host);
    (!host.is_empty() && port != Some(0)).then_some((host, port))
}

/// Compare an Origin authority with Host. Host carries no scheme, so only the
/// host and effective port are comparable; an Origin's default port matches
/// an omitted Host port and an explicit default port.
fn origin_has_host_authority(origin: &str, host: &str) -> bool {
    let Some((scheme, authority)) = origin
        .split_once("://")
        .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
    else {
        return false;
    };
    if authority
        .chars()
        .any(|character| matches!(character, '/' | '?' | '#' | '@'))
    {
        return false;
    }
    let Some((origin_host, origin_port)) = host_port(authority) else {
        return false;
    };
    let Some((request_host, request_port)) = host_port(host) else {
        return false;
    };
    if origin_host != request_host {
        return false;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let origin_effective = origin_port.unwrap_or(default_port);
    let request_effective = request_port.unwrap_or(default_port);
    if origin_effective != request_effective {
        return false;
    }
    // Host has no scheme. An explicit HTTPS non-default port is therefore
    // ambiguous (it cannot be proven to be the Host authority), whereas HTTP
    // same-port navigation is the normal dashboard path.
    !(scheme == "https" && origin_port.is_some_and(|port| port != 443))
}

/// Uniform 403 for every DNS-rebinding rejection. Names both gates but not
/// which one tripped, so it is accurate for a missing/unlisted `Host` and an
/// unlisted `Origin` alike without handing a prober a which-check oracle; the
/// specific reason stays in the `http.access` debug log. See #2735.
pub(super) fn access_denied() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::FORBIDDEN,
        crate::daemon::ApiErrorCode::AccessPolicyDenied.header(),
        "forbidden: host or origin not allowed",
    )
        .into_response()
}

/// DNS-rebinding gate. Runs before `auth_middleware` (layered outside it) so a
/// rejected request never reaches auth: the 403 short-circuits here. HTTP/1.1
/// always carries `Host`; for HTTP/2 the `:authority` pseudo-header maps to it,
/// with the URI authority as a fallback. See #2735.
pub(super) async fn access_policy(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let host_header = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| request.uri().authority().map(|a| a.as_str().to_string()));
    let origin_header = request
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    match evaluate_access(
        host_header.as_deref(),
        origin_header.as_deref(),
        &state.allowed_hosts,
        &state.allowed_origins,
    ) {
        AccessDecision::Allow => next.run(request).await,
        AccessDecision::DenyMissingHost => {
            tracing::debug!(target: "http.access", "rejected: missing Host header");
            access_denied()
        }
        AccessDecision::DenyHost => {
            tracing::debug!(target: "http.access", host = ?host_header, "rejected: host not in allowlist");
            access_denied()
        }
        AccessDecision::DenyOrigin => {
            tracing::debug!(target: "http.access", origin = ?origin_header, "rejected: origin not in allowlist");
            access_denied()
        }
    }
}

/// Mutating routes reachable in CityHall. Handlers enforce structured ownership;
/// unlisted mutations are denied before handlers run.
pub(super) const CITYHALL_MUTATION_ALLOW: &[(&str, &str)] = &[
    // Session creation (server-derived) + lifecycle / metadata on the structured
    // sessions this mode owns; each handler re-checks the target is structured.
    ("POST", "/api/sessions"),
    // Resolves a prefill and mutates nothing; `/api/suggestions/start` stays denied.
    ("POST", "/api/suggestions/prepare"),
    ("POST", "/api/sessions/{id}/creation/cancel"),
    ("DELETE", "/api/sessions/{id}"),
    ("DELETE", "/api/workspaces"),
    ("PATCH", "/api/sessions/{id}"),
    ("PATCH", "/api/sessions/{id}/archive"),
    ("PATCH", "/api/sessions/{id}/access"),
    ("PATCH", "/api/sessions/{id}/diff-base"),
    ("POST", "/api/sessions/{id}/diff-base"),
    ("PATCH", "/api/sessions/{id}/group"),
    ("PATCH", "/api/sessions/{id}/ignored"),
    ("POST", "/api/sessions/{id}/reclaim-ownership"),
    ("PATCH", "/api/groups"),
    ("POST", "/api/groups"),
    ("DELETE", "/api/groups"),
    ("PATCH", "/api/groups/collapse"),
    ("POST", "/api/reorder"),
    ("PATCH", "/api/sessions/{id}/notifications"),
    ("PATCH", "/api/sessions/{id}/pin"),
    ("PATCH", "/api/sessions/{id}/snooze"),
    ("PATCH", "/api/sessions/{id}/unread"),
    ("PATCH", "/api/sessions/{id}/worktree-name"),
    ("POST", "/api/sessions/{id}/purge/abandon"),
    ("POST", "/api/sessions/{id}/restore"),
    ("POST", "/api/sessions/{id}/start"),
    ("POST", "/api/sessions/{id}/stop"),
    ("POST", "/api/sessions/{id}/summarize"),
    ("POST", "/api/sessions/{id}/smart-rename"),
    ("POST", "/api/sessions/{id}/trash"),
    // Composer.
    ("POST", "/api/sessions/{id}/paste-image"),
    ("POST", "/api/sessions/{id}/acp/prompt"),
    ("POST", "/api/sessions/{id}/acp/prompt/diff-comments"),
    ("POST", "/api/sessions/{id}/acp/cancel"),
    ("POST", "/api/sessions/{id}/acp/cancel/{if_turn_seq}"),
    ("POST", "/api/sessions/{id}/acp/subagents/{child_id}/cancel"),
    ("POST", "/api/sessions/{id}/acp/force_end_turn"),
    ("POST", "/api/sessions/{id}/acp/approvals/{nonce}"),
    ("POST", "/api/sessions/{id}/acp/elicitations/{nonce}"),
    // Server-owned prompt queue.
    ("POST", "/api/sessions/{id}/queue"),
    ("PATCH", "/api/sessions/{id}/queue"),
    ("PATCH", "/api/sessions/{id}/queue/{promptId}"),
    ("DELETE", "/api/sessions/{id}/queue/{promptId}"),
    // Curated settings surfaces (the handlers field-filter / strip color-mode).
    ("PATCH", "/api/profiles/{name}/settings"),
    ("PATCH", "/api/theme"),
    ("POST", "/api/plugins/{id}/settings/options/resolve"),
    // Lets a page frame load authenticate; grants nothing beyond rendering it.
    ("POST", "/api/plugins/{id}/pages/{page_id}/ticket"),
    // Telemetry consent (its own surface, still prompted).
    ("POST", "/api/telemetry/consent"),
    ("POST", "/api/telemetry/reset-id"),
    ("POST", "/api/telemetry/seen"),
    ("POST", "/api/telemetry/feature-use"),
    ("POST", "/api/telemetry/structured-interaction"),
    // Ephemeral foreground-presence heartbeat. Does not mutate user data.
    ("POST", "/api/presence"),
    // Per-device UI preferences / client log.
    ("PATCH", "/api/app-state/web-ui-state"),
    ("POST", "/api/app-state/dismiss-update"),
    ("POST", "/api/app-state/tip-seen"),
    ("POST", "/api/app-state/volume-ignores-globs-acknowledged"),
    ("POST", "/api/tips/show"),
    ("POST", "/api/client-log"),
    // Notifications (owner-scoped) + auth / session (must stay open).
    ("POST", "/api/push/subscribe"),
    ("POST", "/api/push/unsubscribe"),
    ("POST", "/api/push/test"),
    ("POST", "/api/login"),
    ("POST", "/api/login/elevate"),
    ("POST", "/api/login/passkey/start"),
    ("POST", "/api/login/passkey/finish"),
    ("POST", "/api/passkeys/register/start"),
    ("POST", "/api/passkeys/register/finish"),
    ("DELETE", "/api/passkeys/{id}"),
    ("POST", "/api/login/logout-all"),
    ("POST", "/api/logout"),
    ("DELETE", "/api/login/sessions/{id}"),
];

/// Mutating routes deliberately unavailable in CityHall.
#[cfg(test)]
pub(super) const CITYHALL_MUTATION_DENY: &[(&str, &str)] = &[
    // First run never applies in CityHall mode.
    ("PATCH", "/api/setup"),
    ("POST", "/api/acp/quickstart"),
    ("POST", "/api/hooks/approve"),
    ("POST", "/api/sandbox/image-pull"),
    ("POST", "/api/sandbox/image-pull/cancel"),
    ("POST", "/api/sandbox/image-dismiss"),
    ("POST", "/api/sessions/creation-trust"),
    ("POST", "/api/sessions/empty-trash"),
    ("PATCH", "/api/sessions/{id}/mcp-access"),
    ("POST", "/api/sessions/{id}/access-request"),
    ("DELETE", "/api/sessions/{id}/mcp-links/{peer}"),
    ("POST", "/api/sessions/{id}/restart"),
    ("POST", "/api/sessions/{id}/recreate-container"),
    ("POST", "/api/sessions/{id}/tools/ensure"),
    ("POST", "/api/sessions/{id}/auxiliary/stop"),
    // Terminal surface.
    ("POST", "/api/sessions/{id}/ensure"),
    ("POST", "/api/sessions/{id}/send"),
    ("POST", "/api/sessions/{id}/stop-terminal"),
    ("POST", "/api/sessions/{id}/terminal"),
    ("DELETE", "/api/sessions/{id}/terminal"),
    ("POST", "/api/sessions/{id}/container-terminal"),
    // Files pane editor.
    ("PUT", "/api/sessions/{id}/file"),
    // Git / project / profile management.
    ("POST", "/api/cityhall/apply"),
    ("POST", "/api/projects"),
    // Attaching a repo to a session takes an arbitrary host path, so it is denied for the
    // same reason `POST /api/projects` is.
    ("POST", "/api/sessions/{id}/projects"),
    ("PATCH", "/api/projects/{name}"),
    ("DELETE", "/api/projects/{name}"),
    ("POST", "/api/profiles"),
    ("DELETE", "/api/profiles/{name}"),
    ("PATCH", "/api/profiles/{name}/rename"),
    ("PATCH", "/api/default-profile"),
    // The sandbox login runs a helper container on the host.
    ("POST", "/api/sandbox/login"),
    ("DELETE", "/api/sandbox/login"),
    ("DELETE", "/api/sandbox/login/{login_id}"),
    ("POST", "/api/sandbox/login/{login_id}/code"),
    // MCP mutations.
    ("POST", "/mcp"),
    ("PUT", "/mcp"),
    ("PATCH", "/mcp"),
    ("DELETE", "/mcp"),
    ("POST", "/mcp/plugins/{plugin}/{server}"),
    ("PUT", "/mcp/plugins/{plugin}/{server}"),
    ("PATCH", "/mcp/plugins/{plugin}/{server}"),
    ("DELETE", "/mcp/plugins/{plugin}/{server}"),
    ("POST", "/mcp/oauth/{key_id}"),
    ("PUT", "/mcp/oauth/{key_id}"),
    ("PATCH", "/mcp/oauth/{key_id}"),
    ("DELETE", "/mcp/oauth/{key_id}"),
    ("POST", "/api/mcp/servers"),
    ("PUT", "/api/mcp/servers/{name}"),
    ("DELETE", "/api/mcp/servers/{name}"),
    ("POST", "/api/mcp/servers/{name}/drop"),
    ("POST", "/api/mcp/servers/{name}/keep"),
    ("POST", "/api/mcp/servers/{name}/resolve"),
    ("PUT", "/api/mcp/toggles/{layer}"),
    ("POST", "/api/mcp/auth/start"),
    ("POST", "/api/mcp/auth/complete"),
    ("DELETE", "/api/mcp/auth/{id}"),
    ("DELETE", "/api/mcp/auth/attempts/{attempt_id}"),
    // Skills mutations.
    ("POST", "/api/skills"),
    ("POST", "/api/skills/sync"),
    ("PUT", "/api/skills/{directory}"),
    ("DELETE", "/api/skills/{directory}"),
    ("POST", "/api/skills/{source}/{directory}/adopt"),
    // Plugin lifecycle.
    ("POST", "/api/plugins/install"),
    ("POST", "/api/plugins/install/preview"),
    ("POST", "/api/plugins/{id}/action"),
    ("POST", "/api/plugins/{id}/provider-calls/{name}"),
    ("POST", "/api/plugins/{id}/enabled"),
    ("POST", "/api/plugins/{id}/worker/restart"),
    ("POST", "/api/plugins/{id}/uninstall"),
    ("POST", "/api/plugins/{id}/update/apply"),
    ("POST", "/api/plugins/{id}/update/dismiss"),
    ("POST", "/api/plugins/agent-extensions/decision"),
    ("POST", "/api/plugins/commands/{fqid}/invoke"),
    // Plugin suggestions.
    ("POST", "/api/suggestions/refresh"),
    ("POST", "/api/suggestions/checks/run"),
    ("POST", "/api/suggestions/fix"),
    ("POST", "/api/suggestions/push"),
    ("POST", "/api/suggestions/dismiss"),
    ("POST", "/api/suggestions/undismiss"),
    ("PATCH", "/api/suggestions/sources"),
    ("PUT", "/api/suggestions/auto-start"),
    ("PATCH", "/api/suggestions/prefs"),
    ("PUT", "/api/suggestions/presets"),
    ("DELETE", "/api/suggestions/presets"),
    ("PUT", "/api/suggestions/mappings"),
    ("DELETE", "/api/suggestions/mappings"),
    ("POST", "/api/suggestions/start"),
    ("POST", "/api/suggestions/start-batch"),
    // ACP agent / worker lifecycle + config.
    ("DELETE", "/api/sessions/{id}/acp"),
    ("POST", "/api/sessions/{id}/acp/config-option"),
    ("POST", "/api/sessions/{id}/acp/disable"),
    ("POST", "/api/sessions/{id}/acp/enable"),
    ("POST", "/api/sessions/{id}/acp/install-agent"),
    ("POST", "/api/sessions/{id}/acp/mode"),
    ("POST", "/api/sessions/{id}/acp/spawn"),
    ("POST", "/api/sessions/{id}/acp/restart"),
    ("POST", "/api/sessions/{id}/acp/switch-agent"),
    ("POST", "/api/sessions/{id}/acp/switch-provider"),
    // Global settings / ops / shared workspace ordering.
    ("PATCH", "/api/settings"),
    ("PUT", "/api/profiles/{name}/acp-defaults/{agent}/model"),
    ("PATCH", "/api/log-level"),
    ("PUT", "/api/workspace-ordering"),
    ("PATCH", "/api/sidebar-view"),
];

pub(crate) const CREDENTIAL_FREE_ROUTES: &[(&str, &str, &str)] = &[(
    "GET",
    "/api/mcp/auth/callback",
    "an OAuth authorization server redirects the browser here; the single-use login state is the credential",
)];

pub(crate) fn credential_free_route(
    method: &axum::http::Method,
    path: &str,
) -> Option<&'static str> {
    CREDENTIAL_FREE_ROUTES
        .iter()
        .find(|(m, p, _)| method.as_str() == *m && path == *p)
        .map(|(_, _, why)| *why)
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct MutatingRoute<'a> {
    pub method: &'static str,
    pub path: &'a str,
    pub handler: &'a str,
    pub read_only_layer: bool,
}

#[cfg(test)]
pub(super) fn router_mutating_handlers() -> Vec<MutatingRoute<'static>> {
    mutating_routes(include_str!("router.rs"))
}

#[cfg(test)]
fn mutating_routes(source: &str) -> Vec<MutatingRoute<'_>> {
    let file = syn::parse_file(source).expect("router source must be valid Rust");
    assert!(
        file.items.iter().any(|item| {
            matches!(item, syn::Item::Use(item) if RouteAudit::canonical_import(
                &item.tree, &["axum", "Router"]
            ))
        }),
        "router audit requires the unaliased axum::Router import"
    );
    let function = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Fn(function) if function.sig.ident == "build_router" => Some(function),
            _ => None,
        })
        .expect("top-level build_router must exist");
    let imports = function.block.stmts.iter().fold(0, |imports, statement| {
        if let syn::Stmt::Item(syn::Item::Use(item)) = statement {
            imports | RouteAudit::routing_import(&item.tree, 0)
        } else {
            imports
        }
    });
    assert_eq!(
        imports,
        (1u8 << RouteAudit::METHODS.len()) - 1,
        "router audit requires unaliased Axum method imports"
    );
    let mut audit = RouteAudit {
        source,
        routes: Vec::new(),
    };
    audit.router_block(&function.block);
    audit.routes
}

#[cfg(test)]
struct RouteAudit<'a> {
    source: &'a str,
    routes: Vec<MutatingRoute<'a>>,
}

#[cfg(test)]
impl<'a> RouteAudit<'a> {
    const METHODS: [(&'static str, Option<&'static str>); 5] = [
        ("get", None),
        ("post", Some("POST")),
        ("put", Some("PUT")),
        ("patch", Some("PATCH")),
        ("delete", Some("DELETE")),
    ];

    fn text(&self, node: &impl syn::spanned::Spanned) -> &'a str {
        &self.source[node.span().byte_range()]
    }

    fn canonical_import(tree: &syn::UseTree, path: &[&str]) -> bool {
        match tree {
            syn::UseTree::Group(group) => group
                .items
                .iter()
                .any(|tree| Self::canonical_import(tree, path)),
            syn::UseTree::Path(item) => path.split_first().is_some_and(|(name, rest)| {
                item.ident == *name && Self::canonical_import(&item.tree, rest)
            }),
            syn::UseTree::Name(item) => path.len() == 1 && item.ident == path[0],
            _ => false,
        }
    }

    fn routing_import(tree: &syn::UseTree, depth: usize) -> u8 {
        match tree {
            syn::UseTree::Path(item)
                if (depth == 0 && item.ident == "axum")
                    || (depth == 1 && item.ident == "routing") =>
            {
                Self::routing_import(&item.tree, depth + 1)
            }
            syn::UseTree::Group(group) => group
                .items
                .iter()
                .fold(0, |mask, tree| mask | Self::routing_import(tree, depth)),
            syn::UseTree::Name(item) if depth == 2 => {
                let index = Self::METHODS
                    .iter()
                    .position(|(name, _)| item.ident == *name)
                    .expect("unsupported routing import");
                1 << index
            }
            _ => panic!("router audit requires canonical, unaliased Axum method imports"),
        }
    }

    fn router_block(&mut self, block: &syn::Block) {
        for statement in &block.stmts {
            match statement {
                syn::Stmt::Local(local) => {
                    let syn::Pat::Ident(binding) = &local.pat else {
                        panic!("unsupported router binding: {}", self.text(local));
                    };
                    let init = local
                        .init
                        .as_ref()
                        .expect("router binding needs an initializer");
                    assert!(
                        init.diverge.is_none(),
                        "unsupported diverging router binding"
                    );
                    if binding.ident == "app" {
                        self.router_expression(&init.expr);
                    } else {
                        assert!(
                            binding.ident == "read_only",
                            "unsupported router binding: {}",
                            self.text(local)
                        );
                        assert!(
                            matches!(&*init.expr, syn::Expr::Call(call)
                                if self.text(&call.func) == "axum::middleware::from_fn_with_state"
                                && call.args.len() == 2
                                && Self::is_clone_of(&call.args[0], "state")
                                && self.text(&call.args[1]) == "api::read_only_gate"),
                            "unsupported read-only layer initializer"
                        );
                    }
                }
                syn::Stmt::Item(syn::Item::Use(item)) => {
                    Self::routing_import(&item.tree, 0);
                }
                syn::Stmt::Expr(expression, None) => self.router_expression(expression),
                _ => panic!("unsupported router statement: {}", self.text(statement)),
            }
        }
    }

    fn condition(expression: &syn::Expr) -> bool {
        match expression {
            syn::Expr::Path(path) => path.path.is_ident("state"),
            syn::Expr::Field(field) => Self::condition(&field.base),
            syn::Expr::Paren(paren) => Self::condition(&paren.expr),
            // Only `is_some()` on a state field: the plugin and OAuth proxy routes are served
            // when their secret exists.
            syn::Expr::MethodCall(call) => {
                call.method == "is_some"
                    && call.args.is_empty()
                    && matches!(&*call.receiver, syn::Expr::Field(_))
                    && Self::condition(&call.receiver)
            }
            syn::Expr::Binary(binary) if matches!(binary.op, syn::BinOp::Or(_)) => {
                Self::condition(&binary.left) && Self::condition(&binary.right)
            }
            _ => false,
        }
    }

    fn is_clone_of(expression: &syn::Expr, name: &str) -> bool {
        matches!(expression, syn::Expr::MethodCall(call)
            if call.method == "clone" && call.args.is_empty()
            && matches!(&*call.receiver, syn::Expr::Path(path) if path.path.is_ident(name)))
    }

    fn router_expression(&mut self, expression: &syn::Expr) {
        match expression {
            syn::Expr::Path(path) if path.path.is_ident("app") => {}
            syn::Expr::Call(call)
                if call.args.is_empty()
                    && matches!(self.text(&call.func), "Router::new" | "axum::Router::new") => {}
            syn::Expr::Paren(paren) => self.router_expression(&paren.expr),
            syn::Expr::Block(block) => self.router_block(&block.block),
            syn::Expr::If(branch) => {
                assert!(
                    Self::condition(&branch.cond),
                    "unsupported router condition"
                );
                self.router_block(&branch.then_branch);
                let (_, other) = branch
                    .else_branch
                    .as_ref()
                    .expect("router condition needs both branches");
                self.router_expression(other);
            }
            syn::Expr::MethodCall(call) => {
                self.router_expression(&call.receiver);
                if call.method == "route" || call.method == "route_service" {
                    assert_eq!(call.args.len(), 2, "route needs a path and handler");
                    let path = self.text(&call.args[0]);
                    let path = path
                        .strip_prefix('"')
                        .and_then(|path| path.strip_suffix('"'))
                        .filter(|path| !path.contains('\\'))
                        .expect("canonical literal route path");
                    if call.method == "route_service" {
                        for method in ["POST", "PUT", "PATCH", "DELETE"] {
                            self.routes.push(MutatingRoute {
                                method,
                                path,
                                handler: self.text(&call.args[1]),
                                read_only_layer: false,
                            });
                        }
                    } else {
                        let start = self.routes.len();
                        let covered = self.method_router(path, &call.args[1]);
                        for route in &mut self.routes[start..] {
                            route.read_only_layer = covered;
                        }
                    }
                } else if call.method == "layer" || call.method == "with_state" {
                    assert_eq!(call.args.len(), 1, "router modifier needs one argument");
                } else if call.method == "fallback" {
                    assert_eq!(call.args.len(), 1, "fallback needs one handler");
                    let start = self.routes.len();
                    self.method_router("<fallback>", &call.args[0]);
                    assert_eq!(
                        self.routes.len(),
                        start,
                        "mutating fallback requires explicit classification support"
                    );
                } else {
                    panic!("unsupported router composition: {}", self.text(expression));
                }
            }
            _ => panic!("unsupported router expression: {}", self.text(expression)),
        }
    }

    fn method_router(&mut self, path: &'a str, expression: &syn::Expr) -> bool {
        let (name, handler, covered) = match expression {
            syn::Expr::Call(call) => {
                assert_eq!(call.args.len(), 1, "method builder needs one handler");
                let name = self.text(&call.func);
                (
                    name.strip_prefix("axum::routing::").unwrap_or(name),
                    &call.args[0],
                    false,
                )
            }
            syn::Expr::MethodCall(call) => {
                let covered = self.method_router(path, &call.receiver);
                assert_eq!(
                    call.args.len(),
                    1,
                    "method router modifier needs one argument"
                );
                if call.method == "layer" {
                    return covered || Self::is_clone_of(&call.args[0], "read_only");
                }
                (self.text(&call.method), &call.args[0], covered)
            }
            syn::Expr::Paren(paren) => return self.method_router(path, &paren.expr),
            _ => panic!(
                "unsupported method router for {path}: {}",
                self.text(expression)
            ),
        };
        let (_, method) = Self::METHODS
            .iter()
            .find(|(supported, _)| *supported == name)
            .unwrap_or_else(|| panic!("unsupported method builder for {path}: {name}"));
        assert!(
            matches!(handler, syn::Expr::Path(_)),
            "unsupported handler for {path}"
        );
        let handler = self.text(handler);
        assert!(
            handler
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':')),
            "noncanonical handler for {path}: {handler}"
        );
        if let Some(method) = method {
            self.routes.push(MutatingRoute {
                method,
                path,
                handler,
                read_only_layer: false,
            });
            false
        } else {
            covered
        }
    }
}

/// Refuse unlisted mutations in CityHall mode with the canonical 403.
/// Unmatched routes and omitted prefixes fail closed.
pub(super) async fn cityhall_gate(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::Method;
    let mutating = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if !state.cityhall_mode || !mutating {
        return next.run(request).await;
    }
    let method = request.method().as_str();
    let template = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|m| m.as_str().to_string());
    let allowed = template.as_deref().is_some_and(|t| {
        CITYHALL_MUTATION_ALLOW
            .iter()
            .any(|(m, p)| *m == method && *p == t)
    });
    if allowed {
        next.run(request).await
    } else {
        tracing::debug!(
            target: "http.access",
            method,
            template = ?template,
            "rejected: mutating route not reachable in CityHall mode"
        );
        api::cityhall_response()
    }
}

/// Content-Security-Policy for the dashboard.
///
/// - `default-src 'self'`: deny everything we don't explicitly allow.
/// - `script-src 'self' 'wasm-unsafe-eval'`: scripts are bundled by
///   Vite from the same origin; no inline scripts, no `eval`. The
///   `'wasm-unsafe-eval'` source is the CSP3 opt-in for WebAssembly
///   compilation; Shiki's Oniguruma regex engine ships as WASM, so
///   the diff syntax highlighter falls over without it (PR #1275
///   dropped this when wterm was replaced with xterm.js on the
///   incorrect premise that nothing else still needed WASM).
/// - `style-src 'self' 'unsafe-inline'`: React writes to element.style at
///   runtime (terminal font-size updates) and Tailwind v4 emits inline
///   `<style>` blocks in dev. Blocking inline styles breaks xterm.js's
///   rendered viewport.
/// - `img-src 'self' data: https://github.com https://avatars.githubusercontent.com https://raw.githubusercontent.com`:
///   repo-owner avatars are loaded from `github.com/{user}.png` which 302s
///   to `avatars.githubusercontent.com`; CSP checks both URLs across the
///   redirect, so both hosts must be allowed. `data:` covers inline icons.
///   `raw.githubusercontent.com` serves plugin screenshots resolved by the
///   plugin detail endpoint (#2484).
/// - `media-src 'self'`: browser sounds play through Web Audio from fetched
///   bytes, so no media element loads a blob URL.
/// - `font-src 'self'`: the dashboard's fonts are bundled under /fonts/.
/// - `connect-src 'self' ws: wss:`: REST + PTY WebSocket to same origin.
/// - `frame-ancestors 'none'`: CSP-native equivalent of X-Frame-Options.
/// - `base-uri 'self'`, `form-action 'self'`, `object-src 'none'`: tighten
///   the usual attack surfaces on injection bugs.
pub(super) const CSP: &str = "default-src 'self'; \
    script-src 'self' 'wasm-unsafe-eval'; \
    style-src 'self' 'unsafe-inline'; \
    img-src 'self' data: blob: https://github.com https://avatars.githubusercontent.com https://raw.githubusercontent.com; \
    media-src 'self'; \
    font-src 'self'; \
    connect-src 'self' ws: wss:; \
    frame-ancestors 'none'; \
    base-uri 'self'; \
    form-action 'self'; \
    object-src 'none'";

/// Middleware that adds security headers to all responses.
pub(super) async fn security_headers(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    // The plugin page route sets its own frame and content policy.
    headers
        .entry("x-frame-options")
        .or_insert("DENY".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    headers
        .entry("content-security-policy")
        .or_insert(CSP.parse().unwrap());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::server::test_helpers::vecs;
    use crate::server::test_support;
    fn router_mutating_routes() -> std::collections::BTreeSet<(String, String)> {
        router_mutating_handlers()
            .into_iter()
            .map(|route| (route.method.to_owned(), route.path.to_owned()))
            .collect()
    }

    /// The audit trusts a conditional route only when its guard is one the router really
    /// uses; any other shape would let a future route pass for the wrong reason.
    #[test]
    fn route_conditions_accept_only_the_guards_the_router_uses() {
        let accepted = |text: &str| {
            let expression: syn::Expr = syn::parse_str(text).expect("a Rust expression");
            RouteAudit::condition(&expression)
        };
        for text in [
            "state.core_only",
            "state.mcp_config.enabled",
            "state.mcp_session_secret.is_some()",
            "state.mcp_config.enabled || state.mcp_session_secret.is_some()",
        ] {
            assert!(accepted(text), "{text}");
        }
        for text in [
            "state.anything()",
            "state.mcp_config.enabled()",
            "state.mcp_session_secret.is_some(true)",
            "state.mcp_session_secret.unwrap()",
            "state.core_only && state.mcp_config.enabled",
            "!state.core_only",
            "state.core_only || other",
            "other.is_some()",
        ] {
            assert!(!accepted(text), "{text}");
        }
    }

    #[test]
    fn mutation_scan_keeps_chained_methods_and_nested_layers() {
        let routes = mutating_routes(
            r#"
            use axum::Router;
            fn build_router() {
            use axum::routing::{delete, get, patch, post, put};
            Router::new()
            // .route("/comment", post(api::not_a_route))
            .route /* gap */ ("/first", get(api::read).post(api::write).layer(read_only.clone()))
            .route(
                "/second",
                patch(api::change).delete(api::remove).layer(limit(2)),
            )
            .route("/third", post(api::early).layer(read_only.clone()).patch(api::late))
            .route_service("/service", super::mcp::service(state.clone()))
            .route(
                "/spaced",
                axum::routing::post /* gap */ (api::spaced)
                    .layer(trace(".route(\"/string\", post(api::not_a_route))")),
            )
            }
        "#,
        );
        let observed: Vec<_> = routes
            .iter()
            .map(|route| {
                (
                    route.method,
                    route.path,
                    route.handler,
                    route.read_only_layer,
                )
            })
            .collect();
        assert_eq!(
            observed,
            vec![
                ("POST", "/first", "api::write", true),
                ("PATCH", "/second", "api::change", false),
                ("DELETE", "/second", "api::remove", false),
                ("POST", "/third", "api::early", false),
                ("PATCH", "/third", "api::late", false),
                (
                    "POST",
                    "/service",
                    "super::mcp::service(state.clone())",
                    false
                ),
                (
                    "PUT",
                    "/service",
                    "super::mcp::service(state.clone())",
                    false
                ),
                (
                    "PATCH",
                    "/service",
                    "super::mcp::service(state.clone())",
                    false
                ),
                (
                    "DELETE",
                    "/service",
                    "super::mcp::service(state.clone())",
                    false
                ),
                ("POST", "/spaced", "api::spaced", false),
            ]
        );
    }

    #[test]
    fn mutation_scan_rejects_opaque_method_routers() {
        for builder in [
            "any(api::write)",
            "axum::routing::any(api::write)",
            "on(MethodFilter::POST, api::write)",
            "axum::routing::on(axum::routing::MethodFilter::POST, api::write)",
            "get(api::read).on(MethodFilter::POST, api::write)",
            "post(api::known).any(api::hidden)",
            "get(api::read).merge(post(api::hidden))",
            "write_routes",
            "make_routes()",
            "make_routes(post(api::hidden))",
            "routes!()",
        ] {
            let source = format!(
                r#"
                use axum::Router;
                fn build_router() {{
                    use axum::routing::{{delete, get, patch, post, put}};
                    Router::new().route("/unclassified", {builder})
                }}
                "#
            );
            assert!(
                std::panic::catch_unwind(|| mutating_routes(&source)).is_err(),
                "accepted unaudited method router: {builder}"
            );
        }
    }

    #[test]
    fn mutation_scan_rejects_opaque_router_composition() {
        for (imports, router) in [
            (
                "delete, get, patch, post, put",
                "Router::new().route(\"/known\", post(api::write)).merge(other_router)",
            ),
            (
                "delete, get, patch, post, put",
                "Router::new().nest(\"/hidden\", other_router)",
            ),
            (
                "delete, get, patch, post, put",
                "Router::new().fallback(post(api::write))",
            ),
            (
                "delete, get, patch, post, put",
                "make_router().route(\"/hidden\", post(api::write))",
            ),
            (
                "delete, any as get, patch, post, put",
                "Router::new().route(\"/hidden\", get(api::write))",
            ),
            (
                "delete, get, patch, post, put",
                "let mut app = Router::new(); let read_only = { app = app.route(\"/hidden\", post(api::write)); axum::middleware::from_fn_with_state(state.clone(), api::read_only_gate) }; app",
            ),
        ] {
            let source = format!(
                r#"
                use axum::Router;
                fn build_router() {{
                    use axum::routing::{{{imports}}};
                    {router}
                }}
                "#
            );
            assert!(
                std::panic::catch_unwind(|| mutating_routes(&source)).is_err(),
                "accepted unaudited router: {router}"
            );
        }
    }

    #[test]
    fn only_the_mcp_login_callback_answers_without_credentials() {
        use axum::http::Method;
        assert_eq!(
            CREDENTIAL_FREE_ROUTES
                .iter()
                .map(|(method, path, _)| (*method, *path))
                .collect::<Vec<_>>(),
            vec![("GET", "/api/mcp/auth/callback")]
        );
        assert!(credential_free_route(&Method::GET, "/api/mcp/auth/callback").is_some());
        for (method, path) in [
            (Method::POST, "/api/mcp/auth/callback"),
            (Method::HEAD, "/api/mcp/auth/callback"),
            (Method::GET, "/api/mcp/auth/callback/"),
            (Method::GET, "/api/mcp/auth/callbacks"),
            (Method::GET, "/api/mcp/auth"),
            (Method::GET, "/API/mcp/auth/callback"),
        ] {
            assert!(
                credential_free_route(&method, path).is_none(),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn every_mutating_route_is_cityhall_classified() {
        let routed = router_mutating_routes();
        assert!(
            routed.len() > 60,
            "router scan found only {} mutating routes; parser likely broke",
            routed.len()
        );
        let classified: std::collections::BTreeSet<(String, String)> = CITYHALL_MUTATION_ALLOW
            .iter()
            .chain(CITYHALL_MUTATION_DENY.iter())
            .map(|(m, p)| ((*m).to_string(), (*p).to_string()))
            .collect();

        assert_eq!(
            classified.len(),
            CITYHALL_MUTATION_ALLOW.len() + CITYHALL_MUTATION_DENY.len(),
            "duplicate CityHall classification"
        );
        let mut failures = Vec::new();
        for route in routed.difference(&classified) {
            failures.push(format!(
                "{} {} is a mutating route but is in neither CITYHALL_MUTATION_ALLOW nor \
                 CITYHALL_MUTATION_DENY. Add it to the allow table if the CityHall client must \
                 reach it, else to the deny table.",
                route.0, route.1
            ));
        }
        for entry in classified.difference(&routed) {
            failures.push(format!(
                "{} {} is listed in a CityHall table but no router route matches it; remove the \
                 stale entry (path template or method changed?).",
                entry.0, entry.1
            ));
        }
        for a in CITYHALL_MUTATION_ALLOW {
            assert!(
                !CITYHALL_MUTATION_DENY.contains(a),
                "{} {} is in both CityHall allow and deny tables",
                a.0,
                a.1
            );
        }
        assert!(
            failures.is_empty(),
            "CityHall route classification is not exhaustive:\n{}",
            failures.join("\n")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn cityhall_blocks_terminal_stop_before_body_extraction() {
        use tower::ServiceExt;

        let _home = crate::session::test_support::isolate_app_dir();
        let state = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            Vec::new(),
            None,
            |state| state.cityhall_mode = true,
        );
        let response = test_support::build_router_for_test(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/sessions/missing/stop-terminal")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .extension(axum::extract::ConnectInfo(
                        crate::server::peer::ConnectionPeer::UnixOwner {
                            uid: nix::unistd::geteuid().as_raw(),
                        },
                    ))
                    .body(axum::body::Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
        assert_eq!(
            response.headers()[crate::daemon::ERROR_CODE_HEADER],
            "cityhall_mode"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn cityhall_reorder_preserves_native_rows_and_allows_structured_ordering() {
        use tower::ServiceExt;
        // A carry touches only its own row, so a native peer left behind does not refuse it;
        // headers it reorders are refused like a group move over the same sibling set.
        for (structured, native_peer, request, expected) in [
            (true, false, "carry", axum::http::StatusCode::OK),
            (false, true, "carry", axum::http::StatusCode::FORBIDDEN),
            (true, true, "carry", axum::http::StatusCode::OK),
            (false, true, "group", axum::http::StatusCode::FORBIDDEN),
            (true, true, "headers", axum::http::StatusCode::FORBIDDEN),
        ] {
            let _home = crate::session::test_support::isolate_app_dir();
            let mut a = crate::session::Instance::new("first", "/tmp/first");
            let mut b = crate::session::Instance::new("second", "/tmp/second");
            // A structured peer at the destination would rank the carry in the shared order.
            let mut c = crate::session::Instance::new("third", "/tmp/third");
            for row in [&mut a, &mut b, &mut c] {
                row.source_profile = "default".into();
                row.group_path = "work".into();
                row.status = crate::session::Status::Stopped;
            }
            c.group_path = String::new();
            c.view = crate::session::View::Structured;
            if !native_peer {
                a.view = crate::session::View::Structured;
            }
            if structured {
                b.view = crate::session::View::Structured;
            }
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    *rows = vec![a.clone(), b.clone(), c.clone()];
                    Ok(())
                })
                .unwrap();
            let before = std::fs::read(storage.sessions_path()).unwrap();
            let state = test_support::build_test_app_state_with_policy_configured(
                vec![a.clone(), b.clone(), c.clone()],
                vec!["localhost".into()],
                Vec::new(),
                None,
                |state| state.cityhall_mode = true,
            );
            test_support::refresh_canonical_metadata_for_test(&state).await;
            let body = match request {
                "group" => {
                    serde_json::json!({"target":"group","group":{"profile":"default","path":"work"},"direction":"up"})
                }
                "headers" => {
                    serde_json::json!({"target":"session","id":c.id,"profile":"default","source_group":"","headers":["work"],"direction":"up"})
                }
                _ => {
                    serde_json::json!({"target":"session","id":b.id,"profile":"default","source_group":"work","destination":"","direction":"up"})
                }
            };
            let response = test_support::build_router_for_test(state)
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/reorder")
                        .header("host", "localhost")
                        .header("content-type", "application/json")
                        .extension(axum::extract::ConnectInfo(
                            "127.0.0.1:5555".parse::<std::net::SocketAddr>().unwrap(),
                        ))
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                status,
                expected,
                "structured={structured}, native_peer={native_peer}, {request}: {}",
                String::from_utf8_lossy(&bytes)
            );
            if expected == axum::http::StatusCode::OK {
                let rows = storage.load().unwrap();
                let group_of = |id: &str| {
                    rows.iter()
                        .find(|row| row.id == id)
                        .map(|row| row.group_path.clone())
                };
                assert_eq!(group_of(&b.id).as_deref(), Some(""), "the carry landed");
                assert_eq!(group_of(&a.id).as_deref(), Some("work"));
                assert!(
                    !crate::session::get_app_dir()
                        .unwrap()
                        .join("workspace-ordering.json")
                        .exists(),
                    "CityHall cannot write the shared order"
                );
            } else {
                assert_eq!(std::fs::read(storage.sessions_path()).unwrap(), before);
            }
        }
    }

    #[test]
    fn strip_host_port_variants() {
        assert_eq!(strip_host_port("localhost:8080"), "localhost");
        assert_eq!(strip_host_port("localhost"), "localhost");
        assert_eq!(strip_host_port("127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(strip_host_port("[::1]:8080"), "::1");
        assert_eq!(strip_host_port("[::1]"), "::1");
        assert_eq!(strip_host_port("::1"), "::1");
        assert_eq!(strip_host_port("example.com"), "example.com");
    }

    #[test]
    fn authority_from_url_keeps_the_port() {
        for (url, want) in [
            ("https://x.trycloudflare.com", Some("x.trycloudflare.com")),
            ("https://foo.ts.net/path?x=1", Some("foo.ts.net")),
            ("https://Foo.TS.net", Some("foo.ts.net")),
            (
                "https://node.ts.net:8443/?token=t",
                Some("node.ts.net:8443"),
            ),
            ("", None),
        ] {
            assert_eq!(authority_from_url(url).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn host_in_allowlist_passes() {
        assert_eq!(
            evaluate_access(Some("localhost"), None, &vecs(&["localhost"]), &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn host_not_in_allowlist_403() {
        assert_eq!(
            evaluate_access(Some("evil.com"), None, &vecs(&["localhost"]), &[]),
            AccessDecision::DenyHost
        );
    }

    #[test]
    fn host_port_stripped_before_match() {
        assert_eq!(
            evaluate_access(Some("localhost:8080"), None, &vecs(&["localhost"]), &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn host_ipv6_bracketed_port_stripped() {
        assert_eq!(
            evaluate_access(Some("[::1]:8080"), None, &vecs(&["::1"]), &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn host_match_is_case_insensitive() {
        assert_eq!(
            evaluate_access(Some("LOCALHOST"), None, &vecs(&["localhost"]), &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn missing_host_denied() {
        assert_eq!(
            evaluate_access(None, None, &vecs(&["localhost"]), &[]),
            AccessDecision::DenyMissingHost
        );
    }

    #[test]
    fn origin_absent_is_exempt() {
        assert_eq!(
            evaluate_access(
                Some("localhost"),
                None,
                &vecs(&["localhost"]),
                &vecs(&["http://localhost:8080"])
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn origin_in_allowlist_passes() {
        assert_eq!(
            evaluate_access(
                Some("localhost"),
                Some("http://localhost:8080"),
                &vecs(&["localhost"]),
                &vecs(&["http://localhost:8080"])
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn origin_not_in_allowlist_403() {
        assert_eq!(
            evaluate_access(
                Some("localhost"),
                Some("https://evil.com"),
                &vecs(&["localhost"]),
                &vecs(&["http://localhost:8080"])
            ),
            AccessDecision::DenyOrigin
        );
    }

    #[test]
    fn origin_match_is_case_insensitive() {
        assert_eq!(
            evaluate_access(
                Some("localhost"),
                Some("https://X.TryCloudflare.com"),
                &vecs(&["localhost"]),
                &vecs(&["https://x.trycloudflare.com"])
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn null_origin_is_denied() {
        assert_eq!(
            evaluate_access(
                Some("localhost"),
                Some("null"),
                &vecs(&["localhost"]),
                &vecs(&["http://localhost:8080"])
            ),
            AccessDecision::DenyOrigin
        );
    }

    #[test]
    fn userinfo_host_is_denied() {
        assert_eq!(
            evaluate_access(Some("user@localhost"), None, &vecs(&["localhost"]), &[]),
            AccessDecision::DenyHost
        );
    }

    #[test]
    fn wildcard_bind_defaults_to_localhost_trio() {
        let (h, _o) = resolve_access_policy("0.0.0.0", 8080, &[], &[], None);
        // The static allowlist is still just the trio; a wildcard bind adds no
        // routable *name*. A HOSTNAME is still denied without --allowed-host.
        assert_eq!(h, vecs(&["localhost", "127.0.0.1", "::1"]));
        assert_eq!(
            evaluate_access(Some("my-box.local"), None, &h, &[]),
            AccessDecision::DenyHost
        );
        // But a LAN IP literal is trusted unconditionally (Pattern A: an IP
        // cannot be DNS-rebound), so by-IP access works with no flag.
        assert_eq!(
            evaluate_access(Some("192.168.1.5"), None, &h, &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn is_trusted_ip_literal_accepts_routable_rejects_special() {
        for good in [
            "127.0.0.1",
            "192.168.1.5",
            "10.0.0.9",
            "100.68.123.45", // tailnet CGNAT
            "::1",
            "2001:db8::1",
            "fd00::1",            // ULA
            "::ffff:192.168.1.5", // IPv4-mapped routable: canonicalized, then trusted
        ] {
            assert!(is_trusted_ip_literal(good), "{good} should be trusted");
        }
        for bad in [
            "0.0.0.0",
            "::",
            "169.254.169.254", // cloud metadata (v4 link-local)
            "fe80::1",         // v6 link-local
            "224.0.0.1",       // multicast
            "ff02::1",
            "::ffff:169.254.169.254", // IPv4-mapped metadata: canonicalized, then excluded
            "::ffff:0.0.0.0",         // IPv4-mapped unspecified
            "::ffff:224.0.0.1",       // IPv4-mapped multicast
            "example.com",
            "my-box",
            "",
        ] {
            assert!(!is_trusted_ip_literal(bad), "{bad} must not be trusted");
        }
    }

    #[test]
    fn is_untrusted_ip_literal_flags_only_excluded_literals() {
        for excluded in [
            "0.0.0.0",
            "::",
            "169.254.169.254",
            "fe80::1",
            "224.0.0.1",
            "ff02::1",
            "::ffff:169.254.169.254",
        ] {
            assert!(
                is_untrusted_ip_literal(excluded),
                "{excluded} is an IP literal the gate excludes"
            );
        }
        // Routable/loopback literals pass, and hostnames are not IP literals at
        // all, so both must clear the validators.
        for allowed in [
            "127.0.0.1",
            "::1",
            "192.168.1.5",
            "100.68.123.45",
            "2001:db8::1",
            "aoe.example.com",
            "my-box",
            "",
        ] {
            assert!(
                !is_untrusted_ip_literal(allowed),
                "{allowed} must not be flagged as an untrusted IP literal"
            );
        }
    }

    #[test]
    fn ip_literal_host_allowed_without_flag() {
        let allow = vecs(&["localhost"]);
        assert_eq!(
            evaluate_access(Some("192.168.1.5:8080"), None, &allow, &[]),
            AccessDecision::Allow
        );
        assert_eq!(
            evaluate_access(Some("[2001:db8::5]:8080"), None, &allow, &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn ip_literal_origin_requires_same_host_authority() {
        let allow = vecs(&["localhost"]);
        for (host, origin) in [
            ("192.168.1.5:8080", "http://192.168.1.5:8080"),
            ("[2001:db8::5]:8080", "http://[2001:db8::5]:8080"),
        ] {
            assert_eq!(
                evaluate_access(Some(host), Some(origin), &allow, &[]),
                AccessDecision::Allow
            );
        }
        for (host, origin) in [
            ("192.168.1.5:8080", "http://192.168.1.6:8080"),
            ("192.168.1.5:8080", "http://192.168.1.5:9090"),
            ("192.168.1.5:8080", "https://192.168.1.5:8080"),
            ("192.168.1.5", "http://192.168.1.5:8080"),
            ("[2001:db8::5]:8080", "http://[2001:db8::6]:8080"),
        ] {
            assert_eq!(
                evaluate_access(Some(host), Some(origin), &allow, &[]),
                AccessDecision::DenyOrigin,
                "host {host}, origin {origin}"
            );
        }
    }

    #[test]
    fn same_authority_normalizes_default_ports_and_ipv6() {
        let allow = vecs(&["example.com", "::1"]);
        for (host, origin) in [
            ("example.com", "https://example.com:443"),
            ("example.com:80", "http://example.com"),
            ("[::1]", "http://[::1]:80"),
            ("[::1]:8080", "http://[::1]:8080"),
        ] {
            assert_eq!(
                evaluate_access(Some(host), Some(origin), &allow, &[]),
                AccessDecision::Allow,
                "host {host}, origin {origin}"
            );
        }
    }

    #[test]
    fn excluded_ip_literals_still_denied() {
        let allow = vecs(&["localhost"]);
        for bad in ["0.0.0.0", "169.254.169.254", "fe80::1"] {
            assert_eq!(
                evaluate_access(Some(bad), None, &allow, &[]),
                AccessDecision::DenyHost,
                "{bad}"
            );
        }
        // An unlisted hostname origin must not slip through the IP exemption.
        assert_eq!(
            evaluate_access(
                Some("192.168.1.5"),
                Some("https://evil.com"),
                &allow,
                &vecs(&["http://localhost:8080"])
            ),
            AccessDecision::DenyOrigin
        );
    }

    #[test]
    fn concrete_bind_host_is_allowed() {
        let (h, o) = resolve_access_policy("192.168.1.5", 8080, &[], &[], None);
        assert!(h.contains(&"192.168.1.5".to_string()));
        assert!(o.contains(&"http://192.168.1.5:8080".to_string()));
    }

    #[test]
    fn explicit_host_flag_extends_allowlist() {
        let (h, o) = resolve_access_policy("0.0.0.0", 8080, &vecs(&["aoe.example.com"]), &[], None);
        assert!(h.contains(&"aoe.example.com".to_string()));
        assert!(o.contains(&"https://aoe.example.com".to_string()));
        assert!(o.contains(&"https://aoe.example.com:8080".to_string()));
    }

    #[test]
    fn remote_tunnel_host_auto_injected() {
        let (h, _o) =
            resolve_access_policy("127.0.0.1", 8080, &[], &[], Some("x.trycloudflare.com"));
        assert!(h.contains(&"x.trycloudflare.com".to_string()));
        assert_eq!(
            evaluate_access(Some("x.trycloudflare.com"), None, &h, &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn a_tunnel_on_another_port_allows_only_that_origin() {
        let (h, o) = resolve_access_policy("127.0.0.1", 8081, &[], &[], Some("node.ts.net:8443"));
        // (Origin, decision)
        for (origin, want) in [
            ("https://node.ts.net:8443", AccessDecision::Allow),
            ("https://node.ts.net", AccessDecision::DenyOrigin),
            ("https://node.ts.net:443", AccessDecision::DenyOrigin),
        ] {
            assert_eq!(
                evaluate_access(Some("node.ts.net:8443"), Some(origin), &h, &o),
                want,
                "{origin}"
            );
        }
    }

    #[test]
    fn tunnel_origin_auto_injected() {
        let (h, o) =
            resolve_access_policy("127.0.0.1", 8080, &[], &[], Some("x.trycloudflare.com"));
        assert!(o.contains(&"https://x.trycloudflare.com".to_string()));
        assert_eq!(
            evaluate_access(
                Some("x.trycloudflare.com"),
                Some("https://x.trycloudflare.com"),
                &h,
                &o
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn tailscale_host_auto_injected() {
        let (h, o) =
            resolve_access_policy("127.0.0.1", 8080, &[], &[], Some("host.tailnet.ts.net"));
        assert!(h.contains(&"host.tailnet.ts.net".to_string()));
        assert!(o.contains(&"https://host.tailnet.ts.net".to_string()));
    }

    #[test]
    fn explicit_origin_flag_normalized() {
        let (_h, o) = resolve_access_policy(
            "127.0.0.1",
            8080,
            &[],
            &vecs(&[
                "https://aoe.example.com:8443",
                "https://trail.example.com/",
                "https://std.example.com:443",
            ]),
            None,
        );
        assert!(o.contains(&"https://aoe.example.com:8443".to_string()));
        assert!(o.contains(&"https://trail.example.com".to_string()));
        assert!(!o.contains(&"https://trail.example.com/".to_string()));
        assert!(o.contains(&"https://std.example.com".to_string()));
    }

    #[test]
    fn norm_origin_canonicalizes_to_browser_form() {
        assert_eq!(norm_origin("https://x/"), "https://x");
        assert_eq!(norm_origin("https://x:443"), "https://x");
        assert_eq!(norm_origin("http://x:80"), "http://x");
        assert_eq!(norm_origin("https://x:8443"), "https://x:8443");
        assert_eq!(norm_origin("http://x:443"), "http://x:443");
        assert_eq!(norm_origin("HTTPS://X"), "https://x");
        assert_eq!(norm_origin("https://[::1]:443"), "https://[::1]");
    }

    #[test]
    fn norm_origin_strips_trailing_fqdn_dot() {
        assert_eq!(norm_origin("https://example.com."), "https://example.com");
        assert_eq!(
            norm_origin("https://example.com.:443"),
            "https://example.com"
        );
        assert_eq!(norm_origin("http://example.com.:80"), "http://example.com");
        assert_eq!(
            norm_origin("https://example.com.:8443"),
            "https://example.com:8443"
        );
        // Symmetric with the Host gate.
        assert_eq!(
            norm_origin("https://example.com."),
            format!("https://{}", norm_host("example.com."))
        );
    }

    #[test]
    fn origin_default_port_matches_portless_allowlist() {
        let (_h, o) =
            resolve_access_policy("127.0.0.1", 8080, &vecs(&["proxy.example.com"]), &[], None);
        assert_eq!(
            evaluate_access(
                Some("proxy.example.com"),
                Some("https://proxy.example.com:443"),
                &vecs(&["proxy.example.com"]),
                &o
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn norm_host_strips_trailing_dot() {
        assert_eq!(norm_host("example.com."), "example.com");
        assert_eq!(norm_host("example.com.:8080"), "example.com");
        assert_eq!(norm_host("[::1]:8080"), "::1");
    }

    #[test]
    fn trailing_dot_host_matches_allowlist() {
        let (h, _o) =
            resolve_access_policy("0.0.0.0", 8080, &vecs(&["aoe.example.com."]), &[], None);
        assert!(h.contains(&"aoe.example.com".to_string()));
        assert_eq!(
            evaluate_access(Some("aoe.example.com."), None, &h, &[]),
            AccessDecision::Allow
        );
    }

    #[test]
    fn trailing_dot_origin_matches_allowlist() {
        let (h, o) = resolve_access_policy("0.0.0.0", 8080, &vecs(&["aoe.example.com"]), &[], None);
        assert_eq!(
            evaluate_access(
                Some("aoe.example.com."),
                Some("https://aoe.example.com."),
                &h,
                &o
            ),
            AccessDecision::Allow
        );
    }

    #[test]
    fn wildcard_bind_ipv6_forms_default_to_trio() {
        for wild in ["::", "[::]"] {
            let (h, _o) = resolve_access_policy(wild, 8080, &[], &[], None);
            assert_eq!(
                h,
                vecs(&["localhost", "127.0.0.1", "::1"]),
                "wildcard {wild}"
            );
        }
    }

    #[test]
    fn sandbox_url_needs_a_wildcard_bind_and_the_allowed_host() {
        use crate::session::mcp::daemon_endpoint::{sandbox_url_for, SANDBOX_HOST};
        use std::net::SocketAddr;

        let none: &[&str] = &[];
        // (bind host, bound addr, extra allowed hosts, expected)
        let cases: [(&str, &str, &[&str], Option<&str>); 13] = [
            ("127.0.0.1", "127.0.0.1:8080", &[SANDBOX_HOST], None),
            ("::1", "[::1]:8080", &[SANDBOX_HOST], None),
            ("::", "[::ffff:127.0.0.1]:8080", &[SANDBOX_HOST], None),
            ("0.0.0.0", "0.0.0.0:8081", &[SANDBOX_HOST], Some("8081")),
            ("::", "[::]:9000", &[SANDBOX_HOST], Some("9000")),
            // A specific interface does not accept connections on the container gateway
            // address `host.containers.internal` resolves to, so only a wildcard bind
            // gets a URL.
            ("192.0.2.7", "192.0.2.7:80", &[SANDBOX_HOST], None),
            ("2001:db8::7", "[2001:db8::7]:80", &[SANDBOX_HOST], None),
            ("0.0.0.0", "0.0.0.0:8081", none, None),
            ("192.0.2.7", "192.0.2.7:80", &["example.test"], None),
            (
                "0.0.0.0",
                "0.0.0.0:8081",
                &["Host.Containers.Internal"],
                Some("8081"),
            ),
            (
                "0.0.0.0",
                "0.0.0.0:8081",
                &["host.containers.internal."],
                Some("8081"),
            ),
            (
                "0.0.0.0",
                "0.0.0.0:8081",
                &["host.containers.internal:8081"],
                Some("8081"),
            ),
            (
                "0.0.0.0",
                "0.0.0.0:8081",
                &["host.containers.internal.evil"],
                None,
            ),
        ];
        for (bind, addr, extra, want) in cases {
            let extra: Vec<String> = extra.iter().map(|h| h.to_string()).collect();
            let addr: SocketAddr = addr.parse().unwrap();
            let (hosts, _) = resolve_access_policy(bind, addr.port(), &extra, &[], None);
            let want = want.map(|port| format!("http://{SANDBOX_HOST}:{port}"));
            assert_eq!(
                sandbox_url_for(addr, &hosts, true),
                want,
                "{bind} {addr} {extra:?}"
            );
            assert_eq!(
                sandbox_url_for(addr, &hosts, false),
                None,
                "{bind} {addr} {extra:?}: the plaintext gate rejects a sandbox peer"
            );
        }
    }

    #[tokio::test]
    async fn access_policy_rejects_unlisted_host_at_router() {
        use tower::ServiceExt;
        let state = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vecs(&["localhost"]),
            vecs(&["http://localhost:8080"]),
            None,
        );
        let app = test_support::build_router_for_test(state);
        let req = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "evil.com")
            .extension(axum::extract::ConnectInfo(
                "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn access_policy_rejects_cross_authority_ip_origin_at_router() {
        use tower::ServiceExt;
        let state = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vecs(&["localhost", "192.168.1.5"]),
            vecs(&["http://192.168.1.5:8080"]),
            None,
        );
        let app = test_support::build_router_for_test(state);
        let mut req = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "192.168.1.5:8080")
            .header("origin", "http://192.168.1.6:8080")
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut().insert(axum::extract::ConnectInfo(
            "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn access_policy_runs_before_auth() {
        use tower::ServiceExt;
        let remote: std::net::SocketAddr = "203.0.113.7:5555".parse().unwrap();
        let make_state = || {
            test_support::build_test_app_state_with_policy(
                Vec::new(),
                vecs(&["localhost"]),
                vecs(&["http://localhost:8080"]),
                Some("secret-token".to_string()),
            )
        };

        let app = test_support::build_router_for_test(make_state());
        let mut bad = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "evil.com")
            .body(axum::body::Body::empty())
            .unwrap();
        bad.extensions_mut()
            .insert(axum::extract::ConnectInfo(remote));
        let resp = app.oneshot(bad).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "an unlisted Host must 403 before auth can 401"
        );

        let app = test_support::build_router_for_test(make_state());
        let mut good = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "localhost")
            .header("authorization", "Bearer secret-token")
            .body(axum::body::Body::empty())
            .unwrap();
        good.extensions_mut()
            .insert(axum::extract::ConnectInfo(remote));
        let resp = app.oneshot(good).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "a listed Host over plain HTTP reaches auth and the handler"
        );
    }

    #[tokio::test]
    async fn plain_http_off_host_reaches_auth_without_tls_gate() {
        use axum::http::StatusCode;
        use tower::ServiceExt;
        for (peer, proto) in [
            ("127.0.0.1:5555", None),
            ("127.0.0.1:5555", Some("http")),
            ("203.0.113.7:5555", None),
            ("203.0.113.7:5555", Some("http")),
            ("203.0.113.7:5555", Some("https")),
        ] {
            let state = test_support::build_test_app_state_with_policy_configured(
                Vec::new(),
                vecs(&["localhost"]),
                Vec::new(),
                None,
                |state| state.behind_tunnel = true,
            );
            let mut request = axum::http::Request::builder()
                .uri("/api/login/status")
                .header("host", "localhost");
            if let Some(proto) = proto {
                request = request.header("x-forwarded-proto", proto);
            }
            let mut request = request.body(axum::body::Body::empty()).unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                peer.parse::<std::net::SocketAddr>().unwrap(),
            ));
            let response = test_support::build_router_for_test(state)
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "{peer} with {proto:?} must not be gated by transport"
            );
        }
    }

    #[tokio::test]
    async fn denied_body_is_generic_for_host_and_origin() {
        use tower::ServiceExt;
        async fn body_of(resp: axum::response::Response) -> String {
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
        let make_state = || {
            test_support::build_test_app_state_with_policy(
                Vec::new(),
                vecs(&["localhost"]),
                vecs(&["http://localhost:8080"]),
                None,
            )
        };

        let app = test_support::build_router_for_test(make_state());
        let host_deny = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "evil.com")
            .extension(axum::extract::ConnectInfo(
                "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(axum::body::Body::empty())
            .unwrap();
        let host_body = body_of(app.oneshot(host_deny).await.unwrap()).await;

        let app = test_support::build_router_for_test(make_state());
        let origin_deny = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "localhost")
            .header("origin", "https://evil.com")
            .extension(axum::extract::ConnectInfo(
                "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(axum::body::Body::empty())
            .unwrap();
        let origin_body = body_of(app.oneshot(origin_deny).await.unwrap()).await;

        assert!(!host_body.contains("evil.com"));
        assert_eq!(
            host_body, origin_body,
            "both deny reasons must return an identical, non-leaking body"
        );
    }

    #[tokio::test]
    async fn listed_origin_passes_gate_to_auth() {
        use tower::ServiceExt;
        let remote: std::net::SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let state = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vecs(&["localhost"]),
            vecs(&["http://localhost:8080"]),
            Some("secret-token".to_string()),
            |state| state.behind_tunnel = true,
        );
        let app = test_support::build_router_for_test(state);
        let mut req = axum::http::Request::builder()
            .uri("/api/sessions")
            .header("host", "localhost")
            .header("origin", "http://localhost:8080")
            .header("x-forwarded-proto", "https")
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(remote));
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "a listed Origin must pass the gate and reach auth"
        );
    }

    #[tokio::test]
    async fn access_policy_authority_fallback_allows_listed() {
        use tower::ServiceExt;
        let remote: std::net::SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let state = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vecs(&["x.trycloudflare.com"]),
            Vec::new(),
            Some("secret-token".to_string()),
            |state| state.behind_tunnel = true,
        );
        let app = test_support::build_router_for_test(state);
        // Absolute-form URI + no Host header: access_policy falls back to
        // request.uri().authority() (the HTTP/2 :authority path).
        let mut req = axum::http::Request::builder()
            .uri("http://x.trycloudflare.com/api/sessions")
            .header("x-forwarded-proto", "https")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(req.headers().get(axum::http::header::HOST).is_none());
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(remote));
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "an :authority in the allowlist passes the gate and reaches auth"
        );
    }

    #[tokio::test]
    async fn access_policy_authority_fallback_rejects_unlisted() {
        use tower::ServiceExt;
        let state = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vecs(&["localhost"]),
            Vec::new(),
            None,
        );
        let app = test_support::build_router_for_test(state);
        let req = axum::http::Request::builder()
            .uri("http://evil.trycloudflare.com/api/sessions")
            .extension(axum::extract::ConnectInfo(
                "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
            ))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
    }

    #[test]
    fn csp_parses_as_valid_header_value() {
        // Catches typos that would make the header unparseable.
        // security_headers() calls `.parse().unwrap()` at request time;
        // this test surfaces any regression at `cargo test` time instead.
        let parsed: axum::http::HeaderValue = CSP.parse().expect("CSP must parse");
        let rendered = parsed.to_str().expect("CSP must be ASCII");
        // Spot-check load-bearing directives so a future edit that
        // accidentally drops one fails loudly.
        for needle in [
            "default-src 'self'",
            "script-src 'self' 'wasm-unsafe-eval'",
            "img-src 'self' data: blob: https://github.com https://avatars.githubusercontent.com https://raw.githubusercontent.com",
            "media-src 'self';",
            "connect-src 'self' ws: wss:",
            "frame-ancestors 'none'",
        ] {
            assert!(
                rendered.contains(needle),
                "CSP is missing required directive fragment `{needle}`"
            );
        }
    }

    #[derive(PartialEq)]
    enum Elevation {
        Elevated,
        NotElevated,
        Unexercised(&'static str),
    }

    const MCP_PROTOCOL: &str =
        "MCP protocol service with its own auth, mounted only when MCP is enabled";
    const MCP_OAUTH_PROXY: &str =
        "MCP login proxy, opened only by a session's derived OAuth proxy credential";

    /// Every mutating route and whether an authenticated, unelevated browser session is
    /// refused with `elevation_required`. Gates: `requires_elevation` (profiles, passkeys,
    /// device sessions), `ElevatedMutationGuard` (MCP, skills, CityHall apply),
    /// `plugins::mutation_gate` (plugin lifecycle, sandbox login) and handler-side
    /// `handler_elevated`. Mixed routes are `Elevated` with a body that trips the gate:
    /// `PATCH /api/settings` (machine-wide leaves only), `POST /api/projects` and
    /// `PATCH /api/projects/{name}` (plugin settings or `mcp_access` only; so does a create that
    /// sets or shadows `mcp_access`) and
    /// `PATCH /api/profiles/{name}/settings` (elevation-only leaves such as `worktree.enabled`)
    /// and `POST /api/sessions` (a non-inherit `mcp_access` only).
    /// `DELETE /api/projects/{name}` elevates only for stored plugin settings or `mcp_access`, so an empty
    /// request is `NotElevated`.
    const ELEVATION_ROUTES: &[(&str, &str, Elevation, &str)] = &[
        ("POST", "/api/acp/quickstart", Elevation::NotElevated, "{}"),
        ("POST", "/api/app-state/dismiss-update", Elevation::NotElevated, "{}"),
        ("POST", "/api/app-state/tip-seen", Elevation::NotElevated, "{}"),
        ("POST", "/api/app-state/volume-ignores-globs-acknowledged", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/app-state/web-ui-state", Elevation::NotElevated, "{}"),
        ("POST", "/api/cityhall/apply", Elevation::Elevated, "{}"),
        ("POST", "/api/client-log", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/default-profile", Elevation::Elevated, "{}"),
        ("POST", "/api/hooks/approve", Elevation::Elevated, "{}"),
        ("DELETE", "/mcp", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("DELETE", "/mcp/plugins/{plugin}/{server}", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("PATCH", "/mcp", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("PATCH", "/mcp/plugins/{plugin}/{server}", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("POST", "/mcp", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("POST", "/mcp/plugins/{plugin}/{server}", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("PUT", "/mcp", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("PUT", "/mcp/plugins/{plugin}/{server}", Elevation::Unexercised(MCP_PROTOCOL), "{}"),
        ("DELETE", "/mcp/oauth/{key_id}", Elevation::Unexercised(MCP_OAUTH_PROXY), "{}"),
        ("PATCH", "/mcp/oauth/{key_id}", Elevation::Unexercised(MCP_OAUTH_PROXY), "{}"),
        ("POST", "/mcp/oauth/{key_id}", Elevation::Unexercised(MCP_OAUTH_PROXY), "{}"),
        ("PUT", "/mcp/oauth/{key_id}", Elevation::Unexercised(MCP_OAUTH_PROXY), "{}"),
        ("DELETE", "/api/groups", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/groups", Elevation::NotElevated, "{}"),
        ("POST", "/api/groups", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/groups/collapse", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/log-level", Elevation::NotElevated, "{}"),
        ("POST", "/api/login", Elevation::NotElevated, "{}"),
        ("POST", "/api/login/elevate", Elevation::NotElevated, "{}"),
        ("POST", "/api/login/logout-all", Elevation::Elevated, "{}"),
        ("POST", "/api/login/passkey/finish", Elevation::NotElevated, "{}"),
        ("POST", "/api/login/passkey/start", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/login/sessions/{id}", Elevation::Elevated, "{}"),
        ("POST", "/api/logout", Elevation::Unexercised("revokes the session under test"), "{}"),
        ("DELETE", "/api/mcp/auth/attempts/{attempt_id}", Elevation::Elevated, "{}"),
        ("POST", "/api/mcp/auth/complete", Elevation::Elevated, "{}"),
        ("POST", "/api/mcp/auth/start", Elevation::Elevated, "{}"),
        ("DELETE", "/api/mcp/auth/{id}", Elevation::Elevated, "{}"),
        ("POST", "/api/mcp/servers", Elevation::Elevated, "{}"),
        ("DELETE", "/api/mcp/servers/{name}", Elevation::Elevated, "{}"),
        ("PUT", "/api/mcp/servers/{name}", Elevation::Elevated, "{}"),
        ("POST", "/api/mcp/servers/{name}/drop", Elevation::NotElevated, "{}"),
        ("POST", "/api/mcp/servers/{name}/keep", Elevation::NotElevated, "{}"),
        ("POST", "/api/mcp/servers/{name}/resolve", Elevation::NotElevated, "{}"),
        ("PUT", "/api/mcp/toggles/{layer}", Elevation::Elevated, "{}"),
        ("POST", "/api/passkeys/register/finish", Elevation::Elevated, "{}"),
        ("POST", "/api/passkeys/register/start", Elevation::Elevated, "{}"),
        ("DELETE", "/api/passkeys/{id}", Elevation::Elevated, "{}"),
        (
            "POST",
            "/api/plugins/agent-extensions/decision",
            Elevation::Elevated,
            "{\"plugin_id\":\"p\",\"plugin_version\":\"1\",\"tool\":\"claude\",\"profile\":\"default\",\"action\":\"skip\"}",
        ),
        ("POST", "/api/plugins/commands/{fqid}/invoke", Elevation::NotElevated, "{}"),
        ("POST", "/api/plugins/install", Elevation::Elevated, "{\"source\":\"s\",\"expected_fingerprint\":\"f\"}"),
        ("POST", "/api/plugins/install/preview", Elevation::NotElevated, "{}"),
        ("POST", "/api/plugins/{id}/action", Elevation::NotElevated, "{}"),
        ("POST", "/api/plugins/{id}/enabled", Elevation::Elevated, "{\"enabled\":true}"),
        ("POST", "/api/plugins/{id}/pages/{page_id}/ticket", Elevation::NotElevated, "{}"),
        ("POST", "/api/plugins/{id}/provider-calls/{name}", Elevation::NotElevated, "{}"),
        ("POST", "/api/plugins/{id}/settings/options/resolve", Elevation::NotElevated, "{}"),
        ("POST", "/api/plugins/{id}/uninstall", Elevation::Elevated, "{}"),
        ("POST", "/api/plugins/{id}/update/apply", Elevation::Elevated, "{}"),
        ("POST", "/api/plugins/{id}/update/dismiss", Elevation::Elevated, "{\"fingerprint\":\"f\"}"),
        ("POST", "/api/plugins/{id}/worker/restart", Elevation::Elevated, "{}"),
        ("POST", "/api/presence", Elevation::NotElevated, "{}"),
        ("POST", "/api/profiles", Elevation::Elevated, "{}"),
        ("DELETE", "/api/profiles/{name}", Elevation::Elevated, "{}"),
        ("PUT", "/api/profiles/{name}/acp-defaults/{agent}/model", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/profiles/{name}/rename", Elevation::Elevated, "{}"),
        ("PATCH", "/api/profiles/{name}/settings", Elevation::Elevated, "{\"worktree\":{\"enabled\":true}}"),
        ("POST", "/api/projects", Elevation::Elevated, "{\"profile\":\"default\",\"scope\":\"global\",\"path\":\"/\",\"overrides\":{\"plugin_settings\":{\"a.b\":{\"c\":1}}}}"),
        ("DELETE", "/api/projects/{name}", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/projects/{name}", Elevation::Elevated, "{\"overrides\":{\"plugin_settings\":{\"a.b\":{\"c\":1}}}}"),
        ("POST", "/api/push/subscribe", Elevation::NotElevated, "{}"),
        ("POST", "/api/push/test", Elevation::NotElevated, "{}"),
        ("POST", "/api/push/unsubscribe", Elevation::NotElevated, "{}"),
        ("POST", "/api/reorder", Elevation::NotElevated, "{}"),
        ("POST", "/api/sandbox/image-dismiss", Elevation::NotElevated, "{}"),
        ("POST", "/api/sandbox/image-pull", Elevation::NotElevated, "{}"),
        ("POST", "/api/sandbox/image-pull/cancel", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/sandbox/login", Elevation::Elevated, "{}"),
        ("POST", "/api/sandbox/login", Elevation::Elevated, "{}"),
        ("DELETE", "/api/sandbox/login/{login_id}", Elevation::Elevated, "{}"),
        ("POST", "/api/sandbox/login/{login_id}/code", Elevation::Elevated, "{\"code\":\"c\"}"),
        (
            "POST",
            "/api/sessions",
            Elevation::Elevated,
            r#"{"path":"/tmp","tool":"claude","mcp_access":"full"}"#,
        ),
        ("POST", "/api/sessions/creation-trust", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/empty-trash", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/sessions/{id}", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/access", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/sessions/{id}/acp", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/approvals/{nonce}", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/cancel", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/cancel/{if_turn_seq}", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/config-option", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/disable", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/elicitations/{nonce}", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/enable", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/force_end_turn", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/install-agent", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/mode", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/prompt", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/prompt/diff-comments", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/restart", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/spawn", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/subagents/{child_id}/cancel", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/switch-agent", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/acp/switch-provider", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/archive", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/auxiliary/stop", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/container-terminal", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/creation/cancel", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/diff-base", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/diff-base", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/ensure", Elevation::NotElevated, "{}"),
        ("PUT", "/api/sessions/{id}/file", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/group", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/ignored", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/mcp-access", Elevation::Elevated, "{}"),
        (
            "POST",
            "/api/sessions/{id}/access-request",
            Elevation::Elevated,
            r#"{"request_id":1,"accept":true}"#,
        ),
        ("DELETE", "/api/sessions/{id}/mcp-links/{peer}", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/notifications", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/paste-image", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/pin", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/projects", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/purge/abandon", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/queue", Elevation::NotElevated, r#"{"remove_ids":[]}"#),
        ("POST", "/api/sessions/{id}/queue", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/sessions/{id}/queue/{promptId}", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/queue/{promptId}", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/reclaim-ownership", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/recreate-container", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/restart", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/restore", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/send", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/smart-rename", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/snooze", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/start", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/stop", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/stop-terminal", Elevation::NotElevated, "{\"expected_profile\":\"default\"}"),
        ("POST", "/api/sessions/{id}/summarize", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/sessions/{id}/terminal", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/terminal", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/tools/ensure", Elevation::NotElevated, "{}"),
        ("POST", "/api/sessions/{id}/trash", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/unread", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sessions/{id}/worktree-name", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/settings", Elevation::Elevated, "{\"session\":{\"sidebar_position\":\"right\"}}"),
        ("PATCH", "/api/setup", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/sidebar-view", Elevation::NotElevated, "{}"),
        ("POST", "/api/skills", Elevation::Elevated, "{}"),
        ("POST", "/api/skills/sync", Elevation::Elevated, "{}"),
        ("DELETE", "/api/skills/{directory}", Elevation::Elevated, "{}"),
        ("PUT", "/api/skills/{directory}", Elevation::Elevated, "{}"),
        ("POST", "/api/skills/{source}/{directory}/adopt", Elevation::Elevated, "{}"),
        ("PUT", "/api/suggestions/auto-start", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/checks/run", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/dismiss", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/fix", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/suggestions/mappings", Elevation::NotElevated, "{}"),
        ("PUT", "/api/suggestions/mappings", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/suggestions/prefs", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/prepare", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/suggestions/presets", Elevation::NotElevated, "{}"),
        ("PUT", "/api/suggestions/presets", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/push", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/refresh", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/suggestions/sources", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/start", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/start-batch", Elevation::NotElevated, "{}"),
        ("POST", "/api/suggestions/undismiss", Elevation::NotElevated, "{}"),
        ("POST", "/api/telemetry/consent", Elevation::NotElevated, "{}"),
        ("POST", "/api/telemetry/feature-use", Elevation::NotElevated, "{}"),
        ("POST", "/api/telemetry/reset-id", Elevation::NotElevated, "{}"),
        ("POST", "/api/telemetry/seen", Elevation::NotElevated, "{}"),
        ("POST", "/api/telemetry/structured-interaction", Elevation::NotElevated, "{}"),
        ("PATCH", "/api/theme", Elevation::NotElevated, "{}"),
        ("POST", "/api/tips/show", Elevation::NotElevated, "{}"),
        ("PUT", "/api/workspace-ordering", Elevation::NotElevated, "{}"),
        ("DELETE", "/api/workspaces", Elevation::NotElevated, "{}"),
    ];

    #[test]
    fn every_mutating_route_has_an_elevation_classification() {
        let routed = router_mutating_routes();
        let classified: std::collections::BTreeSet<(String, String)> = ELEVATION_ROUTES
            .iter()
            .map(|(m, p, ..)| ((*m).to_string(), (*p).to_string()))
            .collect();
        assert_eq!(
            classified.len(),
            ELEVATION_ROUTES.len(),
            "duplicate elevation classification"
        );
        let mut failures = Vec::new();
        for route in routed.difference(&classified) {
            failures.push(format!(
                "{} {} is a mutating route missing from ELEVATION_ROUTES; read its handler and \
                 classify it.",
                route.0, route.1
            ));
        }
        for entry in classified.difference(&routed) {
            failures.push(format!(
                "{} {} is in ELEVATION_ROUTES but no router route matches it; remove the stale row.",
                entry.0, entry.1
            ));
        }
        assert!(
            failures.is_empty(),
            "elevation classification is not exhaustive:\n{}",
            failures.join("\n")
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn elevation_classification_holds_for_an_unelevated_session() {
        use axum::http::Request;
        use base64::Engine;
        use tower::ServiceExt;

        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let login_manager =
            std::sync::Arc::new(crate::server::login::LoginManager::new(Some("test")));
        let binding = [0x42; 32];
        let session = login_manager
            .create_session(&binding, "127.0.0.1", "elevation-table")
            .await;
        assert!(!login_manager.is_elevated(&session).await);
        let binding_header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding);
        let state = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            vec!["http://localhost:8080".into()],
            None,
            |state| state.login_manager = login_manager.clone(),
        );
        let epoch = state
            .runtime
            .publish(&state)
            .await
            .unwrap()
            .value
            .cursor
            .epoch
            .clone();
        let app = test_support::build_router_for_test(state);

        let mut failures = Vec::new();
        for (method, path, class, body) in ELEVATION_ROUTES {
            if let Elevation::Unexercised(_) = class {
                continue;
            }
            let uri = path
                .replace("{login_id}", "0123456789abcdef")
                .split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        "missing"
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/")
                + if *path == "/api/projects/{name}" {
                    // Project writes need an explicit scope before the elevation check.
                    "?scope=global&profile=default"
                } else {
                    ""
                };
            let mut request = Request::builder()
                .method(*method)
                .uri(&uri)
                .header("host", "localhost")
                .header("origin", "http://localhost:8080")
                .header(crate::daemon::RUNTIME_EPOCH_HEADER, &epoch)
                .header("content-type", "application/json")
                .header("cookie", format!("aoe_session={session}"))
                .header("x-aoe-device-binding", &binding_header)
                .body(axum::body::Body::from(*body))
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                crate::server::peer::ConnectionPeer::Tcp(([127, 0, 0, 1], 12345).into()),
            ));
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                app.clone().oneshot(request),
            )
            .await
            .unwrap_or_else(|_| panic!("{method} {path} did not answer"))
            .unwrap();
            let header_refused = response.status() == axum::http::StatusCode::FORBIDDEN
                && response.headers().get(crate::daemon::ERROR_CODE_HEADER)
                    == Some(&axum::http::HeaderValue::from_static("elevation_required"));
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            let refused_in_body = serde_json::from_slice::<serde_json::Value>(&bytes)
                .is_ok_and(|json| json["error"] == "elevation_required");
            match class {
                Elevation::Elevated => {
                    // The settings PATCHes answer through `reject_response`, which sets no
                    // `AoE-Error-Code` header, so only their body carries the code.
                    let header_expected = !(*method == "PATCH"
                        && matches!(*path, "/api/settings" | "/api/profiles/{name}/settings"));
                    if status != axum::http::StatusCode::FORBIDDEN
                        || !refused_in_body
                        || header_refused != header_expected
                    {
                        failures.push(format!(
                            "{method} {path} answered {status}, not elevation_required: {}",
                            String::from_utf8_lossy(&bytes)
                        ));
                    }
                }
                _ => {
                    if header_refused || refused_in_body {
                        failures.push(format!(
                            "{method} {path} demands elevation but is classified NotElevated"
                        ));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "elevation table disagrees with the router:\n{}",
            failures.join("\n")
        );
    }
}
