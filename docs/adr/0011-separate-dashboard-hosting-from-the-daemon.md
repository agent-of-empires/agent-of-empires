# The Web dashboard is hosted separately from the Daemon

Status: proposed. Decides [#4509](https://github.com/agent-of-empires/agent-of-empires/issues/4509), part of #2734.

The Web dashboard already consumes the Daemon's API. Today `aoe serve` can also publish the dashboard files from the same binary. A dashboard release should not require rebuilding the Daemon, and an API-only deployment should not need a dashboard bundle. Neither change requires a second Session API or a change to the default local startup.

Hosting does not change settings ownership. To use centralized settings, any Client first connects to the selected Daemon and authenticates as required. It then reads or changes those settings through the Daemon's API, subject to its permissions. A Client may discover or keep connection details, such as a selected endpoint or list of Daemons. This decision does not migrate local diagnostics: `aoe settings explain` reads local configuration even when a remote Daemon is selected.

## Decision

- **The Daemon serves its REST and WebSocket API, not the dashboard's static files.** `aoe serve` remains the Daemon entry point. The Daemon owns Sessions, authentication, authorization and [Session surfaces](0009-daemon-served-surfaces.md). The dashboard and its assets can be built, packaged and hosted independently.
- **The first standalone deployment keeps the browser on one origin.** A separate host serves the dashboard and forwards its API and WebSocket traffic to an explicitly enabled, authenticated Daemon endpoint. This keeps the browser's existing same-origin requests and sign-in flow without changing the Client API. A local package may include that host. The host must not forward browser requests through the owner-verified Unix socket or treat them as local-owner requests. With default settings, local CLI and TUI autostart still opens only the private Unix socket, without serving the dashboard, opening TCP, starting a Tunnel or opening a browser (#3898).
- **Browser features stay browser features.** The Web Client can keep its own sign-in, device management and PWA workflows. The Daemon still enforces the policies behind them. Under [ADR 0005](0005-plugin-pages-for-the-session-board.md), the Daemon authenticates plugin page loads, using page-scoped tickets where required. It sets the sandbox policy and inlines the page-side bridge. The dashboard owns the iframe and its capability-gated bridge host. Neither needs an embedded dashboard.
- **Hosting does not change the wire contract.** Keep the dashboard's revisioned Session reads, mutation receipts and status stream. Preserve epoch and revision precision, resync after a lost connection, and never retry an uncertain mutation automatically. Moving the dashboard to a different snapshot stream is a separate decision.

## Transition

1. Ship a standalone host alongside embedded serving. Before announcing deprecation, qualify local and remote deployments with login, passkeys, PWA updates, plugin pages, and API and WebSocket reconnect. Publish the standalone bundle and supported Nix and Homebrew installation paths.
2. Announce deprecation in a release with a supported replacement. Keep embedded serving available for at least one released version after that announcement. Retain the saved Web and Tunnel opt-ins and coordinated exposure changes from #4476 during coexistence.
3. Remove embedded dashboard serving and its `web` build feature in a later release. Before removal, name the Tunnel ingress owner and document how each saved Web or Tunnel opt-in carries over or is retired, without silently enabling API exposure. Preserve existing public origins where supported, or document how users migrate sign-in state, passkeys and installed apps. Keep `aoe serve` and the Daemon's API exposure and authentication controls.

## Alternatives

- **Keep dashboard assets optional in the Daemon indefinitely.** This preserves the simplest installation and avoids an ingress transition, but keeps publishing the dashboard in the Daemon's scope. Use it only during coexistence.
- **Require cross-origin browser access from the start.** This couples the hosting cutover to changes in cookie, origin and WebSocket policy. A separate host does not need a separate browser origin; defer that support until there is a specific deployment need.

## Consequences

The standalone distribution carries the dashboard assets. The embedded build and its Nix inputs remain supported until removal. This decision does not change the crate split or its order in #4504. The later Tunnel and release changes have separate acceptance checks.
