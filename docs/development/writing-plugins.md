# Writing Plugins

From nothing to an installed, running plugin. The manifest schema is in the [Plugin API Reference](../plugin-api.md); the architecture and security model are in [Plugin System Internals](internals/plugin-system.md); installing and managing plugins as a user is [Plugins](../plugins.md).

A plugin is a directory with an `aoe-plugin.toml` manifest and, optionally, a worker: an executable the host spawns that speaks JSON-RPC 2.0 over newline-delimited JSON on stdio, in any language. The host does not link your code; the manifest is the contract.

## Scaffold from the template

```sh
cookiecutter gh:agent-of-empires/plugin-template
```

The starter generates a complete plugin (manifest, worker, tests, CI) in Python, Node, or Rust. It builds, passes its tests, and answers a `status` command out of the box; the rest of this guide explains what it generated.

## The manifest

Every plugin declares identity, what it contributes, and, with a worker, how to build and launch it:

```toml
id = "dev.example.my-plugin"
name = "My Plugin"
version = "0.1.0"
api_version = 69
aoe_version = ">=1.11.0, <2.0.0"
description = "What the plugin does."

capabilities = ["runtime.worker"]

[[commands]]
id = "status"
title = "My Plugin: status"

[[settings]]
key = "enabled"
label = "Enable My Plugin"
type = "boolean"
default = true

[[ui]]
slot = "pane"
id = "my_plugin_pane"
```

