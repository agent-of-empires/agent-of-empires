# Controlling AoE over MCP

The daemon can serve a [Model Context Protocol](https://modelcontextprotocol.io) server, so an agent can work with AoE Sessions through typed tools instead of scraping `aoe` CLI output. This is separate from [MCP Servers](mcp-servers.md), which forwards your own servers to the agents AoE launches.

## Turn it on

The server is off by default. Turn on **Let other apps control AoE** in Settings, or add this to `config.toml`:

```toml
[mcp]
enabled = true
```

The daemon reads this global setting at startup. With it enabled, a fresh CLI or TUI acquisition opens the existing TCP API on loopback with token authentication, unless the registered `aoe.web` plugin is disabled. This includes MCP over Streamable HTTP at `/mcp`. Builds with the `web` Cargo feature also serve the dashboard. It does not request a LAN bind, and it opens a tunnel only when `[serve] remote` is on (see the [`[serve]` settings](configuration.md#serve)). Passphrase and CityHall protections still apply.

The private local runtime and `aoe plugin enable aoe.web` remain available while that plugin is disabled. Re-enabling it does not promote an existing private daemon. With readable global configuration, explicit TCP starts remain rejected until the plugin is enabled.

For an already-running TCP daemon, use `aoe serve --restart` to apply the setting. Restart preserves the recorded launch mode: it does not promote a core-only daemon. To enable TCP on a running core-only daemon, explicitly run `aoe serve --daemon`. This replaces the managed daemon and disconnects its clients; reconnect them afterwards.

### When configured TCP cannot start

A configured TCP startup failure is reported without automatically starting a core-only daemon. For example, an occupied listener port makes CLI reads fail and leaves the TUI disconnected. AoE does not silently drop the configured MCP service to keep local reads working.

Free the port or repair the reported startup failure, then retry the CLI command or press `r` in the TUI to reconnect.

If global settings or application state cannot be loaded, fresh automatic acquisition fails instead of choosing default service settings. Explicit serving and restart retain their selected launch mode and existing configuration-recovery behavior. Explicit TCP recovery may use default runtime settings, including when an unreadable configuration contains a Web-disable setting. Use `--core-only` for recovery without TCP.

To work intentionally without TCP, run `aoe serve --core-only --daemon`, then retry the command or reconnect the TUI. MCP remains unavailable on that daemon. Restart preserves core-only mode; after freeing the port, run `aoe serve --daemon` to explicitly promote it back to TCP.

## Connect an agent

On the daemon's host, run:

```bash
aoe mcp config
```

It prints an `mcpServers` entry for the running daemon: its `/mcp` URL, preferring loopback when available, and, when the daemon uses token authentication, an `Authorization: Bearer` header carrying its current token.

```json
{
  "mcpServers": {
    "aoe": {
      "type": "http",
      "url": "http://127.0.0.1:8080/mcp",
      "headers": {
        "Authorization": "Bearer <token>"
      }
    }
  }
}
```

The daemon keeps no MCP session, so every request must carry the `2026-07-28` per-request metadata (the `MCP-Protocol-Version` header and `params._meta`); a client on an older MCP version is refused. Paste it into the agent's user-level MCP configuration, for example `claude mcp add --scope user`. Do not put it in a project `.mcp.json`: sandboxed Sessions mount the project, so the daemon token would be readable inside the container, and the token would risk version control. The token grants full control of AoE, including starting unsandboxed Sessions.

AoE never forwards HTTP or SSE MCP servers on a loopback host, on the daemon's own address, or carrying the daemon token in the URL or a header into sandboxed structured Sessions. Stdio servers are not checked: do not put the token in a stdio server's arguments or environment. Other MCP servers still forward as described in [MCP Servers](mcp-servers.md).

Before printing, the command asks the running daemon whether it serves `/mcp`, because the daemon applies `[mcp] enabled` only at startup. If you turned the setting on after the daemon started, it warns that `/mcp` is not served yet and that `aoe serve --restart` applies it; if you turned it off, it notes that the route goes away at the next restart. If the daemon is rate-limiting authentication from your address after repeated failed attempts (HTTP 429), it warns that it could not confirm the route; wait for the 15-minute lockout to end and run the command again. Without a running daemon it exits non-zero and tells you how to start one.

### Authentication modes

| Daemon | Entry |
| --- | --- |
| Token authentication, no passphrase (the default) | URL plus the `Authorization: Bearer` header |
| `--auth passphrase`, with or without `--behind-proxy` | None: the login wall covers every TCP caller, including loopback, and `/mcp` accepts only a browser login session. A Session AoE launches is the exception: its own [scoped credential](#sessions-launched-by-aoe) passes the login on `/mcp`. The command exits non-zero. Restart with `--auth token` and without `--passphrase` |
| Token authentication plus a passphrase, including `--remote` | None: `/mcp` still requires the login session cookie, so a bearer token is not enough. The command exits non-zero. `--remote` cannot drop its passphrase |
| `--auth none` with `--behind-proxy` | URL only |
| `aoe serve --core-only` | None: a core-only daemon does not listen on TCP |

If the daemon refuses the printed credential, for example because the token rotated at that moment, the command exits non-zero instead of printing an entry that cannot connect.

## Tools

The tools and their arguments are listed in the [HTTP API reference](../api.md#mcp-server). Every tool returns structured content with an output schema.

## Sessions launched by AoE

With the setting on, a Session AoE launches under Claude Code gets the `aoe` server itself, with no `aoe mcp config` and no entry to paste. Its tools identify the Session (`whoami`), report to the Session that started it (`send_to_parent`) and drive the Sessions it started (`create_session`, `list_sessions` with `children_of`, `send`, `read_output`, `wait_for`). A host Session gets the entry only when the daemon has an HTTP address a host can use: a loopback or wildcard bind, or a specific address with `--dangerously-allow-plaintext-remote`. Without one, the daemon withholds its URL and the Session gets no entry even with the setting on.

The entry carries a credential that belongs to that Session alone. Unlike the pasted token, it works under `--auth passphrase` and `--behind-proxy`, because the daemon accepts it without the passphrase login on `/mcp`. It therefore reaches only the Session itself and the Sessions it started, plus its parent through `send_to_parent`, and `suggest_session` is not offered. The details and the limits of that scope are in the [HTTP API reference](../api.md#mcp-server). Anyone who obtains the credential, for example from the agent's environment, can use it from any address that reaches the daemon, so treat a Session's environment as holding it.

A server you configured under the key `aoe` is left alone and no entry is added. To stop a Session getting the server, switch the key `aoe` off for a profile, project or Session, or globally, as described in [Switching servers on and off](mcp-servers.md#switching-servers-on-and-off). Agents other than Claude Code and terminal-view Sessions get no entry; connect those by hand as described above. A sandboxed Session cannot use `create_session`, since the new Session could run outside the sandbox. It gets the entry only over the sandbox HTTP address (a wildcard bind, `host.containers.internal` in the allowed hosts and plaintext remote access enabled, see [MCP Servers](mcp-servers.md)). The plugin socket does not carry `/mcp`, and AoE never forwards a daemon address or token into a sandbox, so a sandboxed Session without that address has no `aoe` server and cannot be connected by hand either.

## Known limits

- The daemon must already be running. Connecting an MCP client does not start it.
- `aoe mcp config` targets the daemon on this machine, preferring its loopback address when available; a daemon bound only to a LAN or Tailscale address uses that address, which works only if the daemon started with `--dangerously-allow-plaintext-remote`. Without it the daemon answers plain HTTP from that address with `426`, and the command exits non-zero instead of printing an entry. It does not read `--daemon-url` or `AOE_DAEMON_URL`.
- A passphrase login wall, including `--auth passphrase` and `aoe serve --remote`, covers loopback. `/mcp` accepts that login only as a browser session cookie, so the command exits non-zero instead of printing an entry. Sessions AoE launches are the exception: they carry their own [scoped credential](#sessions-launched-by-aoe).
- A pasted token entry stops working after the daemon rotates its token. Run `aoe mcp config` again to get the current one.
- A full-access MCP client (one holding the daemon token, or on the private socket) has the same access as you at the keyboard. AoE adds no per-tool permissions for it; the agent's own tool rules decide what it may call. A Session's scoped credential is the exception: it has a tool allowlist and is confined to its own Session tree, plus its parent through `send_to_parent`.
