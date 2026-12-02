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

With `[mcp] enabled`, Claude Code Sessions also get AoE's own `aoe` server, limited by its `[mcp] access` level, by default to the Session, the Sessions it started and its siblings; see [Controlling AoE over MCP](mcp-control.md#sessions-launched-by-aoe). It is not shown by `aoe mcp list` or the dashboard either.

A plugin holding the `mcp.serve` capability can offer MCP servers to your sessions. They appear in the agent as `<plugin id with . as _>__<server>`, for example `acme_tools__docs`, or under the bare server name if the plugin chooses, and their provenance is `plugin:<plugin id>`. A plugin entry replaces any entry of the same key from your own files; AoE notifies you when an offered entry does, but not when a rewrite hook replaces one. AoE forwards the agent's calls to the plugin and gives the agent a credential that opens only that server for that session.

They are not shown by `aoe mcp list` or the dashboard, and terminal-view sessions get none. They do not need `mcp.enabled`. Sandboxed sessions on Linux reach them through a socket AoE mounts into the container, with no setup. When a sandbox cannot use that socket (not Linux, a VM-backed runtime such as Docker Desktop, a container created before the mount, a container user that cannot open it, an image without `node`, or a container AoE could not check, which it treats as unable), it falls back to an HTTP address only when the daemon admits it (a wildcard bind, `host.containers.internal` allowed, and plaintext remote access enabled); otherwise AoE notifies you instead of dropping the servers silently. Limits, covered runtimes and the protocol are in the [Plugin API](../plugin-api.md#serving-mcp-servers-api_version--26). A rewrite hook sees these entries with credential references, not values. For Claude Code the credential value lives in the agent's environment (inherited by its child processes), not on its command line, and AoE does not forward it in any entry it did not create (a config file Claude Code loads itself is not covered, see the Plugin API); other agents get no plugin-served servers, and AoE notifies you, because a literal credential would show on their command line. Details are in the Plugin API.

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

`aoe mcp list` prints the same merged set, plus conflicts and servers kept after removal.

Resolve conflicts and kept servers in the dashboard's **MCP servers** settings tab; in [CityHall client mode](web-dashboard.md#cityhall-client-mode) the tab is read-only, listing conflicts and kept servers without the resolve, keep and drop actions:

- **Conflicts.** AoE remembers the last definition it saw in an agent's native config. If that file changes on disk, the changed server is flagged and you pick a side. Keeping AoE's version stores it in the global `mcp.json`, which outranks the native layer; choosing the native version accepts the new definition. AoE never writes back to an agent-native config.
- **Kept after removal.** A server that disappears from a native config is kept in view with a warning, so you can **keep** it (promoting it into the global `mcp.json`) or **drop** it.
- **Bundle-provided.** A [CityHall config bundle](web-dashboard.md#the-cityhall-config-bundle) can add global HTTP servers; entries it owns are marked in `mcp.json` and replaced or removed on each apply, and cannot be edited, deleted, or overwritten by keeping or resolving a same-named server, through the API, CLI or dashboard.

That last-seen state lives in an owner-only `mcp_state.json` in the app directory. It stores secret values so a kept server still works, and redacts them everywhere they are displayed, so treat it as carefully as `mcp.json` itself: both can launch processes on your behalf.

Live connection status and reconnect or authenticate actions are not part of this surface yet.

## Capability gating and errors

`stdio` works everywhere. `http` and `sse` servers are forwarded only when the agent advertises support in its handshake, and are otherwise dropped with a log warning rather than sending a request the agent would reject.

A missing `mcp.json` or native config forwards nothing. A malformed file, or one broken entry inside it, is logged and skipped without blocking sessions; check `debug.log` in the app directory when a configured server does not appear.
