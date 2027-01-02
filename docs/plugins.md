# Plugins

AoE keeps its core small (sessions, tmux, worktrees) and grows optional capabilities as plugins, so they can be enabled or disabled at runtime. A few first-party plugins ship bundled with the binary; anything else is installed from GitHub or a local directory. Plugins contribute settings and UI, and their workers run through the capability-gated plugin host.

To build one, see [Writing Plugins](development/writing-plugins.md) and the [Plugin API Reference](plugin-api.md).

## Managing plugins

Manage plugins through these surfaces:

- **CLI**: `aoe plugin list | info <id> | logs <id> | enable <id> | disable <id> | install <source> | update <id> | uninstall <id>`.
- **TUI**: "Manage plugins" in the command palette applies Space toggles immediately. In the Plugins settings tab, Space stages a change and Ctrl-S saves it.
- **Web**: the Plugins settings tab; pick a plugin there to open its page, which holds its settings. Enabling or disabling needs an elevated (passphrase) session when login is enabled and is blocked in read-only mode.

A plugin's enable-state lives under `[plugins."<id>"]` in `config.toml`.

### Web plugin errors

The command-palette manager can save locally when initial local-daemon discovery fails. Once discovery succeeds, any error while changing `aoe.web` is reported without retrying the write locally. This includes lifecycle-busy and read-only refusals, authentication errors, an unavailable transport, and a missing endpoint on an older daemon. Other plugins retain their local-save fallback with a stale-daemon warning.

A repeated Boolean write is idempotent, but a configuration lock does not enforce daemon authorization or reconcile live workers. A failed response is not permission to bypass that daemon. For persistent local transport or HTTP 404 failures, run `aoe serve --stop`, inspect `aoe plugin info aoe.web`, then explicitly retry the desired `aoe plugin enable aoe.web` or `aoe plugin disable aoe.web` command if still needed. Stopping disconnects daemon clients; supervised daemons must be stopped through their manager. Retry may autostart using current configuration. For remote endpoints, recover the selected daemon on its host instead. Lifecycle-busy, read-only and authentication refusals remain authoritative.

`aoe plugin enable` and `aoe plugin disable` also report daemon errors without a local fallback. If the CLI fails to acquire an endpoint for a live owner with a missing socket, it reports the acquisition error without adding the stop/retry hint. The command-palette manager can instead reach the failed request and show the hint.

The TUI Plugins settings tab remains an explicit local configuration save, separate from the command-palette manager's immediate daemon request. Enter opens a plugin's settings there, and Esc returns to the list.

Settings saves merge staged plugin toggles and settings into fresh persisted state.
Edits for removed external entries, or entries whose source, development marker,
or complete capability grant changed, are discarded without losing unrelated edits.
This conservative snapshot check is not a persisted installation-generation token.
The standalone manager still applies toggles immediately; embedded settings retain
staged edits when another plugin operation makes saving busy.

## Worker logs

A plugin worker's stderr goes to `<app_dir>/plugin-workers/<plugin-id>_<worker-uuid>.log`, one file per worker start. `aoe plugin logs <id>` prints the path of the most recent one, which is the live worker's while it runs, so `tail -f "$(aoe plugin logs <id>)"` follows it. Workers only run under `aoe serve`, so a plugin that never ran has no log.

The host keeps the five newest logs per plugin and removes older ones when a worker starts; a running worker's log is never removed. Logs from before names carried the plugin id are removed once a week old.

## Bundled plugins

`aoe.web` is the only bundled plugin today: the web dashboard's management marker, present whenever the dashboard is compiled in, so every released binary ships it enabled. Disabling it hides `aoe serve` as an unrecognized subcommand (`--stop`, `--status`, and `--restart` still reach a running daemon); re-enable with `aoe plugin enable aoe.web`. A build without the dashboard has an empty registry, so `aoe plugin list` reporting nothing there is expected.

## Featured plugins

Featured plugins are first-party plugins whose release hashes are pinned in `plugins/featured.toml`, so `aoe plugin list` shows them as `featured`. Install any of them with `aoe plugin install gh:agent-of-empires/<repo>`. Set `suggestions = true` on a featured entry by hand when its pinned manifest declares `[suggestions]`; discover results then carry that flag. `provides_agents` lists the agent ids an entry provides; an id may appear under one entry only. Until the TUI e2e harness dismisses the "New: suggested sessions" tips modal it now triggers, flagging any entry fails `wait_for_runtime_ready`, which is why no entry sets `suggestions` yet.

