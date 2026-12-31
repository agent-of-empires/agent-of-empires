# Web Dashboard

Monitor and drive agent sessions from any browser. Web serving is part of the `aoe` Daemon; start it with `aoe serve`. Terminal sessions run in tmux and structured sessions use persistent workers, so browser crashes and reconnects do not stop the work.

![The web dashboard on desktop: workspace sidebar, live agent terminal, and diff panel](../assets/web/dashboard.png)

This page covers launch, access modes, security and PWA installation. Other surfaces have their own guides:

- **[Dashboard & workspaces](web/dashboard.md)**: layout, session wizard, sorting, grouping, triage and mobile behavior.
- **[Terminal view](web/terminal.md)**: agent and paired terminals, reconnects and read-only mode.
- **[Diff view](diff-view.md)**: changes, comparison bases and inline review.
- **[Configuration](configuration.md)** and [Security](#security): settings, profiles and connected devices.

The dashboard ships in release binaries. Source builds need the `web` Cargo feature and Node.js; plain `cargo build` still serves the API without a dashboard.

## Starting the server

```bash
aoe serve                       # Localhost only (default); opens the dashboard in your browser
aoe serve --remote              # Remote over HTTPS (Tailscale Funnel, else Cloudflare quick tunnel)
aoe serve --tailnet             # HTTPS at https://<machine>.<tailnet>.ts.net, reachable only inside your tailnet
aoe serve --host 0.0.0.0        # LAN/VPN bind; plain-HTTP peers get 426 unless --dangerously-allow-plaintext-remote
aoe serve --foreground          # Stay in this terminal instead of the background (--stop stops either)
aoe daemon start                # Background start without opening a browser; also stop, status, restart
aoe serve --no-open             # Do not open a browser
aoe serve --remote --read-only  # Monitor without sending keystrokes
```

From the TUI, press `R` (`Ctrl+R` with strict hotkeys), shown as `R Web` in the shortcut bar, to open Connections. Press the same key again after a short pause, or Enter on **Web dashboard**, to open the dashboard controls, where you can start a background server on your network or over a tunnel. While it runs, the entry reads `R ● Web` in green, and a `web ↗` link at the top of the session list opens the dashboard in your browser (so does **Open web dashboard** in the command palette). When the Daemon needs attention, the entry shows that instead, in red for a problem (`R ● Runtime outcome unknown`) or dim for a limit (`R ● Unavailable`), and Connections lists the Daemon with what it means. If the Daemon goes offline, Connections replaces the home screen, with `r` to reconnect.

Connections also replaces the home screen when the local Daemon answers but can't be used, and the Daemon row gives the state:

- **Outdated**: the Daemon predates your aoe upgrade. `r` restarts it in place, as `aoe serve --restart` would, then reconnects. Under `--no-autostart` the dialog shows that command instead, and for a Daemon aoe didn't start it says to restart it from its terminal or service manager; in both cases `r` checks again. A Daemon on a different aoe version but the same protocol also shows as Outdated in Connections (or "Daemon newer" if it is newer than this aoe), without replacing the home screen, and `r` there restarts an older one.
- **Restarting**: the restart is running, with its progress. `q` waits for it; `Ctrl+C` still quits.
- **Restart failed**: the dialog shows the error, and `r` reconnects to check where the Daemon stands.

The Daemon prints a URL carrying an auth token and opens it in your default browser; the token becomes a cookie on first visit.

When a poll expires, the dashboard aborts its request and shows the server as
unreachable while retaining the last session list and workspace order. A later
successful poll restores the online state; **Try again** on the banner retries
at once, without reloading the page, as does the network coming back. An
installed dashboard that loads with no connection shows the last copy of the
app it fetched, with that banner, or a page with **Try again** if it has none
yet. When only the live status stream is down and the Daemon still answers,
the header says **Live updates are delayed** instead: the session list keeps
refreshing, and status changes and their sounds follow that refresh rather than
arriving at once. **Reconnect** retries the stream without reloading the page. A save acknowledgement alone does not
clear a cancelled notification choice; it is reconciled against the
affected session's canonical mutation result.

The browser does not open with `--no-open`, the deprecated `--daemon`, `--remote` or `--tailnet`, a build without the dashboard bundle, SSH without a forwarded `DISPLAY`, or a Linux/BSD host without a display server. `BROWSER` overrides that visibility check where the platform launcher supports it, not on macOS. Preview links use the same rules.

### Private API and recovery

Run only the private local API, without TCP or a dashboard, with:

```bash
aoe serve --core-only
```

The bundled [`aoe.web` plugin](../plugins.md#bundled-plugins) is enabled by default in builds with the `web` Cargo feature. Enabling the plugin makes dashboard serving available but does not start it. With default settings, a fresh CLI or TUI autostart listens only on the owner-verified Unix socket. It starts no TCP listener or tunnel and opens no browser.

When a CLI or TUI acquisition needs to start a Daemon, it reads the global service settings. A Web exposure saved through the Daemon or an enabled [MCP server](mcp-control.md) requests TCP unless the registered `aoe.web` plugin is disabled. Builds with the `web` Cargo feature also serve the dashboard on that listener. `[serve] remote` alone does not opt into TCP or open a Tunnel just because TCP is enabled. See [Tunnel replay settings](configuration.md#serve) for the conditions and passphrase requirement. Profile overrides cannot change this global policy. Explicit `--core-only` still suppresses TCP.

Configured TCP startup failures are reported without automatically starting core-only. Run `aoe serve --core-only` to recover access to your Sessions, then turn off **Web dashboard on autostart** in global Settings if the saved Web configuration should no longer apply. See [configured startup recovery](mcp-control.md#when-configured-tcp-cannot-start).

`aoe plugin enable aoe.web` can acquire a private daemon while the plugin is disabled. Re-enabling the plugin does not promote that daemon; the next fresh acquisition may enable configured TCP serving. Readable global configuration that disables the plugin blocks explicit TCP starts. See [configuration recovery](mcp-control.md#when-configured-tcp-cannot-start) for unreadable settings.

AoE-managed writes to the registered Web plugin's enable state use the daemon's namespace transaction. A save cannot commit during an active start, restart, or rollback; it reports a busy error rather than waiting inside the daemon. Retry rejected saves explicitly after the transition finishes. A save committed first is honored by launch validation. Disabling the plugin does not stop an existing TCP daemon. Hand edits do not participate in this coordination.

See [Web plugin errors](../plugins.md#web-plugin-errors) for the command-palette manager's failure and recovery policy.

Plain `aoe serve` enables Web serving by replacing a managed private-API Daemon under its lifecycle lock. It validates the exposure before stopping the old process, waits for readiness, and leaves terminal sessions running. This promotion retains the prior private-API launch for explicit recovery.

`aoe serve --restart` replays the current managed launch. A failed replacement has no automatic fallback: use `aoe serve --rollback` to restore the retained launch, including after `--stop`. When readable global configuration disables `aoe.web`, replaying a TCP launch refuses before stopping the current daemon; core-only replay remains available. Missing or mismatched credentials refuse rollback rather than dropping authentication; unavailable prerequisites can still make replay fail.

With a managed local Daemon running, background `aoe serve` with `--remote`, `--host`, `--port`, or `--auth` asks the Daemon to apply and save the Web exposure. Promoting a private Daemon does not reopen a saved tunnel unless you request one. An unrelated update does not undo a saved Tunnel opt-out.

A read-only or CityHall Daemon rejects this change. Stop and start explicitly to use a CityHall bundle or replace a passphrase that protects saved logins or passkeys. The CLI waits for readiness and the settings save. If the update did not commit, `aoe serve --rollback` can recover a stopped Daemon. After commit, the retained private launch can restore the running private Daemon without changing future autostarts.

An absent Daemon is different from a restart: autostart uses the saved Web and Tunnel settings, while `aoe serve --restart` replays the current managed launch. The dashboard's Tunnel settings still configure the next autostart; saving them does not stop a live tunnel. An explicit fresh `aoe serve` still uses its launch flags. Autostart never inherits the one-launch `--dangerously-allow-plaintext-remote` override or a saved launch passphrase. If the saved exposure requires a passphrase, autostart refuses to serve TCP without one.

TUI restarts preserve the running dashboard's effective passphrase, including when a newly opened TUI has no `AOE_SERVE_PASSPHRASE` variable. A temporarily unavailable runtime credential never substitutes a saved launch default. Restart refuses before stopping the running Daemon if its required credential cannot be recovered. Generating a new Tunnel passphrase saves the new default only after successful startup or verification that a running Daemon uses it. Failed startup without such a Daemon preserves the saved default.

The retained launch and credential stay private (`0600`). Restart or rollback consumes them only after readiness; failed replay retains them. Promotion to Web serving does not consume the private-API recovery pair. Stop foreground or service-supervised processes through their owning shell or manager before rollback replaces them.

When the TUI starts, restarts or reconnects to a dashboard, Remote Access stays responsive during process-identity checks and its elapsed clock keeps advancing. The TUI accepts one verified successor connection and binds the launch result's URLs and credentials to that incarnation. Existing form and paste drafts stay in memory; native attach and live-send continuations stop. Pending changes with an unknown outcome stay blocked and never replay automatically; a lost last-used or read stamp blocks nothing. Closing Remote Access preserves these drafts and does not cancel an owned launch. A failed start remains visible; repair the cause and reconnect explicitly. Stop during startup waits for launch settlement, then stops only its verified incarnation without reconnecting or queueing another start. A Client reconnect failure retains any verified receipt. Reopening during an App-owned Stop follows the same operation to completion.

`S` requires verified control identity: the current view's observation or its owned launch receipt. A replaced or unverified target produces a stop error, not a fresh namespace lookup. Without a verified target or an App-owned launch, refusal leaves the existing runtime connection intact.

Reopening Remote Access reads the current Daemon's runtime credential, not a saved launch default. Observations reject replacement Daemons. A verified startup exit searches current and retained rotated logs for that process's physical start marker. Without a match, recent context is labelled unattributed and may include earlier runs. The context is shared with other AoE processes, not exclusively that Daemon's output. It does not establish a bind failure or invalidate the saved port for future launches. Error recovery offers Funnel reset only for a known Tailscale transport, never based on shared text. The bounded error excerpt keeps entry beginnings, not complete oversized lines. Use `aoe logs` to inspect the shared log.

If a Tunnel runtime credential is temporarily unavailable, Remote Access retries in the background for the same Daemon incarnation. Published URLs stay usable; recovering the credential does not require closing the dialog.

When Remote Access opens or returns to the mode picker, it re-observes the Daemon after checking availability. A dashboard started by another Client during those checks opens directly instead of offering another start.

Current Daemons atomically write `serve.pid` with the PID, process birth, and application namespace. An older numeric record can support a guided restart when the existing namespace-bound native handshake authorizes control of the Daemon, using its captured process birth when available. A PID alone does not authorize signaling. If verification fails, restart refuses with [manual upgrade and restart guidance](../upgrading.md#schema-upgrades-and-the-daemon) before writing any retained rollback credential, leaving the saved launch, passphrase, and existing rollback pair intact. Nonregular `serve.pid` metadata is preserved as unverifiable state, not treated as an absent Daemon. Repair it before retrying control.

Availability, provider and restart checks run in the background. Current links, credentials, copy controls and any QR code stay visible during restart and help assessments. `Esc` closes Remote Access and cancels pending checks; on the provider screen, `R` starts a fresh assessment. Closing the dialog lets an already-started stop or Funnel reset finish, but cancels provider checks that would follow. Quitting restores the terminal while any admitted stop, including direct `S`, or Funnel reset finishes under runtime ownership and its existing cleanup deadline.

If error recovery could not discover the Daemon identity, `P` and the available Funnel reset `R` retry discovery before making changes. Failed startup retains the Daemon identity or absence observed before launch; it never acquires another Client's Daemon for recovery. Neither control silently refreshes a known stale identity. `S` superseding a provider retry cancels its unadmitted work or follows its admitted stop, never issuing a second stop or retargeting a replacement. Failure or timeout can leave changes uncertain: inspect `aoe serve --status` and, for a Funnel reset, `tailscale funnel status` before retrying.

To restart, press `R`; `G` gives a new passphrase. It asks once it has checked what a restart would change. Press Enter once it asks. An Enter pressed while it checks does nothing, and the check then shows what a restart would change without asking: press `R` (or `G`) to check again. Any other key cancels, and so does waiting 3 seconds after it asks. Pressing `R` again only asks again, so a held key never restarts, and the `R` that opened the dashboard controls from Connections does nothing there until you press another key. Enter checks the current effects again; if they changed, it says so and shows them without asking, and `R` checks again. On a Funnel error, `R` then Enter turns off Funnel on its port. Both `R` and `G` remain bound to the observed Daemon. If another Client replaces it before admission, the TUI refuses before changing the replacement or saved defaults. Recovery controls retain that identity after failure, including when the failed launch is first shown after reopening; close and reopen Remote Access again to observe the replacement before retrying.

A degraded runtime can still provide its last complete canonical list read-only. Owner diagnostics name the file that actually failed, without displaying its contents. If the failing source changes while the list stays unchanged, an already-connected owner TUI updates the diagnostic without inventing a new list revision. Repair that file and wait for a fresh healthy snapshot before writing. A runtime protocol mismatch requires `aoe serve --restart`; reconnecting does not silently replace a live incompatible Daemon.

### Retrieving the live URL

Use `aoe url` for the live URL (`--all` for labeled URLs). Use `--token-only` for scripted login with a Daemon-generated token. Remote serving also prints a QR code. For a host-supplied bearer, the URL and QR code contain only the address. To add a phone without sharing the token, see [Adding a device](#authentication).

## Remote access

`--remote` selects a tunnel in this order, unless named-tunnel flags override it:

1. **Tailscale Funnel:** if `tailscale` is installed and logged in, AoE runs `tailscale funnel --bg --yes --https=443 <port>` for a stable `https://<machine>.<tailnet>.ts.net` URL. Install Tailscale, run `tailscale up`, enable [Funnel](https://login.tailscale.com/f/funnel), and grant the node the `funnel` nodeAttr in its [ACL](https://login.tailscale.com/admin/acls/file). Target the node's tag if tagged. `--funnel-port 8443` or `10000`, or `[serve] funnel_port` (see [Serve](configuration.md#serve)), puts the Funnel on that port instead, with the port in the URL, so a second daemon on the machine can have its own; the tailnet's `funnel` nodeAttr must list the port, and a refusal on one port names another that's free. Port 443 below means the chosen port. A conflicting non-loopback Funnel on port 443 is refused, not replaced; clear it with `tailscale funnel --https=443 off`, which removes every path on that port and leaves other ports alone (`tailscale funnel reset` clears every port), or use `--no-tailscale`. A loopback route at `/` is replaced only when it's this daemon's own `127.0.0.1:<port>` route or nothing accepts connections on it; a live server there, such as another user's aoe daemon, is refused. AoE also refuses to start Funnel when port 443 has tailnet-only Serve config, which Funnel would make public, or when `tailscale funnel status` can't be read. If a start fails after turning Funnel on, AoE turns it back off, but only when port 443 was unused before and still holds just AoE's route; otherwise the error says what was left on. Two aoe daemons of one user, such as a release and a debug build, take turns: a start waits up to 60 s for the other's to finish, then refuses if the other still serves `/`. A running daemon re-reads `tailscale funnel status` every 60 s. Once `/` on port 443 routes elsewhere, or the status can't be read 3 times in a row, it drops the `.ts.net` URL from `serve.url` and adds it back when a read shows the route is its own again. Remote Access and `aoe serve --status` then say why and that the dashboard is reachable from this machine only; Remote Access shows no QR code. When Funnel is off for the host but its Serve route still points here, Remote Access says "tailnet only" and keeps the QR code. A healthy `--tailnet` route shows no notice and keeps the QR code. A restart takes the Funnel link back if no other server holds it.
2. **Named Cloudflare tunnel:** an explicit named tunnel takes precedence over Tailscale and provides a stable hostname on your domain:

   ```bash
   cloudflared tunnel create my-tunnel
   # Add a CNAME: aoe.example.com -> <tunnel-id>.cfargotunnel.com
   aoe serve --remote --tunnel-name my-tunnel --tunnel-url aoe.example.com
   ```

3. **Cloudflare quick tunnel:** the fallback requires [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) on the host. No domain or account is needed, but the URL changes on restart and breaks installed PWAs. AoE reports this fallback. Install PWAs from a stable Funnel or named-tunnel URL.

## Flags

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | 8080 | Port to listen on |
| `--host` | 127.0.0.1 | Bind address; `0.0.0.0` for LAN/VPN access |
| `--auth` | `token` | `token` (URL token), `passphrase` (login wall only), `none` (requires `--behind-proxy` or `--tailnet`). `--no-auth` is an alias for `none` |
| `--passphrase` | | Passphrase for the login wall, also read from `AOE_SERVE_PASSPHRASE`. Valid with `--auth=token` and `--auth=passphrase`. Single-quote values with shell characters: `--passphrase '$X%G&TEST.demo'`. Visible in shell history and process listings; prefer `--passphrase-stdin` |
| `--passphrase-stdin` | | Read the passphrase from one line of piped stdin; a terminal is refused. Conflicts with `--passphrase` |
| `--behind-proxy` | off | An external proxy terminates TLS: sets `; Secure` cookies and trusts `X-Forwarded-For` and `X-Forwarded-Proto` only from loopback peers. Spawns no tunnel and requires at least one `--allowed-host` |
| `--dangerously-allow-plaintext-remote` | off | Accept plain HTTP from non-loopback peers instead of answering `426`; see [Security](#security) |
| `--allowed-host` | | Extra `Host` the [DNS-rebinding gate](#dns-rebinding) accepts (repeatable) |
| `--allowed-origin` | | Extra browser `Origin` to accept (repeatable, full `scheme://host[:port]`); only needed for a proxy on a nonstandard port |
| `--remote` | off | Expose over an HTTPS tunnel |
| `--tailnet` | off | Serve HTTPS at `https://<machine>.<tailnet>.ts.net` with `tailscale serve`, reachable only from inside your tailnet; see [Tailnet-only HTTPS](#tailnet-only-https). Conflicts with `--remote` and `--behind-proxy` |
| `--tunnel-name` / `--tunnel-url` | | Use a named Cloudflare tunnel and its hostname (with `--remote`) |
| `--no-tailscale` | off | Skip Tailscale auto-detection and use Cloudflare |
| `--read-only` | off | View terminals but send no keystrokes |
| `--foreground` / `--stop` | off | Stay in this terminal instead of the background, or stop a running daemon. `--daemon` is deprecated |

`--auth=none` always requires `--behind-proxy` or `--tailnet`: a loopback TCP peer can be a sandbox container (Docker Desktop, OrbStack and Podman machine forward `host.docker.internal` to host `127.0.0.1`) or another local user, so it cannot be trusted as the owner. `--auth=passphrase` on a non-loopback bind requires `--behind-proxy` or `--tailnet`. Passphrase mode requires `--passphrase`, `--passphrase-stdin`, or `AOE_SERVE_PASSPHRASE`; combining a passphrase with `--auth=none` is refused. Public `--remote` tunnels require both token auth and a passphrase of at least 8 characters, and refuse reduced-auth modes. See [Authentication](#authentication).

### CityHall client mode

Set `AOE_CITYHALL_MODE` to any value, or pass `--cityhall`, for a locked-down end-user client. Only the message composer and structured view are reachable. Terminal/raw-output and diff routes, git probes, project/profile management, agent/worker/config controls, MCP keep/drop/resolve, and plugin lifecycle are hidden and refused server-side. Mutating routes are default-deny unless explicitly allowlisted.

Session creation resets client-controlled spawn fields, including `command_override` and `trust_hooks`, and derives the launch on the server. Lists include only the structured sessions this mode creates; lifecycle routes refuse non-structured targets. New sessions accept a name only, span every configured project, and require an ACP-capable default agent and at least one project. Worktrees default on and the worker ceiling is raised. The local owner's CLI reads over the Unix socket still list every session.

Settings expose Theme without color-mode or idle-decay controls, field-filtered trash settings, Usage data, and display-only MCP servers and Plugins. Other settings and profile switching stay unavailable. The mode persists in `serve.launch` across `--restart` and post-update re-exec.

#### The CityHall config bundle

A bundle configures a locked-down client with one TOML document:

```toml
schema_version = 2

[settings.acp]
default_agent = "claude-code"

[[projects]]
name = "cityhall"
remote = "https://github.com/agent-of-empires/cityhall.git"
default_base_branch = "main"

[[mcp_servers]]
name = "docs"
url = "https://mcp.example.com/mcp"
headers = { Authorization = "Bearer <token>" }
```

Projects use git remotes, not the administrator's paths; `apply` clones into `<app_dir>/repos/<name>` and registers them. Settings are sparse section/field patches, validated like `PATCH /api/settings`. `[settings.session] default_instructions` is applied too and is added to the first message of structured sessions (not slash commands).

Export with `aoe cityhall export --out cityhall.toml` or **Settings > CityHall**. Exports omit host-specific/local-only fields and all credentials. Apply with `aoe cityhall apply cityhall.toml`. Application is idempotent: existing checkouts and uncommitted work stay untouched, registrations are not duplicated, and one failed clone does not stop others. Bundles set values but cannot unset them.

`[[mcp_servers]]` entries (HTTP only) are written into the global `<app_dir>/mcp.json` at mode 0600, and the cached bundle is owner-only too. Servers the bundle added are replaced or removed on each apply; servers you added yourself are never touched, and a name clash with one fails the whole MCP section while other sections still apply. Exports never include MCP servers. A bundle with MCP servers needs `schema_version = 2` because an older aoe refuses it. A v1 bundle leaves bundle-added servers alone, and a v2 bundle with an empty list removes them all. A v3 bundle reconciles only when the `[[mcp_servers]]` section is present, so an export that carries plugins does not remove bundle-added servers; an explicit empty v3 list removes them.

`[[plugins]]` entries install external plugins when the bundle applies: each `source` is a `gh:owner/repo[@ref]` slug. A plugin already installed with a loader-eligible manifest and the same source is skipped and reported as preserved; a plugin the bundle does not name is never removed, and a source that is not a `gh:` slug is refused while the rest of the bundle still applies. A source the featured index does not vouch for must pin a full commit hash in `@ref`. When the bundle is applied from the configured publisher URL at startup, the installer approves unattended only a candidate the featured index verifies (version and tree) or that resolves to the pinned full commit; startup applies settings, projects and MCP before readiness and provisions plugins in a tracked plugin job after the Daemon is ready. Interactive import through `aoe cityhall apply` or `POST /api/cityhall/apply` never approves automatically: a candidate that needs approval must be installed first with `aoe plugin install <source>`, which asks for consent through the standard approval flow; the bundle then reports the plugin as preserved. A plugin that ships release binaries and is not in the featured index cannot be installed from a bundle: the bundle requires a commit pin, and the release lookup treats that pin as a tag. Exports include only enabled `gh:` plugin entries whose installation the loader accepts and whose current grant covers the installed manifest. A bundle with plugins needs `schema_version = 3`, which an older aoe refuses outright.

`AOE_CITYHALL_BUNDLE_URL` fetches a bundle before config loading; `AOE_CITYHALL_BUNDLE_TOKEN` supplies its bearer token. Without a cached bundle, fetch failure aborts startup. Once a bundle has been applied (even with failed project clones), later fetch failure warns and uses the cache. Malformed bundles or unknown settings remain fatal.

The serving host can compose a per-user `[git]` identity and credential for clone, pull and push. Export never writes that section.

### Tailnet-only HTTPS

`aoe serve --tailnet` runs `tailscale serve --bg --https=443 http://127.0.0.1:<port>`. It is not Funnel, so only devices in your tailnet reach the URL. The daemon binds loopback, treats the connection as TLS-terminated, and allows the `.ts.net` host automatically. `--auth=passphrase` and `--auth=none` are allowed as with `--behind-proxy`. HTTPS certificates must be enabled for the tailnet. The daemon re-checks the route every 15 seconds. If the route is removed or redirected, it withdraws the URL; if Funnel is switched on for it, it also withdraws the URL and warns that the dashboard is publicly reachable.

AoE refuses to start when port 443 has any Serve or Funnel config, or `tailscale serve status` can't be read. `aoe serve --restart` checks this first, allows the running Daemon's own route, and otherwise leaves that Daemon running. After a crash that left AoE's route behind, clear it with `tailscale serve --https=443 off`. On stop, AoE removes the route only while port 443 still holds just its own `/` proxy and no Funnel.

### Behind a reverse proxy

When TLS is terminated by an external proxy (Traefik, nginx, Caddy) forwarding to `aoe serve` on loopback (often through an SSH reverse tunnel), use `--behind-proxy` so cookies carry `; Secure` and the rate limiter keys by the real client IP:

```bash
printf '%s\n' "$AOE_PASSPHRASE" | aoe serve \
  --host 127.0.0.1 --port 42041 \
  --auth=passphrase --passphrase-stdin \
  --behind-proxy \
  --allowed-host aoe.example.com
```

The upstream must set `X-Forwarded-For` and `X-Forwarded-Proto: https` (`wss` is also accepted, as some proxies send it on WebSocket upgrades); aoe reads the last value of each, and only when the socket peer is loopback, so a client or misconfigured upstream cannot spoof them. `--remote` over a Cloudflare tunnel also supplies `cf-connecting-ip`; `--behind-proxy` and Tailscale Funnel ignore it because a proxy can pass a client-chosen one through. A request whose client address is missing or malformed shares one rate-limit bucket. A loopback proxy that omits `X-Forwarded-Proto` makes no HTTPS assertion and is not refused; only an explicit value other than `https` or `wss` gets `426`.

The local TUI and local `aoe acp` commands use the owner-verified Unix API, not a browser login or `serve.passphrase`. See [Cross-machine attach](../structured-view.md#cross-machine-attach) for explicit TCP and remote ACP authentication.

`--behind-proxy` requires at least one `--allowed-host <public-hostname>`: aoe cannot infer the hostname your proxy forwards, and the [DNS-rebinding gate](#dns-rebinding) rejects any `Host` it does not recognize. If the proxy listens on a nonstandard port, also pass the exact origin, e.g. `--allowed-origin https://aoe.example.com:8443`. The daemon refuses to start (with an explicit message) if `--behind-proxy` is set without `--allowed-host`.

### Running under systemd or launchd

`aoe daemon start|stop|status|restart` are the `aoe serve --no-open`, `--stop`, `--status` and `--restart` controls. `aoe serve` starts the Daemon in the background; the deprecated `--daemon` does the same without opening a browser. It stays in the foreground instead, with a note on stderr, when `NOTIFY_SOCKET` is nonempty, when it runs as PID 1, and under a launchd job (a nonempty `XPC_SERVICE_NAME` other than `0` or an `application.` name). Any other process supervisor or container entrypoint must pass `--foreground`, or `aoe serve` detaches and its supervisor loses it; this includes an init such as `tini` that runs `aoe serve` as a child rather than as PID 1. To let the OS own the daemon, run `aoe serve --foreground --no-open` from a service unit, with no exposure flags. Substitute the absolute path from `command -v aoe`.

`~/.config/systemd/user/aoe.service`, enabled with `systemctl --user enable --now aoe.service`:

```ini
[Unit]
Description=Agent of Empires daemon

[Service]
Type=notify
ExecStart=/path/to/aoe serve --foreground --no-open
Restart=on-failure
KillMode=process

[Install]
WantedBy=default.target
```

`KillMode=process` keeps a tmux server the daemon started, and every pane, alive across `systemctl --user stop` and `restart`, at the cost of leaving the daemon's other child processes running after a stop. Alternatively drop it and select a dedicated `tmux.socket_name` whose server starts outside the daemon; see [systemd](configuration.md#systemd).

`~/Library/LaunchAgents/com.agentofempires.daemon.plist`, loaded with `launchctl bootstrap gui/$(id -u) "$HOME/Library/LaunchAgents/com.agentofempires.daemon.plist"`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.agentofempires.daemon</string>
  <key>ProgramArguments</key><array><string>/path/to/aoe</string><string>serve</string><string>--foreground</string><string>--no-open</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict>
</plist>
```

Control a manager-owned daemon with `systemctl --user` or `launchctl`, not `aoe daemon`: with `Restart=on-failure` and `SuccessfulExit=false` a stop through aoe leaves the unit inactive, also while systemd does not see the daemon as ready (`aoe serve --stop` then asks systemd to stop the unit, and says so if systemd does not confirm that; a systemd that does not answer can delay the stop by up to 10 seconds), and `aoe daemon start` would run a second, unmanaged daemon. If the starting daemon exits while aoe verifies it, aoe reports that its stop is unconfirmed rather than stopping a service from a PID alone. AoE records the daemon's process birth and app directory with its PID, so a failed later start cannot make a stop target another process that reused the PID. For an older PID-only record, aoe requires a matching startup identity bound to this app directory; otherwise it leaves the process running and asks you to stop it through its service manager or check it yourself. Starting a new daemon writes the complete identity record. If aoe cannot read its record of the service manager, it does not start a daemon itself; the error names the file to delete when no service runs aoe. A stop with an unreadable record warns that the service may restart aoe, without trying to control an unidentified service. After a confirmed service stop, start the service before reconnecting the TUI. The daemon inherits the service manager's `PATH`, so set it to include `tmux` and your agents. Give a debug build its own unit name or label so it does not replace the release one.

While a manager owns the daemon, a CLI command or the TUI that would start a missing one waits up to 30 seconds for the manager to bring it back instead, then fails. The 30 seconds include any wait for another aoe process that is starting or stopping the daemon, so a command can also fail while a slow start is still running; try it again then. With `--no-autostart` a command does not wait for the manager. It can still wait while another aoe process starts or stops the daemon, and fails if no daemon runs after that; the TUI opens without a daemon and says how to start it. aoe records the manager, for this machine and app directory only, as soon as the daemon begins to start, so also when that start then fails, from `NOTIFY_SOCKET` (so a systemd unit needs `Type=notify`) or the launchd job name, and only when the manager started aoe directly: a wrapper script must `exec aoe`. The error names the command that starts the service, or says that the service is not loaded. aoe first asks the manager for that: normally a moment, but up to 5 seconds more with systemd and 15 with launchd if the manager does not answer. After you remove the service, run `aoe serve` once from a terminal to make aoe start the daemon itself again.

`aoe serve` supports `Type=notify` when `NOTIFY_SOCKET` is set, using pathname or Linux abstract (`@name`) sockets. It sends `READY=1` after binding the required TCP and owner-verified Unix listeners, publishing the first canonical snapshot, and starting workers/tasks; it sends `STOPPING=1` when shutdown starts. A quarantined component does not stop healthy CLI reads, but native health and mutation admission remain fail-closed. Each write is given up after one second; a receiver that remains full can still cause `READY=1` to be lost. A daemon that is told to stop before `READY=1` is delivered never sends it. Wrappers such as `cargo run` require `NotifyAccess=all`.

## Security

**The dashboard exposes terminal access.** Anyone who authenticates can send keystrokes to your agent sessions, which run as your user, and open a [shell on the host](web/terminal.md#home-terminal) outside any sandbox.

### Authentication

**Compatibility:** TCP loopback no longer grants local-owner trust. With a
passphrase configured, a same-host browser must sign in and confirm the
passphrase again for sensitive writes, even without `--behind-proxy`. Only
native clients on the owner-verified Unix API retain the local-owner exemption.

- **Token auth** (`--auth=token`, default): the Daemon reuses `serve.token` for up to 24 hours of inactivity between starts, or generates a new 256-bit token. The first browser visit can pass a token in the URL; the browser then keeps it as an `HttpOnly; SameSite=Strict` cookie.
- **Host-supplied bearer**: for a foreground or supervised Daemon in token mode, set `AOE_SERVE_TOKEN` or pass `--token-file PATH`, not both. Supply exactly 64 hexadecimal characters. The file may end with one LF or CRLF. Invalid input stops startup instead of generating a token. Other auth modes ignore the variable and reject the flag. The Daemon reads the bearer once and keeps it until exit. Supply it again when your host starts a new process. The Daemon does not copy it into `serve.token`, publish it in URLs, or return it from `aoe url --token-only`. Give the bearer to Clients separately.
- **Passphrase wall** (`--auth=passphrase`, or combined with token via `--passphrase`): an argon2-hashed passphrase gates `/login`. Sessions bind to a per-device secret in `localStorage`, so a leaked cookie alone is insufficient.
- **Plugin icons**: with a passphrase configured, `/plugin-icons/{id}` needs a live login session but not its device binding, because an `<img>` load cannot send that header. Callers without a session get `401`. With token auth alone, the token is required as on any route.
- **Plaintext refusal**: plain HTTP from a non-loopback peer gets `426` before authentication, so tokens and passphrases never cross a network in the clear. A TLS proxy or tunnel in front of a loopback bind is unaffected. A direct bind to a LAN or tailnet IP needs `--dangerously-allow-plaintext-remote` (per bind, logged at every start). Native clients likewise refuse to send a token or passphrase to a plaintext non-loopback endpoint.
- **Rate limiting**: 5 rejected credentials of one kind (token, passphrase, passkey, or one-time code) from an IP trigger a 15-minute lockout; wrong one-time codes lock out only further codes. A request that carries no credential doesn't count, except an MCP OAuth callback with no `state`, or with neither `code` nor `error`. A rejected login session cookie doesn't count either.
- **Token rotation**: in `--remote` mode, Daemon-generated tokens rotate every 4 hours with a 5-minute grace period. A host-supplied bearer never rotates. Tailnet-only serving does not rotate the token.
- **Device tracking**: connected devices (the signed-in login sessions, with browser, origin IP, and last seen) are visible in Settings > Devices & passkeys (in the Access group), where you can revoke one device or sign every device out. Terminals and other connections a device has open close at once when its login ends.
- **Adding a device**: with a passphrase configured, a signed-in browser can sign in another one from its … menu (Add a device) or Settings > Devices & passkeys. After step-up it shows a QR code, a code to type and a button that copies the link, at an address the new device can open. The code works once, for one browser, for two minutes. Both screens then show the same number, and nothing is signed in until you choose Allow. Many wrong codes, from any device, end a code nobody has used yet; make a new one then. Closing the dialog before Allow ends the code; after Allow, the new device finishes signing in unless someone went back on it first, and you can sign it out under Settings > Devices & passkeys. The new device gets its own login session, never the token or passphrase. In the TUI, the Web dashboard view of a running Tunnel shows such a code instead of the token's QR code, renews it while the view is open, and asks there: `A` allows, `N` refuses. While the code shows, `C` copies its link. The TUI is the local owner, so it needs no step-up. A `--read-only` Daemon makes no codes.
- **Session persistence**: login sessions are persisted to an owner-only `login_sessions.toml` in the app dir, so signed-in devices survive an `aoe serve` restart instead of being re-prompted for the passphrase. A passphrase change drops every persisted session, while running without a passphrase leaves the file as it is; set `auth.persist_sessions = false` to force re-authentication on every restart.
- **Passkeys**: with a passphrase configured, enrol one under Settings > Devices & passkeys. Sign-in needs HTTPS or `localhost` and an allowlisted origin; a passkey works only on its enrolled origin. Public keys live in owner-only `passkeys.json`. Changing the passphrase removes all passkeys and login sessions. Adding or removing a passkey requires step-up passphrase confirmation; passkey sign-in does not satisfy step-up.
- **Step-up elevation**: writes that can plant code for, or widen, the next session spawn require passphrase confirmation valid for 15 minutes. This covers the `sandbox` and `worktree` sections plus `acp.restrict_agents`, `skills.auto_propagate`, `session.smart_rename_model`, and `session.inherit_host_environment`. The gate is per field; ordinary preference writes need no elevation. Passkey sign-in does not satisfy step-up.
- **Local-only fields**: the agent-command surface and status-hook shell commands map names to arbitrary host commands, so the server rejects any PATCH touching them; they are editable only in the TUI on the host.

The Daemon removes `AOE_SERVE_TOKEN`, `AOE_SERVE_PASSPHRASE`, `AOE_CITYHALL_BUNDLE_TOKEN`, `AOE_DAEMON_TOKEN` and `AOE_DAEMON_PASSPHRASE` from its environment and the running tmux server at startup. If tmux refuses, `aoe serve` prints a warning. Existing panes keep any inherited values. Files readable by your OS user, including a host token file, remain readable by agents running as that user.

The server also sets `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, and `Referrer-Policy: no-referrer` (the last prevents token leaks via Referer).

### Plugin pages

A page that declares `split_view` starts at full size, and a session it opens shows in a pane below it. Close the pane to give the page its full size back. From 1024px wide, a button in the pane's header moves the session beside the page and back, and the browser remembers the choice for each page; from 768px to 1023px the session is always below. In a narrower window the page opens the session itself instead. Drag the divider, or focus it and use the arrow keys, to resize the panes.

A plugin page is framed with `sandbox="allow-scripts allow-downloads"`, plus the tokens for [web links](../plugin-api.md#web-links) when its plugin declares `browser_open`, and served under its own policy (see [Pages](../plugin-api.md#pages)), so its script runs in an opaque origin: it cannot read the dashboard's token, binding secret, storage or cookies, call the API, or navigate the dashboard; it can save files to the downloads folder, subject to the browser's download protections. The host inlines `/plugin-page-bridge.js` for a page that names it, and the page loads no other subresource. Because a frame load cannot send the device-binding header or the token, the dashboard first mints a page ticket. It lasts 60 seconds and authenticates only that page. With a passphrase, the ticket rides an `HttpOnly` cookie scoped to that page's URL, works only for the still-signed-in session that minted it, and never appears in the frame URL or document. With the token alone, where the browser may have dropped the cookie, the ticket is in the frame URL and works once; the page can read it, but only after it is used. That route is the only one framable, and only by the dashboard.

### DNS rebinding

`aoe serve` checks `Host` and browser `Origin` before authentication. An unlisted host, or an origin neither allowlisted nor on the same host and effective port, receives `403 Forbidden`. This includes default ports and bracketed IPv6. Requests without `Origin` skip only the origin check; `Origin: null` is refused and cannot be allowlisted.

Automatic hosts include `localhost`, `127.0.0.1`, `::1`, a concrete bind address and routable IP literals. A browser origin for an IP literal must still match that host's exact authority. Unspecified, link-local and multicast addresses cannot be trusted or explicitly allowlisted. Remote tunnels add their public hostname and HTTPS origin.

A wildcard bind is reachable by LAN or tailnet **IP** without another flag. Hostnames, including mDNS, MagicDNS and custom tunnel names, require an explicit allowlist entry:

```bash
aoe serve --host 0.0.0.0 --allowed-host my-box.tailnet.ts.net
```

### `--allowed-host` for a reverse proxy or custom tunnel

Declare the public hostname with `--allowed-host`. Standard HTTP/HTTPS origins on ports 80/443 are derived automatically; add the full `--allowed-origin` for a nonstandard port:

```bash
aoe serve --host 127.0.0.1 --behind-proxy \
  --allowed-host aoe.example.com \
  --allowed-origin https://aoe.example.com:8443
```

Both flags are repeatable and replayed across `aoe serve --restart`.

### Safe usage patterns

- **Localhost** (`aoe serve`): same security as the TUI.
- **Remote via tunnel** (`aoe serve --remote`): encrypted via HTTPS. Recommended for phone access.
- **Over Tailscale/WireGuard** (`aoe serve --host 0.0.0.0 --dangerously-allow-plaintext-remote`): the VPN encrypts traffic, but aoe cannot verify that, so the opt-out is required; reach it at `http://<tailnet-or-lan-ip>:8080`.
- **Tailnet only** (`aoe serve --tailnet`): HTTPS from `tailscale serve`, reachable only inside your tailnet.
- **Behind a reverse proxy** (`--auth=passphrase --behind-proxy`): TLS terminated upstream; passphrase is the only human gate.
- **Read-only** (`aoe serve --remote --read-only`): monitor without input.

### Dangerous (blocked)

- `aoe serve --host 0.0.0.0` on public WiFi without a VPN: unencrypted HTTP, which is why it is refused with `426` unless you pass `--dangerously-allow-plaintext-remote`.
- `aoe serve --auth=none` or `--no-auth` on any bind: refuses to start without `--behind-proxy` or `--tailnet`. The CLI needs no token over the owner-only Unix socket.
- `aoe serve --auth=none --remote` or `--auth=passphrase --remote`: refuses to start.

## Switching between servers

Each computer that runs `aoe serve` has its own dashboard. The switcher beside **Settings**, at the bottom of the session list, shows the server you are on. It lists the servers you saved and opens the one you choose, with its own sign-in. **Add server** asks for a name and an address; without `https://` or `http://`, an IP address, a name without a dot such as `localhost`, or a name that ends in `.local`, `.lan`, `.home.arpa` or `.internal` gets `http://` unless its port is 443, and any other name `https://`. Settings > Security > **Other servers** removes one. **Name this server** there names the one you are on, at every address you open it at.

Only names and addresses are stored: no sign-in is, and nothing is sent to the other servers. Each server keeps its own list, so add this one there too to switch back. A change asks for the passphrase if you have one.

Give each server its own host name, such as its Tailscale name. Browsers share cookies between the ports of one host name, so two dashboards at `localhost:8080` and `localhost:8081` can sign each other out; **Add server** refuses such an address. If you open the dashboard at a host name that a saved server has too, the switcher shows that server greyed out and says why.

## Installing as a PWA

Install the dashboard as a Progressive Web App: Chrome's **Install Agent of Empires**, Safari's **File > Add to Dock**, iOS **Share > Add to Home Screen**, or Android's install prompt. Use a stable Funnel or named-Cloudflare URL; a quick-tunnel URL changes on restart.

On an iPhone with iOS 26 or later, the strip behind the clock follows the theme. An app added by an older version keeps a black strip: remove it from the Home Screen and add it again from Safari, then sign in and turn on notifications again.

`aoe serve` keeps the Daemon running in the background; stop it with `aoe serve --stop`. The PWA returns to the last session or plugin page on that device, or the dashboard if neither was open or it is gone. Stopping a foreground or background Daemon exits within about five seconds with open tabs, or a few seconds later if it was still starting; clients receive `1001` (going away) and reconnect when a new Daemon runs. A data migration that a stop interrupts runs again at the next start.
