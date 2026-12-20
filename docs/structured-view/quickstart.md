# Structured View Quickstart

The default AoE session is a **Structured view** session running **Pi** through the `pi-acp`
adapter. `aoe setup` writes the default, installs aoe's copy of `pi-acp` when needed, and
prints any remaining steps.

```bash
aoe setup
```

`aoe setup` prints every setting it wrote, how to undo it, and the session command that fits
this machine; it starts nothing itself. When setup selects Pi, that command is:

```bash
aoe add . --agent pi --structured-view
```

If you saved another default, such as `codex`, setup keeps it and prints that agent instead.

If Pi is not installed yet, setup still names Pi as the default when no other agent is
available, and prints how to install it:

```bash
npm install -g @earendil-works/pi-coding-agent
```

Then sign in to Pi (`pi` runs its own login) or supply a provider key in the environment.

## Install the companion plugin

For pane detection and the Pi extension setup, install the featured companion plugin:

```bash
aoe plugin install gh:agent-of-empires/plugin-pi
```

On the first Pi session, the plugin offers to install its extension into Pi's config
directory. The extension is still being fixed for Pi 1.10.0, so native status and prompt
replies are not available yet; pane detection works from the terminal view.

## What `aoe setup` does

| Step | Effect |
|------|--------|
| Detect | Reads what `aoe agents` and `aoe acp doctor` already report: which agents resolve on this machine, and whether the `pi` CLI and bundled `pi-acp` adapter are ready. |
| Default the agent | Writes `acp.default_agent = "pi"` while nothing is saved there, unless Pi is missing and another permitted agent is installed. A saved value is kept, and `--agent` is how you change it. An agent `acp.allowed_agents` does not permit is never suggested, saved, or installed. |
| Default the view | Writes `acp.structured_view = "structured"` while it is still `auto`. `terminal` and `off` are left alone. |
| Install the adapter | Installs aoe's pinned `pi-acp` adapter into the data dir, as `aoe acp doctor --fix --adapter pi-acp` does. With `acp.auto_install_adapters` off it asks first. |
| Print next steps | Prints the Pi CLI install command if `pi` is missing, and the companion plugin install command when the plugin is not active. Setup never blocks on either. |

Every step except the write looks at this machine, while the write reaches the host its Daemon
runs on. With `AOE_DAEMON_URL` set to another host those are two different machines, so
`aoe setup` stops before doing anything and asks to be run there instead.

Flags:

- `--quick` never prompts. With `acp.auto_install_adapters` off, the adapter is installed
  only with `--install-adapter`; otherwise the install command is printed.
- `--install-adapter` is the consent, so an unattended run can install in one go.
- `--agent <name>` defaults to an agent that is already on this machine instead of Pi.
  Reusing `claude`, `codex`, `opencode` and friends keeps their existing login.

Re-running is safe: a setting already at the target value is not written again, and a run
without `--agent` never overwrites a default you saved (including one written by an earlier
`--agent` run). To undo, edit `config.toml` (see `aoe settings explain acp.default_agent`)
and remove the key, which restores the built-in `claude-code`, or set it to the agent you
want.

## Requirements

- Node.js 22 or newer on `PATH` for the structured view. `aoe acp doctor --fix` downloads the
  pinned runtime when none qualifies.
- The `pi` CLI 1.x on the daemon's machine: `npm install -g @earendil-works/pi-coding-agent`.
- Pi's own login or provider environment. `pi-acp` forwards no provider allowlist, so supply
  host auth through `extra_env`, `environment`, or opt-in `session.inherit_host_environment`.

See [Structured View](../structured-view.md) for the full agent list, provider allowlists and
troubleshooting.
