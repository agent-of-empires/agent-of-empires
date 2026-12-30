# MCP Servers

AoE forwards your configured [MCP](https://modelcontextprotocol.io) servers to structured-view agents when a session starts. Without this, structured-view sessions reach no MCP servers at all, except the ones in Codex's own config, which Codex loads itself. Terminal sessions run the agent's own CLI, which loads MCP config its own way.

## Configuration

Manage AoE-owned servers with `aoe mcp add`, `aoe mcp edit` and `aoe mcp remove` (see the [CLI reference](../cli/reference.md#aoe-mcp)), or edit `mcp.json` directly. Create `mcp.json` in the AoE app directory (`$XDG_CONFIG_HOME/agent-of-empires/mcp.json` on Linux, `~/.agent-of-empires/mcp.json` otherwise). It uses the standard `mcpServers` shape for the fields AoE forwards:

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "mcp-server-filesystem",
      "args": ["--root", "/home/me/projects"],
      "env": { "LOG_LEVEL": "info" }
    },
    "github": {
      "type": "http",
      "url": "https://api.example.com/mcp",
      "headers": { "Authorization": "Bearer ghp_..." }
    }
  }
}
```

Each entry is **stdio** (the default; `command` required, `args` and `env` optional), **http**, or **sse** (`url` required, `headers` optional). The same list is forwarded for fresh and resumed sessions, but only the agent-native layer of a resumed conversation is read from the store it recorded rather than from the current entry.

For remote servers, AoE expands `${NAME}` in header values from the effective session environment (profile environment and `before_session` hook values), then forwards the resulting URL and headers through ACP. It does not inherit the daemon environment wholesale. Sandboxed sessions pass no host environment to this expansion step, so their references remain unresolved. Sandboxed sessions also never receive servers on a loopback host or the daemon's own address, or carrying the daemon token (see [Controlling AoE over MCP](mcp-control.md)). If a reference is missing, AoE logs only the server, header, and variable names; an unresolved `Authorization` header is omitted so the receiving agent can use URL-based auth, while unresolved non-Authorization placeholders remain literal. Project-local `.mcp.json` headers are not expanded because repo trust review shows header names, not referenced environment variables; the server remains configured and its unresolved `Authorization` header is omitted.

ACP has no field for an MCP server's OAuth grant, refresh token, or credential-store reference, so AoE does not transfer OAuth credentials from a native CLI config or store. For a server AoE owns that asks for OAuth, log in through AoE instead (see [Logging in to servers](#logging-in-to-servers)). Otherwise the receiving agent may authenticate independently, or you can configure a valid static header (for example, `Authorization: Bearer <token>`).

## Layers and precedence

Servers come from up to four sources, merged per server name:

```text
agent-native  <  mcp.json (global)  <  profile mcp.json  <  project-local .mcp.json (trusted)
```

- **Agent-native config** is read (never written) so you need not copy servers in: `~/.claude.json` (`mcpServers`), `~/.gemini/settings.json` (transport chosen by which key the entry sets), and `~/.codex/config.toml` (`[mcp_servers.<name>]`, honoring Codex's `enabled` flag and, for the session's working directory, Claude's per-project `disabledMcpServers` from `/mcp`). Claude's directory is the one the launched CLI reads: the store the conversation recorded, then a `session.agent_config_dir` entry, then `CLAUDE_CONFIG_DIR` from the session's environment, then from AoE's own, then `~`; a recorded store outranks the entry because a conversation resumes in the store it was captured in, see [Native Session Resume](session-resume.md#swapping-the-engine-on-a-restart). The dashboard and `aoe mcp list` resolve per agent rather than per conversation, so they read the entry without that first tier. A `session.agent_config_dir` entry for Codex moves its file to `<dir>/config.toml`, the directory exported as `CODEX_HOME`. A hook-only `CODEX_HOME` is ignored.
  For native files and `~/` paths in `session.agent_config_dir`, the dashboard and `aoe mcp list` use the profile's `HOME`. Host sessions use the launch environment after `before_session`. Set an absolute `HOME` in the profile if changing it would move an approved agent hook file.
  If `HOME` is missing or relative, the built-in MCP reader uses AoE's home for both listing and forwarding. With a relative `HOME`, AoE skips exporting `session.agent_config_dir` to the agent when starting a Structured session on the host, so the agent may read a different file.
  Codex loads its own config itself, so AoE lists a server whose winning definition is `agent-native:codex` but does not forward it. If Codex opens a different config from the one AoE read (a `CODEX_HOME` from the profile environment with no entry, say, or a sandbox with an older copy), a server only AoE's file defines is listed but unavailable in the session. Add it to `mcp.json` (the profile's, if only that profile is affected) to have AoE forward it; a Codex session whose own config also defines it then reports a failed MCP startup.
- **`<app_dir>/profiles/<name>/mcp.json`** adds to or overrides the global file for sessions under that profile. A missing file is normal.
- **Project-local `.mcp.json`** at the repository root is highest, but only after you trust the repo (see below).

Each override is logged.

## Rewriting the forwarded set

A plugin holding the `mcp.rewrite` capability can drop and replace servers per session, usually to route host credentials through a gateway instead of handing them to a sandbox. The hook is documented in [Plugin API](../plugin-api.md#hooks). AoE does not copy host MCP definitions into a Claude sandbox's agent store (`.mcp.json` files inside the copied Claude `plugins/` directory are copied as they are), but other agents' MCP-bearing config files are still copied into their sandbox stores verbatim, so the hook alone does not keep host MCP secrets out of those sandboxes.

## Plugin-served servers

With `[mcp] enabled`, Claude Code and OMP Sessions also get AoE's own `aoe` server, limited by its `[mcp] access` level, by default to the Session, the Sessions it started and its siblings; see [Controlling AoE over MCP](mcp-control.md#sessions-launched-by-aoe). It is listed under Built-in servers in `aoe mcp list` and in the dashboard's MCP controls, and switched like any other server.

A plugin holding the `mcp.serve` capability can offer MCP servers to your sessions. They appear in the agent as `<plugin id with . as _>__<server>`, for example `acme_tools__docs`, or under the bare server name if the plugin chooses, and their provenance is `plugin:<plugin id>`. A plugin entry replaces any entry of the same key from your own files; AoE notifies you when an offered entry does, but not when a rewrite hook replaces one. AoE forwards the agent's calls to the plugin and gives the agent a credential that opens only that server for that session.

They are listed and switchable as described in [Switching servers on and off](#switching-servers-on-and-off). Terminal-view sessions get none. They do not need `mcp.enabled`. Sandboxed sessions on Linux reach them through a socket AoE mounts into the container, with no setup. When a sandbox cannot use that socket (not Linux, a VM-backed runtime such as Docker Desktop, a container created before the mount, a container user that cannot open it, an image without `node`, or a container AoE could not check, which it treats as unable), it falls back to an HTTP address only when the daemon admits it (a wildcard bind, `host.containers.internal` allowed, and plaintext remote access enabled); otherwise AoE notifies you instead of dropping the servers silently. Limits, covered runtimes and the protocol are in the [Plugin API](../plugin-api.md#serving-mcp-servers-api_version--26). A rewrite hook sees these entries with credential references, not values. For Claude Code and OMP the credential value lives in the agent's environment (inherited by its child processes; for OMP, a name containing `AUTH` keeps its stdio servers from being shared between sessions), not on its command line, and AoE does not forward it in any entry it did not create (a config file the agent loads itself, such as Claude Code's `~/.claude.json`, is not covered, see the Plugin API); other agents get no plugin-served servers, and AoE notifies you, because a literal credential would show on their command line. Pi is the exception: its adapter never connects MCP servers, so Pi sessions get no plugin-served servers and no notice, and plugins are not asked to serve them. Details are in the Plugin API.

## Switching servers on and off

A server can be switched off without deleting it. The switch applies to servers AoE owns: entries in the global or a profile `mcp.json` (CityHall-provided ones included), the `aoe` server AoE gives a Session itself, and plugin-served servers under the key `plugin:<plugin id>/<server name>`. The built-in `aoe` server uses the key `aoe` with the same layers, and an `aoe` entry in `mcp.json` shares that key, so one switch covers both. A name present in both the global and a profile `mcp.json` is one server with one switch. Agent-native and project-local `.mcp.json` servers cannot be switched.

The switch has its own layers, separate from the merge layers above. The most specific one that is set wins:

```text
Session  >  Project (registered)  >  Profile  >  global default (on)
```

An `mcp.json` server whose name starts with `plugin:` shares its key with plugin-served servers, so it is always forwarded and has no switch. An unset layer inherits. A layer's explicit value stays stored until you reset it, and resetting clears it so the layer inherits again. If another layer (agent-native or project-local `.mcp.json`) defines the same name, switching the server off leaves that layer's definition in effect: AoE forwards it, except one from Codex's own config, which Codex loads itself. `aoe mcp list` and the dashboard name the layer it still comes from. If a global, profile or Project layer cannot be read (a malformed `[mcp.toggles]` table or project registry; an unrelated wrong-typed setting in a profile `config.toml` does not count), only the Session's own choices still apply and every other server stays off, even one a wider layer switched on, the list shows a note saying so (a row an unread layer keeps off still shows the choice stored in a readable layer, marked as not applied, so you can reset it), and launch and respawn post an "MCP toggles could not be read" notice in the Session. If a Session's own stored row cannot be read, launch and respawn skip the Session layer (explicit Session choices are lost for that start, so a Session "off" can turn a server on) and post a notice in the Session. A workspace Session takes its Project layer from the Project registered at its launch repository. A change reaches running sessions as described in [Changes to running sessions](#changes-to-running-sessions). Forking a Session copies its Session toggles.

Where to set it:

- CLI: `aoe mcp enable|disable|reset <key>`. With no flag it writes the global layer. `-p/--profile <name>` writes a profile (only an explicit flag does; `AGENT_OF_EMPIRES_PROFILE` never selects the layer), `--project <path-or-name>` a registered Project (an exact registered path wins; an input that names one Project and is another Project's path is refused as ambiguous), `--session <exact id>` one Session. See the [CLI reference](../cli/reference.md#aoe-mcp).
- Dashboard: the **MCP servers** settings tab (global), Profile settings, the Edit project dialog, and the row menu of a structured-view Session (terminal-view Sessions get no forwarded servers). Browser writes need a recent passphrase; the local owner and the CLI do not. [CityHall client mode](web-dashboard.md#cityhall-client-mode) can neither read nor change toggles.

Plugin-served servers are listed by asking the running plugin worker, with a 5 second limit. The Global, Profile and Project views ask with no session; the Session view also passes the session id and the session's sandbox context, the same as at launch. AoE never starts a worker to list, so a plugin that is not running, or still starting, shows "plugin not running"; one that times out, fails or offers nothing shows "no answer from plugin". Both show once per plugin even when no key is stored for it. When one plugin's offers share a key (a prefixed `docs` and a bare `acme_tools__docs`), the enabled one wins, the prefixed one if both are on; every offer stays listed, and a loser is marked as losing the key collision and is not injected. Variants of one key count once against the 64-key limit, and a switch shared by several variants is marked as losing only when none of them is injected. A stored key whose plugin gave no answer is never pruned. A key matching no server, including a plugin key the plugin answered without, shows as "unknown server" with a remove action, and a reset removes it even if its text is no longer a valid key.

`aoe mcp list` reads toggle state from the local daemon. When the daemon is unreachable, or `--daemon-url` points at a remote one, it prints the local view with a "toggle state unavailable" note (naming the remote by scheme, host and port only) and no plugin rows.

## Changes to running sessions

When a change alters the servers a running structured-view session gets, AoE restarts that session's agent once no turn or subagent is running, resumes the conversation and posts an "MCP servers reloading" notice. A background command or a scheduled wake-up or monitor holds the restart back, and the session says that a change is pending. In a sandbox AoE cannot see a background command end, so it waits until the session has been quiet for a day. Other processes the agent started end with the restart.

This follows server switches, adding, editing or removing servers in the dashboard, logging in or out, and installing, removing, enabling or disabling a plugin that serves or rewrites servers. `aoe mcp add|edit|remove` and editing a file by hand are not watched: they apply at the next restart, whether you do that or one of the changes above causes it. An edited project `.mcp.json` also needs to be [approved again](#project-local-servers-need-repo-trust) first. Changing `[mcp] enabled` needs a daemon restart, not a session restart. An agent that cannot resume its conversation is not restarted; the session asks you to do it. Neither is a session started through the API with extra directories, environment values, or an agent or model the session does not store, which an automatic restart would drop, or one whose running worker has no readable record. A host session is not restarted while `sandbox.required` is on. If resuming fails after a restart, AoE reports the error rather than starting a new conversation; restarting the session yourself may then start one. If a plugin that serves or rewrites servers does not answer the comparison, an MCP config file or the server switches cannot be read, or the record of what the agent launched with is missing, the agent keeps its current servers and the session says so. A restart also fails when this happens between the comparison and the launch.

## Project-local servers need repo trust

A project stdio server would launch its `command` the moment a session starts, so opening a cloned, untrusted repo would be a zero-click way to run its code. It therefore sits behind the same trust gate as repository hooks.

Creating a session for a repo whose `.mcp.json` you have not approved shows a prompt listing each server's name, transport, command and arguments or URL, and the **names** of its env vars and headers. Values are never shown. Approving records trust. Declining creates the session without those servers. AoE checks the fingerprint at every session start, including env and header values, and skips servers whose fingerprint lacks approval.

In a host session, an approved repository `on_create` hook can add or replace servers without another prompt. AoE checks that `.mcp.json` still matches the creation review before the hook runs, then records the new fingerprint immediately after the hook succeeds. That check does not cover writes while the hook runs: any process that writes `.mcp.json` while `on_create` runs still gets its servers trusted, including a sandboxed session of the same repository. This window is accepted as the cost of letting hooks generate project servers. Sandboxed creates and linked worktree sessions use the normal approval process for changes in the source checkout.

AoE reads the file from the repository root. For a worktree session it reads the main checkout, and for a workspace it reads the launch repository. A `.mcp.json` generated inside a linked worktree is never read. A workspace agent runs in the workspace directory, so its project servers need absolute or `PATH`-resolved commands and absolute paths in their arguments. The TUI, CLI and dashboard require a fingerprinted review of the hook and MCP configuration before recording explicit approval. If that fingerprint changes before approval, creation is refused and the configuration must be reviewed again. Use a per-profile `mcp.json` for servers that should differ per worktree.

## Inspecting the effective set

Every surface redacts values: you see a server's command, args, or URL and the names of its env vars and headers, never their secrets.

```text
aoe mcp list                 # effective set for the default tool
aoe mcp list --agent gemini  # for a specific agent
aoe mcp list --json
```

The list is the servers AoE found, not a promise that each is available in a Session: a server from Codex's own config is loaded by Codex itself, so a listed one can be missing when the Session uses another Codex config (see [Layers and precedence](#layers-and-precedence)).

Each row shows the server name, transport, its winning provenance (`agent-native:claude`, `global`, `profile:<name>`, `project-local`), and which layers it shadowed.

`aoe mcp list` prints the same merged set, plus conflicts and servers kept after removal. Each row also carries its toggle state, and switched-off servers, plugin-served servers and stored keys matching no server get sections of their own; see [Switching servers on and off](#switching-servers-on-and-off).

Resolve conflicts and kept servers in the dashboard's **MCP servers** settings tab; in [CityHall client mode](web-dashboard.md#cityhall-client-mode) the tab is read-only, listing conflicts and kept servers without the resolve, keep and drop actions:

- **Conflicts.** AoE remembers the last definition it saw in an agent's native config. If that file changes on disk, the changed server is flagged and you choose what to record. Keeping AoE's version stores it in the global `mcp.json`, which outranks the native layer unless the server is switched off; both choices record the new definition as seen. AoE never writes back to an agent-native config. Neither choice settles what one Session gets: a global or profile server with the same name can still win there unless it is switched off, and a trusted project-local one can too. The dialog reports any global server of that name. Its profile and project warnings come from the served profile and the project in the Daemon's working folder, so they cannot speak for others.
- **Kept after removal.** A server that disappears from a native config is kept in view with a warning, so you can **keep** it (promoting it into the global `mcp.json`) or **drop** it. A profile or project-local server with the same name can still win in a Session. Neither keeping it nor keeping AoE's version of a conflict replaces a global server of the same name with different settings, and the dashboard disables the button and says why. Remove that global server first; one the CityHall bundle owns cannot be replaced. With a passphrase login, **keep** and keeping AoE's version need a recent passphrase in the browser, like adding a server; **drop** and the native version do not.
- **Bundle-provided.** A [CityHall config bundle](web-dashboard.md#the-cityhall-config-bundle) can add global HTTP servers; entries it owns are marked in `mcp.json` and replaced or removed on each apply, and cannot be edited, deleted, or overwritten by keeping or resolving a same-named server, through the API, CLI or dashboard.

That last-seen state lives in an owner-only `mcp_state.json` in the app directory, kept per native config file, so profiles that use different files do not report each other's servers. An upgrade assigns state recorded earlier to the config file in your home directory. If AoE cannot read `mcp_state.json` during that upgrade, or finds a folder or an unusable path where it has state for a config file, it does not start, and it tries again at the next start. A profile that uses a custom config directory or its own `HOME` no longer shows the conflicts and kept servers that were pending before the upgrade. A profile that uses the home directory file can still show servers from another config directory once, as kept after removal or as a conflict. Choose Drop, or the native version, to clear them. It stores secret values so a kept server still works, and redacts them everywhere they are displayed, so treat it as carefully as `mcp.json` itself: both can launch processes on your behalf.

Live connection status is not part of this surface. Logins are: see [Logging in to servers](#logging-in-to-servers).

## Logging in to servers

An http server that asks for OAuth can be logged in through AoE. An sse server, or an http server with a static `Authorization` header, cannot. The Daemon registers a client at the server (dynamic client registration only; a server that offers none is not supported yet), keeps the tokens, refreshes them and forwards the agent's calls with a fresh token, so the agent never sees one.

```text
aoe mcp login <name>    # log in; prints a URL and waits until the browser is back at aoe (--paste to paste instead)
aoe mcp logout <name>   # delete the login and revoke its tokens when the server offers revocation
aoe mcp auth            # list stored logins, without any secret (--json for scripts)
```

The dashboard's **MCP servers** settings tab has Log in, Log in again and Log out buttons on eligible servers, and the TUI command palette has "Log in to an MCP server". AoE asks a server whether it wants a login only when you ask: opening the tab sends nothing, so a server nobody has checked shows **Check login**. The check sends one request without credentials to the configured URL (and closes the MCP session that request may open), and the server's `401` with login metadata is what makes **Log in** appear. Starting a login checks the server as well. AoE remembers a definite answer for an hour and an unclear one for five minutes, so pressing **Check login** again does not ask every time. A server that answers successfully without one shows no login action. Any other answer (a `403` or `500`, say) leaves login support unknown, like an unreachable server, a timeout or missing metadata. When the check cannot tell the dashboard shows why and a **Check login** button that asks again; `aoe mcp login <name>` tries such a server anyway, and refuses one that needs none with "does not require login". A server with a stored login always offers **Log in again** and **Log out**. If removing the login fails, Log out reports the error and the login stays listed as needing a new login, so its tokens are no longer used. Servers switched off by a toggle get the same actions, since a login belongs to the server and not to the toggle. Sign in at the shown URL; the server sends the browser back to the Daemon, which finishes the login, and the dialog, palette or CLI says "Logged in" on its own. This works in every auth mode, `--remote` and tunnels included: the page the browser comes back to needs no Daemon login, and the one-time `state` of the pending login is what authorizes it. The Daemon address the browser comes back to is the tunnel URL, else the first `https` `--allowed-origin`, else (behind `--behind-proxy`) `https://` plus the first `--allowed-host` that is a name, else this host's loopback address, which only a browser on the Daemon's own host can use. When the login finishes, the tab that signed in returns to the dashboard on its own (the MCP settings page; with `--auth=passphrase` the daemon sends a hard page load through `/login`, so that tab may land on the dashboard home, still signed in). That tab cannot close itself, so swiping back from it returns to the login provider's page.