A dashboard page can follow a setting like `enabled`: set `visible_when` on its `[[ui]]` entry. See [Pages](../plugin-api.md#pages).

Pick an `id` outside the reserved `aoe.*` and `agent-of-empires.*` namespaces, set `api_version` to the schema version you target, and set `aoe_version` to the host range you have tested.

A command is a flat top-level `aoe` verb unless it names a `group`. Declare a `[[command_groups]]` verb, set `group` on the commands it carries, and the CLI nests them as `aoe <group> <command>`; core and earlier plugins keep their claim on a name. See [Command groups](../plugin-api.md#command-groups-api_version--27).

A worker requests only the grants it uses. `runtime.worker` is required to run any code at all; add `net`, `session.read`, `notifications`, and so on as needed. Static contributions (commands, keybinds, themes, ui, status) need no capability. The user grants the exact declared set at install, pinned to the manifest hash, so an update that widens capabilities must be re-approved. Keep the list honest and minimal.

Agent integrations are optional contributions, not worker RPCs. They require `api_version >= 19`; launch, detection, and reply-fallback extensions require API 21 and a host that implements them. Provider-native status and replies also require `session.integration`. When declared, `session.integration` requires valid, nonempty `provider_versions` on every integration entry. See [Agent integrations](../plugin-api.md#agent-integrations) for the launch grammar, supported capture declarations, and communication contract. A plugin whose agent accepts a caller-chosen conversation id declares `launch.capture.preassign = true` (API 62) so the host mints it, only where the context in use (`sandbox` in a sandboxed session, else `host`) is `pane_scoped` and the host resolves the launch's native execution. It requires `launch.resume` of kind `flag_pair`, and the OMP backend rejects it. An agent declares where it keeps its conversations in `store` (API 68); see [Native conversation store](../plugin-api.md#native-conversation-store-api-68). An agent whose ACP server is a subcommand of its own binary, such as `grok agent stdio`, declares the arguments in `acp.adapter_args` (API 42); see [ACP agent contribution](../plugin-api.md#acp-agent-contribution-api-37).

An active provider owns terminal status: with `detection.mode = "native_only"`, an unavailable or invalid report produces Unknown, except for a sandboxed session with no usable report, which keeps pane detection because its reports arrive through a bind-mounted hook directory a pre-existing container may lack. A pane that has ended is the other exception, and it applies inside a sandbox too: the session reads Error rather than an owned Unknown or a declared rule's verdict. A `native_or_pane` declaration instead steps aside for those reports, so its `detection.pane` rules decide until a report describes the session, or until the plugin writes a hook status for it, which decides ahead of the rules. A `running` hook that has gone 900 seconds without another write stops deciding, and the rules read the pane again. A provider that keeps reporting while its `provider_version` is outside, or unparseable against, the declaration's `provider_versions` always steps aside: its report is not consumed, the session keeps its pane rules, and the host logs the reported version and the declared ranges. Declared pane rules exist only while the plugin is active, so disabling or removing it withdraws them and normal pane detection applies. Two active plugins claiming one command-bearing tool make the name ambiguous, and then neither one's rules are installed.

A plugin that ships an agent-side extension declares its files under `[agent_integrations.extension]` (`api_version >= 46`). The Daemon offers to install them when a Client first creates a Session for that agent, records the answer for each resolved config directory, and offers an update when a newer version changes its files or config directory (a version bump with the same files in the same directory needs no new answer). The TUI, the web dashboard and `aoe add --interactive` each ask the Daemon for the offer and send the answer back. It replaces or removes only the files it wrote and still owns, and it refuses a target another tool wrote or one it cannot verify.

The install approval lists each declared tool, launch command, and agent declaration. Updates that add or change an integration require approval again; removals alone do not. The command runs as the host user only when a user launches that agent.

## The worker

The host spawns the worker, sends one JSON-RPC request per line on stdin, and reads one response per line on stdout; the worker exits when stdin reaches EOF.

```json
{"jsonrpc": "2.0", "method": "plugin.command.invoke", "params": {"command": "plugin.dev.example.my-plugin.status", "session_id": "abc123"}}
```

The host delivers a command that has no client [`action`](../plugin-api.md#commands) as a `plugin.command.invoke` notification with params `{ "command": "plugin.<id>.<command-id>", "session_id": "..." }`. It has no `id`, so never reply; act on the commands you know and ignore the rest.

The host also pushes notifications that carry no `id`, such as `session.status.changed` (`api_version >= 14`) and `session.lifecycle.changed` (`api_version >= 19`) for plugins that hold `session.read`. Ignore methods you do not handle and never reply. See [Session status events](../plugin-api.md#session-driving-rpcs) in the Plugin API reference.

Host-initiated requests such as `mcp.rewrite` and the `mcp.serve` methods (`mcp.session.servers`, `mcp.tools.list`, `mcp.tools.call`) arrive with string ids like `h-1`; answer with the same id. The `mcp.cancel` notification has no id (the call to stop is in `params.request_id`); do not reply to it. A plugin that wants to offer MCP tools to agents holds `mcp.serve`; see [Serving MCP servers](../plugin-api.md#serving-mcp-servers-api_version--26). Methods declared under `provider_calls` also arrive this way, as `provider.<name>`; see [Provider calls](../plugin-api.md#provider-calls-api_version--30).

## Build and launch

The entrypoint must be **plugin-relative**, never resolved on the daemon's `PATH`. Build into `.aoe-build/`, which the host excludes from the plugin's integrity hash, then point `command` at the artifact:

```toml
[runtime]
kind = "command"
command = [".aoe-build/venv/bin/my-plugin-worker"]

[[runtime.build]]
command = ["python3", "-m", "venv", ".aoe-build/venv"]
platforms = ["linux", "macos"]

[[runtime.build]]
command = [".aoe-build/venv/bin/pip", "install", "."]
platforms = ["linux", "macos"]
```

Build steps run once, at install and update, in the user's interactive shell, where `PATH` is reliable. A compiled plugin can instead ship a release asset with `kind = "release-binary"`.

Git and approved build commands share a fixed two-hour budget for each
preparation/application. On exhaustion the host settles its owned process group
before rollback; closing an observer does not cancel accepted work. Commands
remain unsandboxed, and escaping processes or arbitrary filesystem stalls are
not covered by a malicious-code containment guarantee.

## Install and test locally

```sh
aoe plugin install ./my-plugin     # runs the build steps, prompts for grants
aoe plugin update my-plugin        # re-runs the build, re-approves changed grants
aoe plugin uninstall my-plugin
```

To work on a plugin whose id is in a reserved namespace (`aoe.*`, `agent-of-empires.*`), install the checkout with `--dev`. TypeScript plugins can run Node through `AOE_NODE`, which build steps and workers receive.

Drive the worker by hand before installing, to confirm the protocol:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"my-plugin.status","params":{}}' | <your-worker>
```

The starter ships a worker-contract test (spawn the worker, send a request, assert the response) plus its CI. Keep it green; it is the cheapest guard on the protocol.

## Publish

Push a `vX.Y.Z` tag to cut a GitHub release, and users install it with `aoe plugin install gh:your-org/my-plugin`. To be listed in the featured index, which lets a plugin claim a verified namespace, open a PR adding your release's source tree hash to that index in the main repository.
