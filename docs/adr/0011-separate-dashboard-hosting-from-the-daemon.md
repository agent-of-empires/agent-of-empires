# Separate dashboard hosting from the Daemon

Status: proposed. Part of [#4509](https://github.com/agent-of-empires/agent-of-empires/issues/4509). The standalone release can proceed as an addition. Deprecation and removal are proposed, not agreed.

The Web dashboard already consumes the Daemon's API. Today `aoe serve` also serves an optional copy of the dashboard bundle. The proposed end state moves that bundle's delivery to a separate host, while `aoe serve` remains the Daemon entry point. Hosting does not change settings ownership or the API that Clients use after connecting.

## Initial rollout

- **Publish the built dashboard as a separate release artifact.** Use the same build output for the artifact and the embedded copy. Start with a dashboard paired with a Daemon from the same AoE release. Existing protocol checks still apply. A standalone dashboard shows an update notice only when the bundle served by its host changes, not when the Daemon reports a different embedded bundle ID.
- **Add a standalone host without changing `aoe serve`.** Start with the dashboard host and Daemon on the same machine. The host serves the dashboard and forwards REST and WebSocket traffic under the same browser origin to an explicitly enabled, authenticated loopback TCP endpoint. Preserve the browser's `Host` and `Origin`, authentication headers and cookies, and WebSocket upgrades and subprotocols. Use `--behind-proxy` when the host terminates HTTPS and reports that to the Daemon, not for the loopback-only HTTP setup. Never proxy browser traffic through the owner-verified Unix socket. Publishing the bundle does not require adopting a particular host. Before shipping an AoE-supported host, name a maintainer in the Web area who accepts ownership.
- **Preserve plugin page behavior and isolation.** The standalone host must serve the dashboard document with the same Content Security Policy as the embedded dashboard, including `frame-src 'self' blob:`. Preserve the plugin page route's separate policy when proxying it. Today the Daemon takes the inline page-side bridge from the embedded bundle. Before supporting standalone use with a Daemon built without `web`, ship the bridge with the Daemon's authenticated plugin page route instead. Keep the ticket, sandbox and dashboard-side message handling from [ADR 0005](0005-plugin-pages-for-the-session-board.md).
- **Keep the existing defaults and protocol.** The default CLI and TUI autostart remains Unix-socket only (#3898). Preserve Web and Tunnel opt-ins and coordinated exposure changes (#4476). Keep revisioned reads, status updates, receipts and resync without automatic replay of uncertain writes. Switching snapshot streams is a separate decision.

## Proposed deprecation and removal

1. Deprecate embedded serving only in a release with a supported replacement. Qualify local and HTTPS-proxied deployments for sign-in, passkeys, plugin pages, PWA updates and reconnect. Publish supported Nix and Homebrew installation paths. Keep embedded serving available for at least one released version after the announcement.
2. Remove embedded dashboard serving and its build feature in a later release. Before removal, qualify CityHall and the Phone app with the separate host, name the Tunnel ingress owner, and document what happens to saved Web and Tunnel opt-ins. Preserve stable public origins where possible. If an origin must change, document how users recover sign-in, enroll passkeys again and migrate installed apps. Keep `aoe serve`, the API and its exposure and authentication controls.

## Alternatives

- **Keep dashboard assets optional in the Daemon indefinitely.** This avoids a migration but keeps dashboard delivery in the Daemon. That is the supported behavior during the initial rollout, not the proposed end state.
- **Require cross-origin browser access from the start.** This couples independent hosting to changes in cookie, origin and WebSocket policy. A separate host can preserve a single browser origin.

## Consequences

The initial rollout does not deprecate embedded serving or commit to a removal date. The embedded build, its Nix inputs and existing access paths stay supported until a removal decision is approved and its conditions are met. This work does not change the crate split or its order in #4504.