Pasting is the fallback. When the Daemon knows no address the browser can reach, the browser ends on an address that does not load; copy that full address and paste it back. That happens behind `--behind-proxy` without an `https` `--allowed-origin` and without an `--allowed-host` name, and for a Daemon bound to `0.0.0.0` (or another LAN address) without a tunnel or `https` `--allowed-origin` when you log in from another device, since the only address it knows is this host's loopback. Cancelling a login withdraws it only while the Daemon still holds it as pending, so a browser that finishes signing in afterwards stores nothing; once the Daemon has accepted the browser's return, a cancel is refused ("No pending login attempt with that id") and the login still finishes and is stored. You can also choose it: "Having trouble? Paste the address instead" in the dashboard, `p` in the TUI, `aoe mcp login <name> --paste` in the CLI.

The server's metadata must name the configured URL as its resource: `https://example.com/mcp/` and `https://example.com/mcp` are different resources, while an explicit default port, host case or `..` segments are not. The authorization server's URLs must be `https`. Unless the MCP server itself is on a loopback or private address, a name that resolves to a loopback or private address is refused, checked on the addresses the connection uses; the server's own host is exempt. A server counts as private only when its URL is an IP address literal: for a server reached by a name that resolves to a private address, an authorization server on another private host is refused, while the server's own host stays allowed.

