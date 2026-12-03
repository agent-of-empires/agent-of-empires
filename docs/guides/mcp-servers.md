# MCP Servers

AoE forwards your configured [MCP](https://modelcontextprotocol.io) servers to structured-view agents when a session starts. Without this, structured-view sessions reach no MCP servers at all. Terminal sessions run the agent's own CLI, which loads MCP config its own way.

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

ACP has no field for an MCP server's OAuth grant, refresh token, or credential-store reference, so AoE does not transfer OAuth credentials from a native CLI config or store. The receiving agent may authenticate independently; otherwise configure a valid static header (for example, `Authorization: Bearer <token>`).

## Layers and precedence

Servers come from up to four sources, merged per server name:

```text
agent-native  <  mcp.json (global)  <  profile mcp.json  <  project-local .mcp.json (trusted)
```

- **Agent-native config** is read (never written) so you need not copy servers in: `~/.claude.json` (`mcpServers`), `~/.gemini/settings.json` (transport chosen by which key the entry sets), and `~/.codex/config.toml` (`[mcp_servers.<name>]`, honoring Codex's `enabled` flag and, for the session's working directory, Claude's per-project `disabledMcpServers` from `/mcp`). Claude's directory is the one the launched CLI reads: the store the conversation recorded, then a `session.agent_config_dir` entry, then `CLAUDE_CONFIG_DIR` from the session's environment, then from AoE's own, then `~`; a recorded store outranks the entry because a conversation resumes in the store it was captured in, see [Native Session Resume](session-resume.md#swapping-the-engine-on-a-restart). The dashboard and `aoe mcp list` resolve per agent rather than per conversation, so they read the entry without that first tier. A `session.agent_config_dir` entry for Codex moves its file to `<dir>/config.toml`, the directory exported as `CODEX_HOME`. A `CODEX_HOME` or `HOME` set only by a hook, with no entry, is not followed.
- **`<app_dir>/profiles/<name>/mcp.json`** adds to or overrides the global file for sessions under that profile. A missing file is normal.
- **Project-local `.mcp.json`** at the repository root is highest, but only after you trust the repo (see below).

Each override is logged.

## Rewriting the forwarded set

A plugin holding the `mcp.rewrite` capability can drop and replace servers per session, usually to route host credentials through a gateway instead of handing them to a sandbox. The hook is documented in [Plugin API](../plugin-api.md#hooks). AoE does not copy host MCP definitions into a Claude sandbox's agent store (`.mcp.json` files inside the copied Claude `plugins/` directory are copied as they are), but other agents' MCP-bearing config files are still copied into their sandbox stores verbatim, so the hook alone does not keep host MCP secrets out of those sandboxes.

## Plugin-served servers

With `[mcp] enabled`, Claude Code Sessions also get AoE's own `aoe` server, limited to the Session and the Sessions it started; see [Controlling AoE over MCP](mcp-control.md#sessions-launched-by-aoe). It is not shown by `aoe mcp list` or the dashboard either.

A plugin holding the `mcp.serve` capability can offer MCP servers to your sessions. They appear in the agent as `<plugin id with . as _>__<server>`, for example `acme_tools__docs`, or under the bare server name if the plugin chooses, and their provenance is `plugin:<plugin id>`. A plugin entry replaces any entry of the same key from your own files; AoE notifies you when an offered entry does, but not when a rewrite hook replaces one. AoE forwards the agent's calls to the plugin and gives the agent a credential that opens only that server for that session.

They are listed and switchable as described in [Switching servers on and off](#switching-servers-on-and-off). Terminal-view sessions get none. They do not need `mcp.enabled`. Sandboxed sessions on Linux reach them through a socket AoE mounts into the container, with no setup. When a sandbox cannot use that socket (not Linux, a VM-backed runtime such as Docker Desktop, a container created before the mount, a container user that cannot open it, an image without `node`, or a container AoE could not check, which it treats as unable), it falls back to an HTTP address only when the daemon admits it (a wildcard bind, `host.containers.internal` allowed, and plaintext remote access enabled); otherwise AoE notifies you instead of dropping the servers silently. Limits, covered runtimes and the protocol are in the [Plugin API](../plugin-api.md#serving-mcp-servers-api_version--26). A rewrite hook sees these entries with credential references, not values. For Claude Code the credential value lives in the agent's environment (inherited by its child processes), not on its command line, and AoE does not forward it in any entry it did not create (a config file Claude Code loads itself is not covered, see the Plugin API); other agents get no plugin-served servers, and AoE notifies you, because a literal credential would show on their command line. Details are in the Plugin API.

## Switching servers on and off

A server can be switched off without deleting it. The switch applies to servers AoE owns: entries in the global or a profile `mcp.json` (CityHall-provided ones included), the `aoe` server AoE gives a Session itself, and plugin-served servers under the key `plugin:<plugin id>/<server name>`. The built-in `aoe` server uses the key `aoe` with the same layers, and an `aoe` entry in `mcp.json` shares that key, so one switch covers both. A name present in both the global and a profile `mcp.json` is one server with one switch. Agent-native and project-local `.mcp.json` servers cannot be switched.

The switch has its own layers, separate from the merge layers above. The most specific one that is set wins:

```text
Session  >  Project (registered)  >  Profile  >  global default (on)
```

An `mcp.json` server whose name starts with `plugin:` shares its key with plugin-served servers, so it is always forwarded and has no switch. An unset layer inherits. A layer's explicit value stays stored until you reset it, and resetting clears it so the layer inherits again. If another layer (agent-native or project-local `.mcp.json`) defines the same name, a switched-off server is still forwarded from that layer; `aoe mcp list` and the dashboard say so. If a global, profile or Project layer cannot be read (a malformed `[mcp.toggles]` table or project registry; an unrelated wrong-typed setting in a profile `config.toml` does not count), servers without an explicit choice stay off, the list shows a note saying so, and launch and respawn post an "MCP toggles could not be read" notice in the Session; an explicit "on" still wins. If a Session's own stored row cannot be read, launch and respawn skip the Session layer (explicit Session choices are lost for that start, so a Session "off" can turn a server on) and post a notice in the Session. A workspace Session takes its Project layer from the Project registered at its launch repository. A change applies when the session's agent next starts. Forking a Session copies its Session toggles.

Where to set it:

- CLI: `aoe mcp enable|disable|reset <key>`. With no flag it writes the global layer. `-p/--profile <name>` writes a profile (only an explicit flag does; `AGENT_OF_EMPIRES_PROFILE` never selects the layer), `--project <path-or-name>` a registered Project (an exact registered path wins; an input that names one Project and is another Project's path is refused as ambiguous), `--session <exact id>` one Session. See the [CLI reference](../cli/reference.md#aoe-mcp).
- Dashboard: the **MCP servers** settings tab (global), Profile settings, the Edit project dialog, and the row menu of a structured-view Session (terminal-view Sessions get no forwarded servers). Browser writes need a recent passphrase; the local owner and the CLI do not. [CityHall client mode](web-dashboard.md#cityhall-client-mode) can neither read nor change toggles.

Plugin-served servers are listed by asking the running plugin worker, with a 5 second limit. The Global, Profile and Project views ask with no session; the Session view also passes the session id, but not the session's sandbox state, so a plugin whose offer depends on that state may list differently than it serves at launch. AoE never starts a worker to list, so a plugin that is not running, or still starting, shows "plugin not running"; one that times out, fails or offers nothing shows "no answer from plugin". Both show once per plugin even when no key is stored for it. A stored key whose plugin gave no answer is never pruned. A key matching no server, including a plugin key the plugin answered without, shows as "unknown server" with a remove action, and a reset removes it even if its text is no longer a valid key.

`aoe mcp list` reads toggle state from the local daemon. When the daemon is unreachable, or `--daemon-url` points at a remote one, it prints the local view with a "toggle state unavailable" note (naming the remote by scheme, host and port only) and no plugin rows.

## Project-local servers need repo trust

A project stdio server would launch its `command` the moment a session starts, so opening a cloned, untrusted repo would be a zero-click way to run its code. It therefore sits behind the same trust gate as repository hooks.

Creating a session for a repo whose `.mcp.json` you have not approved shows a prompt listing each server's name, transport, command and arguments or URL, and the **names** of its env vars and headers. Values are never shown. Approving records the trust; declining creates the session without those servers. The trust fingerprint includes env and header values, so rotating a secret re-prompts, and trust is re-checked on every session start, with changed servers skipped until you approve again.

The file is read from the repository root (for a worktree session, the main repository it was created from; for a workspace, the repository it was launched from), so the servers you reviewed are the servers forwarded. A workspace agent runs in the workspace directory, so its project servers need absolute or `PATH`-resolved commands and absolute paths in their arguments. TUI, CLI, and dashboard session creation all require a fingerprinted review of the exact hook and MCP configuration before approval; if that fingerprint changes, creation is refused and the configuration must be reviewed again. Per-worktree divergence remains unsupported, so use a per-profile `mcp.json` for servers that should differ per worktree.

## Inspecting the effective set

Every surface redacts values: you see a server's command, args, or URL and the names of its env vars and headers, never their secrets.

```text
aoe mcp list                 # effective set for the default tool
aoe mcp list --agent gemini  # for a specific agent
aoe mcp list --json
```

Each row shows the server name, transport, its winning provenance (`agent-native:claude`, `global`, `profile:<name>`, `project-local`), and which layers it shadowed.

`aoe mcp list` prints the same merged set, plus conflicts and servers kept after removal. Each row also carries its toggle state, and switched-off servers, plugin-served servers and stored keys matching no server get sections of their own; see [Switching servers on and off](#switching-servers-on-and-off).

Resolve conflicts and kept servers in the dashboard's **MCP servers** settings tab; in [CityHall client mode](web-dashboard.md#cityhall-client-mode) the tab is read-only, listing conflicts and kept servers without the resolve, keep and drop actions:

- **Conflicts.** AoE remembers the last definition it saw in an agent's native config. If that file changes on disk, the changed server is flagged and you pick a side. Keeping AoE's version stores it in the global `mcp.json`, which outranks the native layer; choosing the native version accepts the new definition. AoE never writes back to an agent-native config.
- **Kept after removal.** A server that disappears from a native config is kept in view with a warning, so you can **keep** it (promoting it into the global `mcp.json`) or **drop** it.
- **Bundle-provided.** A [CityHall config bundle](web-dashboard.md#the-cityhall-config-bundle) can add global HTTP servers; entries it owns are marked in `mcp.json` and replaced or removed on each apply, and cannot be edited, deleted, or overwritten by keeping or resolving a same-named server, through the API, CLI or dashboard.

That last-seen state lives in an owner-only `mcp_state.json` in the app directory. It stores secret values so a kept server still works, and redacts them everywhere they are displayed, so treat it as carefully as `mcp.json` itself: both can launch processes on your behalf.

Live connection status and reconnect or authenticate actions are not part of this surface yet.

## Capability gating and errors

`stdio` works everywhere. `http` and `sse` servers are forwarded only when the agent advertises support in its handshake, and are otherwise dropped with a log warning rather than sending a request the agent would reject.

A missing `mcp.json` or native config forwards nothing. A malformed file, or one broken entry inside it, is logged and skipped without blocking sessions; check `debug.log` in the app directory when a configured server does not appear.