- **Board** (`agent-of-empires.kanban`): a kanban board of your sessions in the web dashboard. Install with `aoe plugin install gh:agent-of-empires/plugin-kanban`; it needs Node 22 or newer on the daemon's `PATH`.
- **Desks** (`agent-of-empires.desks`): desks for GitHub work, each with an orchestrator session that asks you for decisions on its own page. Install with `aoe plugin install gh:agent-of-empires/plugin-desks`; it needs Python 3.11 or newer, and `git` and a signed-in [`gh`](https://cli.github.com) on the daemon's `PATH`. If you installed it as `dev.njbrake.desks`, run `aoe plugin uninstall dev.njbrake.desks` first.
- **Reminders** (`agent-of-empires.reminders`): your open iOS/macOS Reminders as suggested sessions, so the ones already due show up where sessions start. Install with `aoe plugin install gh:agent-of-empires/plugin-reminders`; it needs [`remindctl`](https://github.com/steipete/remindctl) on the daemon's `PATH`, and publishes nothing off macOS.
- **Grok Build** (`agent-of-empires.grok`): xAI's Grok Build as an agent, with status and resume. Install with `aoe plugin install gh:agent-of-empires/plugin-grok`; it needs the [`grok` CLI](https://x.ai/cli) installed and signed in (`grok login`) on the daemon's machine.
- **Pi** (`agent-of-empires.pi`): Pi as an agent, with status reported by a companion Pi extension and pane detection as fallback. Prompt replies are not available on Pi yet. Install with `aoe plugin install gh:agent-of-empires/plugin-pi`; it needs the `pi` CLI 1.x on the daemon's machine, and offers to install the extension into Pi's config directory on the first Pi session.

## Installing external plugins

External plugins are community code you install at your own risk. A version shows as `featured` when this build's featured index pins it and its source tree matches that pin. A pin is not a code review: see [Featured plugin pins](development/releases.md#featured-plugin-pins) for what gets a release pinned.

```sh
aoe plugin install gh:owner/repo          # latest release (the default)
aoe plugin install gh:owner/repo@v1.2.3   # an explicit tag, branch, or commit
aoe plugin install ./path/to/plugin       # a local directory
```

With no `@ref`, install resolves the repo's latest stable GitHub release and records the source ref-less, so `aoe plugin update` keeps tracking releases. An explicit `@ref` installs unverified code, asks you to confirm (`--yes` skips the prompt), and keeps following that ref. A repo with no release falls back to the default branch behind the same confirmation.

CLI install, update, and uninstall run only through the Daemon. With no explicit
endpoint, the CLI starts the local Daemon when needed. `--no-autostart` refuses
instead; `--daemon-url` and `AOE_DAEMON_URL` never start a local replacement.
An empty or whitespace-only `--daemon-url` is rejected as `invalid_endpoint`.
For plugin commands, a blank `AOE_DAEMON_URL` means no override.
Read-only, CityHall, authentication, and elevation restrictions still apply.

`plugin list`, `info`, `logs`, and `outdated` inspect the local installation when
no endpoint is selected. They refuse an explicit endpoint, including loopback TCP,
rather than displaying unrelated Client state. Use that Daemon's `/api/plugins`
API or run the inspection on its host without the endpoint override.

Local directories, including `--dev`, require the owner-authenticated local Unix
socket. The CLI resolves relative paths from its working directory; the Daemon
reads and copies the source. Explicit remote endpoints reject Client paths,
including loopback TCP URLs. GitHub sources use `gh:owner/repo[@ref]`, not arbitrary
Git URLs. Updates retain the recorded source and development marker.

Preview may fetch into temporary staging but never builds, provisions Node,
grants capabilities, or publishes the plugin. Approval pins the fetched content;
`--yes` skips prompts, not the fingerprint check.
Source-tree preparation, release-asset hashing/extraction, and cleanup run off
Daemon runtime workers. Started blocking work owns staging and mutation exclusion
until it finishes, even when its observer disappears. Local staging rejects
symlinks and special files through descriptor-anchored, nonblocking reads;
`.git` is excluded, while empty directories and executable file modes survive.
Local paths use an ordinary owned staging directory, without the remote size,
entry-count or quota-backend requirements. The copied snapshot and publication
checks still apply.
Explicit CLI updates reapply even unchanged sources, so they can restore missing
plugin files. They use the preview fingerprint and preserve the enabled state.

An incompatible or malformed update preview stops before submission. Check the
Client and Daemon versions, then upgrade and restart the Daemon on its host with
`aoe serve --restart`, or restart its foreground process or service manager.
The Daemon logs the redacted chained cause under `plugin.install`; native
clients deliberately show only fixed preview-failure guidance. Install and update
previews allow two hours plus ten minutes for preparation and bounded network
phases. This transport allowance does not extend submission or polling deadlines.

Each accepted operation prints a job id and waits for its result. Resume observation
with `aoe plugin job <job_id>` using the same Daemon endpoint and credentials.
A polling failure, interrupted observation, or lost submission response means the
outcome is unknown, not permission to retry. The CLI never resubmits automatically.
If no job id arrived, inspect `GET /api/plugins` on that Daemon before deciding
whether to submit again. Jobs expire after an hour when another job starts and
do not survive a Daemon restart; a missing job requires inspecting current state.

A panicking job reports an unknown operation outcome and releases job admission.
A panic during blocking preparation or mutation retains mutation exclusion,
recovery evidence and any staging. Inspect and recover current state before
permitting further mutations.

Failed CLI observations print the bounded tail and the actual full-log path on
the Daemon host. The TUI and dashboard also show that host-side path. Read the
file on that host, not on a remote Client; job ids are not log filenames.

Successful install and uninstall jobs reconcile the live worker set. Installation
schedules worker startup; job success does not mean the worker is ready.

Lifecycle and approval changes share exclusion across the Daemon, local TUI
operations and startup sweeps. Contention is refused, never queued. A competing
process can make an accepted job fail before preparation; wait for that operation
and inspect current state before submitting another request.

Each preparation/application has one fixed **two-hour budget**, shared by its
Git commands and approved build steps. Exhaustion does not start Git fallback.
The host terminates its owned command group and retained descendant handles,
even after those descendants change group, before rollback and exclusion release.
The direct command child stays unreaped until settlement, reserving its original
process group even when the leader exits before a later-born group member.
It verifies their physical exit. On macOS, admitted descendants retain their
physical birth across exec; each signal proves the current audit token against
that birth. Recovered process identities do not gain this authority. Unproven
custody requires manual recovery. Observation ending does
not cancel an accepted mutation. This policy adds no cancellation endpoint,
flag, or configurable timeout. Approved build commands remain unsandboxed;
process custody does not guarantee containment of malicious commands or
arbitrary filesystem I/O stalls.

If command settlement or restoration cannot be proven, the host retains
exclusion and installation/backup or staging evidence rather than rolling back
against potentially live writers. It attempts to write
`<app_dir>/.plugin-recovery-required`, logging any persistence failure.
Further mutations and all external worker launches refuse for the remainder of
that Daemon process, even if the marker cannot be written or is later removed.
A saved marker also fences a new Daemon; an unreadable marker fails closed.
Builtin workers remain available. The job reports an explicit recovery-required
failure, not a completed rollback. Stop the Daemon, verify the recorded commands
and owned workers have physically exited, then restore the intended installation.
Remove any marker only after recovery, then restart the Daemon to release
retained in-process ownership. If marker persistence failed, a new Daemon cannot
reconstruct that memory fence: complete manual recovery before restarting.
A restart does not clear unproven mutation ownership.
Tree publication and target config/lock entries share one rollback boundary.
The previous tree stays backed up until both metadata writes commit. Restoration
preserves the prior enabled, source, dev, grant, dismissal and settings values
without overwriting unrelated config. A backup cleanup failure after commit is
reported as recovery required; do not restore that backup over the committed tree.

Default-mode remote installs and updates write
`<app_dir>/.plugin-publication-active` before changing the installed tree. On
writable Daemon startup, recovery takes the plugin operation lock. It can
restore the prior installation if no build or metadata write could have
started, or keep a committed installation and remove its owned backup if
both metadata entries and descriptor-derived directory birth identities
match the journal. Publication requires file birth and mount identity
support. Recovery never traverses a mounted directory during cleanup.

An interrupted build, a partial metadata write, or conflicting evidence
still requires manual recovery. While the journal remains, plugin mutations
and external worker launches are fenced. Verify that owned commands have
exited and restore or confirm the intended tree and both metadata entries
before removing the journal. Recovery does not scan or delete abandoned
acquisition directories. Local sources and strict staging keep their
existing recovery rules.

Local release-binary targets must be regular executable files before publication.
Release assets are streamed into staging and may only add files: an asset entry
that would replace a file already in the source tree, or that is a symlink,
hardlink or special file, is rejected so the disclosed manifest and tree match
what gets installed.

Remote GitHub preparation defaults to an ordinary staging directory, without
requiring native sandbox tools. Downloads, expanded archives and the resulting
remote source tree have **1 GiB** byte limits. Remote source trees and extracted
assets allow at most 65,536 entries, including implicit directories. Archive
metadata read ahead by the tar parser has a separate 1 MiB limit. Standard
branches and tags clone shallow-first; other references may need more history.

Default accounting is not a hard filesystem quota. Git clones and credential
helpers can write before the resulting source tree is checked, and helpers can
write outside staging. Reference checks and remote previews remain available on
hosts without a native quota backend.

To require a native filesystem bound for remote preparation and reference checks,
enable **Strict plugin staging** in the machine-wide Session settings, or set:

```toml
[session]
plugin_staging_sandbox = true
```

Strict mode shares a private filesystem with a **1 GiB** ceiling across clone
data, downloaded archives and extracted files. Preview and apply operations share
exclusion, so concurrent previews cannot multiply this allowance. Linux uses
RAM/swap-backed tmpfs charged to the process's memory cgroup. Its data ceiling is
reduced to at most one quarter of available RAM or remaining visible cgroup
memory, whichever is lower, rounded down to whole pages. The inode budget reserves
1,024 entries beyond the source-entry ceiling when memory permits.
These are snapshots, not memory reservations: concurrent pressure or Git
allocations can still exhaust memory. The allowance is not a total process-memory
limit.

With strict mode enabled, unavailable enforcement fails closed without switching
to an ordinary directory. Linux requires readable memory accounting,
unprivileged user/mount/PID namespaces, `mount`, `unshare`, `nsenter` and Bubblewrap.
macOS uses a fixed-size disk image through `hdiutil` and `sandbox-exec`.
Restricted hosts refuse remote preparation and reference checks in this mode.
Strict Git preparation cannot use host Unix sockets; credential helpers requiring
an SSH agent or desktop keyring may fail even when file-based credentials work.

After consent, publication copies and verifies the prepared tree on the
installation filesystem before replacing an existing plugin. This copy and
approved build outputs are outside the preparation limits. In strict mode, an
uncertain mount or cleanup outcome requires manual recovery, not an unbounded
retry. The `<app_dir>/.plugin-staging-active` journal records native staging ownership.
Disabling strict mode does not clear existing recovery evidence.
Startup and worker admission can retire an abandoned pre-consent journal only
after proving its recorded owners, PID namespace and native supervisor groups
have exited. Initial recovery verifies the original host mountpoint. Once
cleanup intent is durable, a retry accepts missing staging directories and
verifies any that remain. Recovery removes only the empty staging mountpoint
and directory if the journal proves their exact identities and the directories
are owned by the Daemon user and not writable by group or others. If deletion
authority cannot be recorded at acquisition, for example on a group-writable
`plugins/` or without directory birth timestamps, the journal can still retire
without deleting those directories. Recovery never removes nonempty, replaced,
or unrelated directories.
Partial journals, legacy markers, and interrupted publication remain fenced;
a started macOS image operation also requires manual inspection when ownership
is uncertain.
Same-boot Linux recovery requires the original PID namespace. After a reboot,
recovery requires a matching, nonempty machine identity; missing or foreign
identity leaves the journal fenced.

For manual recovery, stop the Daemon and verify that writers have exited and any
mounted image has been detached before deleting its staging directory or journal.
Legacy markers have no reconstructible process ownership and remain preserved
with `.plugin-recovery-required` by the data migration.

A plugin lands in `<app_dir>/plugins/<id>/`. GitHub sources are pinned to an exact commit and release-binary workers are downloaded for your platform; local sources must supply their own executable. Set `AOE_GITHUB_CLONE_BASE` to install from a GitHub Enterprise host. Resolved versions (commit, manifest hash, release asset) live in `<app_dir>/plugins.lock`, so an install is reproducible.

Build steps and workers run with `AOE_NODE` set to the resolved Node and its directory first on `PATH`. If no Node is found when a plugin declares a build step or a non-system worker, install downloads the pinned one on Linux and macOS. Elsewhere, put Node on `PATH` or set `AOE_ACP_NODE`.

Every update, including opt-in auto-update, requests a worker restart in a running
`aoe serve`. CLI and TUI updates apply and request that restart inside the existing
Daemon lifecycle job. The local TUI plugin manager pins its verified local Unix
Daemon through review, approval, and job observation; it does not redirect local
plugin mutations to an unrelated explicit endpoint. Setting `AOE_DAEMON_URL`
still selects remote-home mode, which does not add remote plugin management.
`--no-autostart` refusal has no local-mutation fallback. Hiding the
popup or exiting the TUI does not stop an accepted update or its restart.
Progress shows the accepted job id and Daemon log; refusal, unknown outcome, and
terminal failure remain distinct. Job success does not prove worker readiness.
For a TUI-local job, use `env -u AOE_DAEMON_URL aoe plugin job <job_id>` on
that host so an unrelated explicit endpoint cannot redirect recovery reads.

The web dashboard's Plugins settings does the same things, with a marketplace searching the `aoe-plugin` GitHub topic; every mutating action confirms the plugin's capabilities first.

## Trust and capabilities

Bundled plugins are `builtin` and fully trusted. Installed plugins are `community` and untrusted: the manifest declares the capabilities they need (network, filesystem, spawning processes, and so on) and install prompts once to grant that exact set. `--yes` grants without prompting, and a capability this version does not recognize is rejected rather than granted. An external plugin cannot claim the reserved `aoe.*` or `agent-of-empires.*` id namespace unless that exact release is pinned in the featured index, by version and source-tree hash. `aoe plugin install --dev <dir>` is the exception for a local checkout: the plugin is marked `dev`, is never featured, stays `dev` across `aoe plugin update`, and `aoe serve --remote` refuses to start while one is active. An approved, enabled dev plugin on a Daemon already running with `--remote` stays inactive until the Daemon runs without it; a session create or project default naming its agent is refused with that cause, and `/api/agents` lists the agent as not installed, marked `held_by_remote`, with the same reason, so the dashboard does not offer it. A name that a built-in, custom or active plugin agent already owns keeps selecting that agent, and `/api/agents` keeps its row. In `aoe add` and a project default, an executable or launch alias that only one active plugin agent has selects that agent, even if a held agent shares it, unless it is a held agent's own tool name. For any other name, the cause is given only when the name would select the held agent on a Daemon without `--remote`. If it would match several agents there, the answer is the usual unknown-agent one, and `/api/agents` adds no held row for a tool name that several plugins declare. A featured agent declared in `provides_agents` whose plugin is not installed gets a `/api/agents` row with an `unavailable` field (`plugin_id`, `install_hint`); clients must not select it. At most one row carries `default: true`, the agent a create with no tool names, and none when that agent is not installed or its plugin is missing.

A grant is pinned to the installed manifest, so an update that widens what the plugin can do (new capabilities, changed build steps, UI slots or terminal view commands, a runtime or trust change) must be approved before it becomes active. Approve with `aoe plugin update <id>` (`--yes` skips the prompt), or in-app: the web and TUI plugin managers show an Update action with a popup describing what changed. Declining keeps the current version and stops the prompt until the next version. Approval is pinned to the exact fetched content, so an update that changed since you reviewed it is refused rather than applied.

A grant also covers the files in the plugin's folder that its manifest tells aoe to run: the worker and any file its arguments name, the ACP proxy, and the program of a page's terminal view. If one changes on disk outside an install or update, the plugin becomes inactive until you approve it again. aoe checks when it loads its plugins and before each launch, so a worker that is already running keeps running until then. `aoe plugin update <id>` names the changed files and replaces them from the source, discarding the edits; to keep them, approve the plugin as it is in the TUI's plugin manager. A featured plugin with a reserved id cannot be approved with edits, since that id needs the pinned release: aoe skips it until you update it or restore the files. A worker program found on `PATH` is not covered, and only an argument that is itself a file's path counts: a script inside `sh -c "..."`, a module in `python -m`, and what those programs load are not covered. Neither is a program linked from outside the folder, such as a venv's Python, a file given by its absolute path, or one that `..` reaches outside the folder.

Update also offers fingerprint-bound repair when the source is unchanged but
the installed manifest or its approval is invalid. Refusing leaves it inactive;
clean-only auto-update never approves that repair. A healthy disabled plugin
remains disabled and does not need repair.

`aoe plugin list` and `aoe plugin info <id>` show each plugin's validation (`builtin`, `featured`, `community`, `local`, or `dev`) and whether it is granted.

The Daemon checks installed plugins every 24 hours unless
`updates.update_check_mode` is `off`. The terminal app, dashboard, `aoe list`
and `aoe status` read notices from the Daemon they use. If that Daemon refuses
or cannot serve its cache, Clients do not show a cached notice. A read-only
Daemon runs no scheduled check. Dismissing hides a version; nothing installs.
While a check is talking to GitHub, another plugin operation can be refused with
"AoE is checking or changing plugins right now"; try again in a few minutes. A
Git step ends after two minutes or when the Daemon shuts down.

`aoe plugin outdated` and the dashboard's update check only report a release this
build can install. When a reserved-namespace featured plugin tracks releases
with no explicit `@ref` and the latest upstream release is not pinned in this
build, both the update check and `aoe plugin update` fall back to the newest
published pinned release above the installed version, still verifying its
version and source-tree hash before installing. When the installed version is
already at or above the newest published pinned release, the unpinned newer
release is not advertised as an update.