Logging in or out reaches running sessions as described in [Changes to running sessions](#changes-to-running-sessions).

Which servers qualify:

- AoE-owned http servers: the global or a profile `mcp.json`, and a trusted project's `.mcp.json`.
- Not agent-native servers (log in with the agent), not stdio servers, and not an entry with a static `Authorization` header, which AoE leaves alone.
- Project-local servers log in with `aoe mcp login <name> --project <path-or-name>`; the dashboard and TUI cannot offer them yet. `-p/--profile` picks the profile whose servers are resolved; the TUI uses the profile it shows.
- When several layers define a name, the definition sessions use is logged in: a profile's over the global one, and with `--project` a project's over both. `aoe mcp logout` takes `--global`, `-p <profile>` or `--project <path-or-name>` to pick between same-named logins. See the [CLI reference](../cli/reference.md#aoe-mcp-login).

Tokens live in an owner-only `mcp_auth.json` in the app directory. It is plain JSON like `mcp.json`, so treat it as carefully. Every session reaches a logged-in server through a Daemon proxy: its entry points at the Daemon with a credential that opens only that server for that session, and one refresh is shared by all sessions. The entry keeps the server's own `X-` headers (from `aoe mcp add --header` or a rewrite hook), and the proxy passes `X-` and `Mcp-` headers on to the server, except `X-AoE-*`, `X-Forwarded-*` and `X-Real-IP`; other headers such as `Cookie` are not forwarded. Only agents that take a credential by reference in MCP entries (Claude Code, and OMP by naming the variable) get proxied logins; any other agent gets the entry as configured, without the login, and the session shows a notice saying the server is not logged in for that agent.

A host session gets the same: when the Daemon serves no proxy the session can reach (its MCP session secret did not load, or it has no address the session may use), the server is forwarded as configured, without its login, with a session notice. Sandboxed sessions reach the proxy through the same socket as plugin-served servers, with the same preconditions (see [Plugin-served servers](#plugin-served-servers)), and the forwarder sends the server's own `X-` headers along. Where no socket route exists (not Linux, a VM-backed runtime and so on), the server is dropped with a session notice instead of being forwarded without its login. These notices appear in the session's own view and list at most eight server names. Behind a passphrase login the proxy admits only callers on the Daemon's own host: a connection from a loopback address that carries none of the proxy headers (`X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto`, `Forwarded`, `X-Real-IP`, `CF-Connecting-IP`, `CF-Ray`, `CDN-Loop`, `Via`) is a local agent, also under `--behind-proxy`, while a request that went through a proxy or tunnel counts by the client the proxy names, never by its loopback hop. A reverse proxy in front of the Daemon must therefore add at least one of those headers, as the common ones do. With a passphrase login a sandbox reaches a login only through the socket, never through the sandbox HTTP address; without one, a sandbox whose socket route is unavailable falls back to the sandbox HTTP address when that address is enabled.

A repeated upstream `401` is relayed to the caller as it is and does not change the login state. The proxy does not pass the server's `WWW-Authenticate` header on, so the agent does not start an OAuth login of its own against the proxy. When the server rejects a token and the login holds no refresh token, the call is refused with the message that names the login command instead, unless the proxy would not replay that call (a tool call, say), which gets the server's own answer. When the server refuses a token refresh in a way that requires logging in again, the login is marked "login required": the dashboard shows a badge, AoE sends a notification, and calls through the proxy are refused with a message naming the command that fixes it, with `-p` or `--project` when the login needs one. Run it, then respawn the sessions. A read-only Daemon runs no plugin host, so it sends no notification; the refusal still names the command. A login whose server definition no longer uses OAuth (for example because a static `Authorization` header was added, its transport or URL changed, the server was removed, or the project's `.mcp.json` is not trusted) is marked as `unused` in `aoe mcp auth` and can be removed with `aoe mcp logout`. That status reflects current config eligibility rather than whether an already-running session still uses the login. [CityHall client mode](web-dashboard.md#cityhall-client-mode) has no login.

## Capability gating and errors

`stdio` works everywhere. `http` and `sse` servers are forwarded only when the agent advertises support in its handshake, and are otherwise dropped with a log warning rather than sending a request the agent would reject.

A missing `mcp.json` or native config forwards nothing. A malformed file, or one broken entry inside it, is logged and skipped without blocking sessions; check `debug.log` in the app directory when a configured server does not appear.
