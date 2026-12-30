# The Web dashboard is hosted separately from the Daemon

Status: proposed. Decides [#4509](https://github.com/agent-of-empires/agent-of-empires/issues/4509), part of #2734. If accepted, this supersedes only the dashboard-hosting rule in [ADR 0004](0004-cli-writes-through-the-daemon.md).

The Web dashboard already consumes the Daemon's API. Today `aoe serve` can also publish the dashboard files from the same binary. A dashboard release should not require rebuilding the Daemon, and an API-only deployment should not need a dashboard bundle. Neither change requires a second Session API or a change to the default local startup.

## Decision

- **The Daemon serves its REST and WebSocket API, not the dashboard's static files.** `aoe serve` remains the Daemon entry point. The Daemon owns Sessions, authentication, authorization and [Session surfaces](0009-daemon-served-surfaces.md). The dashboard and its assets can be built, packaged and hosted independently.
- **The first supported standalone deployment uses one browser origin.** A separate host serves the dashboard and forwards its API and WebSocket requests to an explicitly enabled, authenticated Daemon endpoint. A local package may include that host. It must not expose the owner-verified Unix socket or treat proxied requests as the local owner. Default CLI and TUI startup still opens only the private Unix socket, with no dashboard, TCP listener, Tunnel or browser (#3898).
- **Browser features stay browser features.** Passphrase and passkey flows, device revocation, and PWA behavior do not have to appear in native Clients. The Daemon still enforces the policies behind them. Authenticated plugin page documents remain part of the API under [ADR 0005](0005-plugin-pages-for-the-session-board.md); their ticket, sandbox and bridge do not depend on an embedded dashboard.
- **Hosting does not change the wire contract.** Keep the dashboard's revisioned Session reads, mutation receipts and status stream. Preserve epoch and revision precision, resync after a lost connection, and never retry an uncertain mutation automatically. Moving the dashboard to a different snapshot stream is a separate decision.

## Transition

1. Ship a standalone host alongside embedded serving. Before announcing deprecation, qualify local and remote deployments with login, passkeys, PWA updates, plugin pages, and API and WebSocket reconnect. Publish the standalone bundle and supported Nix and Homebrew installation paths.
2. Announce deprecation in a release with a supported replacement. Keep embedded serving available for at least one released version after that announcement. Retain the saved Web and Tunnel opt-ins and coordinated exposure changes from #4476 during coexistence.
3. Remove embedded dashboard serving and its `web` build feature in a later release. Before removal, name the component that owns Tunnel ingress and document how to preserve stable public origins, or how users migrate sign-in state, passkeys and installed apps when the origin changes. Keep `aoe serve`, the API and its policy controls.

## Alternatives

- **Keep dashboard assets optional in the Daemon indefinitely.** This preserves the simplest installation and avoids an ingress transition, but keeps publishing the dashboard in the Daemon's scope. Use it only during coexistence.
- **Require cross-origin browser access from the start.** This couples the hosting cutover to changes in cookie, origin and WebSocket policy. A separate host does not need a separate browser origin; defer that support until there is a specific deployment need.

## Consequences

The standalone distribution carries the dashboard assets. The embedded build and its Nix inputs remain supported until removal; API-owned assets, such as the plugin page bridge, stay with their contract. This decision does not change the crate split or its order in #4504. The later Tunnel and release changes have separate acceptance checks.
