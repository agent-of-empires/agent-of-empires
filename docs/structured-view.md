# Structured View

The **structured view** renders agent state as plans, tool-call cards, diffs and approvals instead of terminal output. It is the web dashboard's default view and is also available in the native TUI, with mobile and multi-pane desktop layouts.

AoE is the client of the [Agent Client Protocol](https://agentclientprotocol.com/) (ACP), and the agent is the server. ACP-capable agents can use structured view or terminal view per session. That choice is saved in the Session's `runtime` field, separate from the surface each Client draws. The adapter that speaks ACP for an agent is called its **connector** on the dashboard. An agent without an adapter runs in the terminal view, but where its integration records finished turns for the Daemon, those turns still render as cards on a device that asks for them; see [Interface](structured-view/interface.md).

![The structured view rendering an agent's plan, tool-call cards, and a pending approval](assets/structured-view/overview.png)

- **[Quickstart](structured-view/quickstart.md)**: the default path, Pi through `pi-acp`, and the companion plugin.
- **[Interface](structured-view/interface.md)**: surfaces, keybinds, composer, queued prompts, timeline grouping.
- **[Modes, approvals & model controls](structured-view/controls.md)**: permission modes, approval cards, notifications, model selectors.
- **[Troubleshooting](structured-view/troubleshooting.md)**: the security model and a field guide to each failure mode.
- Contributors: [Structured View Internals](development/internals/structured-view.md).

## Supported agents

aoe ships an ACP registry entry for each tool whose ACP server we've verified. For those tools the web wizard's **View** row offers **Structured** (the default) or **Terminal** per session. For tools not in the set, and custom agents without an ACP command, **Structured** is disabled and they always run in the terminal view.

| Agent | ACP adapter | Install | Auth |
|-------|-------------|---------|------|
| `claude` | `claude-agent-acp` (aoe installs it) | Claude Code (`claude` on `PATH`) | `claude auth login`, or `ANTHROPIC_API_KEY` |
| `codex` | `codex-acp` (aoe installs it) | Codex CLI (`codex` on `PATH`) | `OPENAI_API_KEY`, or `codex login` (`codex login --device-auth` in a Container) |
| `opencode` | `opencode acp` (native, ≥1.16.0 recommended) | `curl -fsSL https://opencode.ai/install \| bash` | `opencode auth` / provider env |
| `gemini` (deprecated) | `gemini --acp` (native) | `npm install -g @google/gemini-cli` | `GEMINI_API_KEY`, OAuth, or Vertex |
| `vibe` | `vibe-acp` (native) | see [mistral-vibe](https://github.com/mistralai/mistral-vibe) | Mistral API key |
| `pi` (default) | `pi-acp` (aoe installs it) | `@earendil-works/pi-coding-agent` | the `pi` CLI's own login, or provider env |
| `omp` | `omp acp` (native) | `curl -fsSL https://omp.sh/install \| sh` | provider environment or OMP login |
| `kimi` | `kimi acp` (native) | `curl -fsSL https://code.kimi.com/kimi-code/install.sh \| bash` | `kimi login`, or provider env |
| `prime-agent` | `prime-agent --mode acp` (native 0.10.x) | `curl -fsSL https://app.primeintellect.ai/prime-agent/install.sh \| sh` | `/login` once, or provider env |


Gemini CLI is deprecated upstream for individual accounts since 2026-06-18. Enterprise and API-key authentication remain valid; Antigravity CLI is the replacement for consumer accounts.

aoe pins the Claude, Codex and Pi adapters and installs its own copy into the app directory the first time a Session needs one, downloading Node when none fits. It never runs a copy from your `PATH`; to run your own build, add a custom agent under `session.custom_agents` and point its `session.agent_acp_cmd` entry at the build. The Claude and Codex adapters drive the `claude` and `codex` CLIs you already have. Installing needs the network: on a host that will be offline, run `aoe acp doctor --fix --all-adapters` while it still has access, and set `acp.auto_install_adapters = false` so a Session start never tries to download. A package that ships the adapters prebuilt sets `AOE_ACP_ADAPTERS_DIR` to the directory holding their executables; aoe then runs those instead of its own copies of them, and still installs plugin-declared adapters. See [Requirements](#requirements).

A plugin-declared adapter (`acp.adapter` in the plugin manifest) installs per plugin under `acp-worker/plugin-adapters/<plugin_id>/<agent_id>/<binary>/<version>/`, from the `package.json` and `package-lock.json` in the plugin's `package_dir`, never from core's copy of the same binary name. The install is refused when the lock does not match `upstream_pin` or when any entry does not resolve from `registry.npmjs.org`. A change to the lock needs re-approval of the plugin before aoe installs it. Install scripts never run.

Tools outside the registry (cursor, copilot, droid, hermes, kiro, qwen and antigravity) use terminal view. Custom agents opt in with `agent_acp_cmd`, or inherit a supported base adapter through `agent_detect_as`. The inherited adapter does not execute the wrapper; pass account overrides explicitly. See [Configuration](guides/configuration.md#running-a-custom-agent-in-the-structured-view).

### Provider credentials

Each built-in adapter receives only verified provider variables from the Daemon's environment:

| Adapter | Forwarded |
|---|---|
| `claude` | `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CONFIG_DIR` |
| `codex` | `CODEX_API_KEY`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `CODEX_HOME` |
| `opencode` | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GOOGLE_GENERATIVE_AI_API_KEY`, `GOOGLE_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `OPENCODE_API_KEY` |
| `gemini` | `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION` |
| `prime-agent` | `PRIME_API_KEY`, `PRIME_TEAM_ID`, and its verified provider, Vertex, Bedrock and AWS credential-chain keys. See the [adapter allowlists](https://github.com/agent-of-empires/agent-of-empires/blob/main/src/acp/install_hints.rs). |

`vibe`, `pi`, `omp`, `kimi` and custom adapters have no ambient provider allowlist. Supply host auth through `extra_env`, `environment`, or opt-in `session.inherit_host_environment`. Sandbox auth uses `sandbox.environment`; whole-host inheritance never crosses that boundary. Verified provider keys can cross, but ambient file/directory selectors, including config roots and AWS credential files, cannot: managed config roots are already mounted at canonical container paths. Explicit `provider_env` values are separate from ambient filtering. Drops are logged under `acp` with the key and reason.

The `claude` adapter also gets `CLAUDE_CODE_THINKING_DISPLAY=summarized`, so Opus 5 and Sonnet 5 stream a thinking summary into the transcript. To turn it off, set `CLAUDE_CODE_THINKING_DISPLAY=omitted` in `environment`, `sandbox.environment` or an inherited host value; exporting it only in the Daemon's shell does not override the default.

Claude Code enables its todo tools (`TodoWrite` and the `Task*` tools) by default only on Opus 4.7, Sonnet 4.6, Haiku 4.5 and older models, so on Claude 5 models the plan strip stays empty. AoE does not change this default. To opt in, set `CLAUDE_CODE_ENABLE_TODO_TOOLS=1` in `environment`, `sandbox.environment` or an inherited host value.

### Prime runtime ownership

Native Prime Agent 0.10.x uses a daemon owned by each structured execution. Ownership follows the resolved ACP backend, including inherited custom agents, rather than the session tool label. The daemon and frontend receive the same effective environment and use the original agent directory for credentials, settings, skills, and history. Sandboxed preparation resolves Prime with the frontend’s executable, environment, working directory, and pinned container ID. AoE does not reuse a daemon launched with another session’s credentials.

Stopping or restarting a session requires process settlement before replacement. Runner retirement is bound to its registry generation, kernel birth identity, and boot. Linux uses pidfds; macOS uses audit-token PID versions. Linux 6.9 and newer can signal the original process group through a retained pidfd after the leader exits. A cold collector without an attested group anchor retains ownership. Foreign-user permission errors do not establish ownership; an uninspectable owned incarnation blocks retirement. Positively scoped native auxiliaries are fenced even if they detached with setsid. Detached runner expiry removes its record and sockets only after cleanup succeeds.

Successful cleanup removes the private runtime directory and retains a compact termination receipt in the AoE worker directory. The receipt binds launch evidence to its original host boot or guest PID namespace. A changed epoch invalidates old descriptors and launch PID files across retries. A missing runtime directory can settle only after the current census proves no owned processes remain. Definitive absence of the pinned container on its recorded runtime endpoint settles that guest's obligations without signalling host PIDs; stopped, paused, and unreachable containers are not treated as absent. The receipt’s absolute host path is pinned before applying the agent environment, and preparation commits it before launching native processes. Failure rolls back only the directory created by that attempt.

Container images must provide Bash and GNU grep for scoped process inspection, plus Python 3.9 or newer with `os.pidfd_open` and `signal.pidfd_send_signal` on the guest kernel. AoE probes pidfd signalling during preparation and binds guest signals to the recorded incarnation, without a numeric PID fallback. Missing capabilities refuse launch. Stopping `aoe serve` only detaches; an admitted turn continues and the next daemon reattaches to the same worker.

On Apple Container, worker descriptor snapshots are streamed as a tar archive by the guest Python helper. Symlinks and non-regular descriptors are refused; no host copy destination is used.

CLI stop and kill persist a stop intent before signalling. Reattachment, automatic respawn, queued turns, and runner publication respect that fence. Only an explicit resume after settled retirement can clear the stop intent it observed; a newer stop remains authoritative. A message typed into a stopped session from the dashboard, TUI or CLI starts it as an explicit resume; already-queued prompts and MCP, plugin or automated prompts keep waiting behind the fence and a stopped session with queued prompts shows a startup banner saying so, while `no_revive` senders are refused. For a tracked runtime that cannot prove settlement, externally stop only that execution on its original host or pinned container and retry `aoe acp stop <id>`.

ACP session-ID and store assignments do not consume a committed Stop or dormancy marker, even when the originating worker epoch is still current. An assignment does not resolve a failed operation or clear its diagnostic. Native lifecycle and queue-wake producers own wake decisions before launch admission. Uncorrelated assignments preserve explicit conversation choices and outstanding import/fork markers; matching opaque IDs do not attest a store. Completion effects use the existing native launch admission or matched retained handoff scope. Attach retains its captured admission on the original lease. Display-only renames do not revoke this conversation-completion scope; pre-birth title checks remain in launch admission.

A legacy Prime record without an attested native cleanup route cannot be retired automatically. Upgrades pin an existing control receipt only when it matches the recorded execution route; otherwise the route and ownership record remain intact with an unknown control path. First identify its original host or container and externally stop every native worker and service belonging to that execution. If that scope cannot be identified or its shutdown cannot be confirmed, retain the record. Do not use a global Prime shutdown that would affect unrelated executions.

After confirming native shutdown and verifying the original runner has exited, run `aoe acp recover <id> --confirm-prime-stopped` on the original worker host. The flag is an operator attestation, not proof obtained by AoE. Recovery refuses live original runners, attested native routes, non-Prime records, and changed execution identities. It retires only the selected record and runner sockets, not conversation history.

Malformed registry bytes remain an admission fence. After externally stopping the original runner and all its host or container native processes, use `aoe acp recover <id> --confirm-worker-stopped`. This covers unattested legacy runners and orphaned runner groups after external settlement. Recovery observes rather than signals: a known runner or group still executing, a live control-socket peer, changed evidence, or failed cleanup of an attested native route prevents retirement. Unidentified native receipts remain intact. If the original scope cannot be identified and stopped, retain the record rather than discarding it.

Prime 0.10.0 does not advertise ACP `session/load`. Reattachment preserves a live session. A cold start cannot load the selected conversation. AoE keeps its retained transcript and waits for you to choose **Start fresh** in the dashboard.

### Switching provider

A session whose agent declares [providers](plugin-api.md#provider-routing-api-76) can be moved between them without losing its transcript, from the provider picker next to the model picker or with `aoe acp switch-provider <session> <provider>`. Claude declares `api` (the direct API), `bedrock` and `vertex`; other built-in agents declare none.

For Claude the pick only sets `CLAUDE_CODE_USE_BEDROCK` and `CLAUDE_CODE_USE_VERTEX`, and it outranks both the host environment and the `environment` list. Credentials are not provisioned by it: the target provider's own variables (`ANTHROPIC_VERTEX_PROJECT_ID` and `CLOUD_ML_REGION` for Vertex, the AWS credential chain for Bedrock) must already be present where `aoe serve` runs, or the next turn fails on authentication.

Two further effects are worth knowing before you switch:

- The model the session chose is reset, because model ids differ between providers and a resumed conversation would otherwise stay on the model it last ran. Claude moves to the new provider's default; another adapter moves to the model its plugin [declares for this](plugin-api.md#acp-agent-contribution-api-37), or else its configured default or a model pin decides the next model. Pick a model again afterwards if you want another.
- A sandboxed session's container is recreated when the new provider changes the variables or credential files it gets, as every Claude pick does, since those are fixed when the container is built. Anything written inside the container but outside the workspace volume is lost. AoE removes the old container only once the agent has opened its conversation in the new one and the switch is saved: if the new container cannot be started, or AoE cannot get the image or tell whether the container has to change, the session stays on its current provider. Apple Container cannot keep the old one meanwhile, so AoE refuses such a switch and leaves the agent running: stop the session, remove the container with `container delete <name>`, then switch again. With a `before_start` hook AoE can refuse only after the agent stopped, and then tries to start it again. If AoE cannot tell what the container would get, that start is refused too, until you fix what the error names. A session that was stopped stays stopped.

A switch to another agent treats the container the same way. When its new container cannot be started, in Structured or Terminal view, the session stays on its current agent and keeps the old container. The error, or the Daemon log it points to, has the cause.

If the container is fine but the agent itself cannot start, for example because it is not installed or not signed in, or because it refuses to open the conversation, the session stays on its current agent and provider in its old container, and AoE starts that agent again if it was running. Fix what the error or the Daemon log names, then switch again. When AoE cannot tell whether the new agent opened the conversation, for example because it gave no answer within 10 minutes, or a stop or a Daemon restart cut it off, the session stays on the new pick and is blocked until you recover it in the web dashboard. A session that was stopped stays stopped. When the sandbox has no sign-in for the new agent or provider at all, AoE refuses the switch before it stops the agent. An agent that reports a missing sign-in only at its first prompt, as Claude can, is switched to all the same, and that prompt fails.

While a switch of a sandboxed session is not finished, AoE opens no new sandbox terminal for it: the switch may still replace or remove the container. A sandbox terminal that is still running stays reachable.

The switch is refused while a turn or a background agent is running, since it restarts the worker. Once idle, the worker restarts and resumes the same conversation.

The CLI follows conversation access by default. Startup alone is not confirmation: an adapter can accept a load and refuse that conversation on its first real message. After startup, `aoe acp switch-provider` waits for a successful, genuine `end_turn` response to a user message on that same worker and loaded conversation, or a refusal, reset or interruption. It sends no probe and can wait indefinitely if nobody sends a message. You can send from another client while it waits; the composer and queue remain usable. Confirmation proves acceptance through that request, not semantic recall of all prior content or perpetual continuity.

Use `--no-follow` to return after startup without claiming confirmed access. Before submitting, the CLI prints an operation id and a read-only recovery command:

```sh
aoe acp switch-provider SESSION vertex --no-follow
aoe acp provider-switch-outcome SESSION SWITCH_ID
aoe acp provider-switch-outcome SESSION SWITCH_ID --follow --json
```

`--json` emits complete outcome snapshots as NDJSON; diagnostics go to stderr. Validated observation exits 0. A refused switch means the new provider rejected the conversation: the CLI warns and exits 1. A refusal while loading leaves the session on its previous provider. A refusal at the first prompt happens after the switch was saved: switch back with `aoe acp switch-provider SESSION PREVIOUS_PROVIDER`, or recover in the web dashboard. AoE never starts a new conversation on its own. A reset (**Start fresh** or `/clear`) warns about lost conversation context and exits 1; failed, interrupted or superseded operations also exit 1 without claiming rollback or context loss. Ctrl-C detaches only the observer (exit 130), without cancelling a real prompt or undoing the switch. On disconnect the CLI reads the same operation before reconnecting; it never resubmits the switch. If status cannot be recovered, use the printed inspection command rather than starting another mutation. An unknown or purged id does not prove that no switch ran.

A stopped or replaced worker ends pending observation as unconfirmed. Cancelling just a prompt or receiving an inconclusive response can leave the same operation waiting for another real message. Dashboard and TUI notices are nonblocking and restore from the durable outcome after reconnect; transcript retention does not determine the result. An older Daemon without outcomes can still report startup, but default CLI following fails explicitly rather than treating `context_reset=false` as confirmation.

### Feature matrix

Features depend on the ACP adapter and its profile:

| Feature | Claude | Codex | OpenCode | Gemini | Other ACP |
|---------|:------:|:-----:|:--------:|:------:|:---------:|
| Streaming text, tool-call cards, approvals | ✓ | ✓ | ✓ | ✓ | ✓ |
| Mode picker | ✓ | depends | ✓ | depends | depends |
| Slash-command palette | ✓ | depends | ✓ | ✓ | depends |
| Usage / context-window display | ✓ | depends | ✓ | ✓ | depends |
| `/clear` boundary divider | `/clear` | `/new` | `/new` | none | none |
| TodoWrite / Skill / ExitPlanMode / ScheduleWakeup cards | ✓ | — | — | — | — |
| Subagent indentation | ✓ | codex-acp 2.7.0+ | unverified | — | — |
| Per-subagent state and Stop | ✓ | unverified | — | — | — |
| Workflow agents in the Background pane | ✓ | — | — | — | — |
| Session resume across `aoe serve` restart | ✓ | depends | ✓ | depends | depends |

In a sandboxed session a Claude `Workflow` run is not tracked, like a backgrounded command: the session can show idle while its agents still work.

Capabilities depend on channels the adapter advertises; unavailable mode, slash-command or usage controls stay empty rather than stale. Codex currently advertises no Plan-mode channel. With the bundled codex-acp 2.6.0, each Codex subagent gets a Sub agents row with its state, but its tool calls stay unnested in the parent thread; nesting needs codex-acp 2.7.0 or newer. Codex subagent support has not been checked against a live session. OpenCode 1.16.0 or newer improves edit/think classification, read output and permission context; older versions use generic cards and prompts. Report unexpected `tool.kind` and `tool.name` values. See [agent profiles](development/internals/structured-view.md#agent-profiles).

## Quickstart

One command configures the default: `aoe setup` installs the bundled `pi-acp` adapter
with consent, sets `acp.default_agent = "pi"` and `acp.structured_view = "structured"`
without overwriting values you set, and prints the Pi CLI and companion plugin steps when needed.
See [Structured View Quickstart](structured-view/quickstart.md) for the flag list and undo
instructions.

In the web dashboard, create a session and choose an ACP-capable agent; **Structured** defaults on. In the TUI dialog the default is terminal view; tick Structured there. Set `acp.structured_view` to `terminal` to preselect terminal view, or `off` to hide the option. To keep one Agent in structured view while the others stay terminal, set `acp.structured_view = "terminal"` and name it in `acp.structured_view_agents`, for example `structured_view_agents = ["omp"]`. The CLI takes the same default; to opt in for a single session use:

```bash
aoe acp doctor
aoe add . --cmd claude --structured-view
aoe add . --agent codex --model gpt-5
aoe add . --agent codex --effort high
```

`--agent` implies structured view and refuses an uninstalled adapter with an install hint. `--structured-view` without `--agent` can fall back to terminal view with a warning. If you decline the repository hooks needed to find the adapter, creation is refused instead. The TUI and the web dashboard refuse such a session with the same hint before anything is created. The web wizard also disables Structured view ahead of time, saying the Agent's ACP adapter isn't installed where the Daemon runs and offering its install command (or, for an adapter aoe installs, that the Agent isn't ready and `aoe acp doctor` says why), when the server reports that the selected Profile and project would refuse it (counting both their hooks), Sandbox is off and there is no command override. Until the server answers for a newly chosen project, Structured view stays available for an agent that is ACP-capable without the repository, and the create's own check decides; an agent that only the repository's `agent_detect_as` makes ACP-capable shows Structured view as unavailable until the answer arrives. An adapter aoe pins counts as installed when the agent CLI it drives is found, since a Session start installs aoe's copy; with `acp.auto_install_adapters` off, aoe's copy must already be installed. Any other adapter counts as installed when aoe finds it, when it is on the PATH set by [`environment`](guides/configuration.md#host-environment), or when a `before_session` hook is configured, or an `on_create` or `on_launch` hook will run first (the profile's, or the repository's unless this create skips it), since any of them may set PATH or install the adapter. A relative PATH entry is searched from the session's directory; for a new worktree or scratch session, which doesn't exist yet when the check runs, it counts. Sandboxed sessions skip the check, since the adapter runs inside the container, whose image must bundle it.

## Requirements

- Node.js 22+ on `PATH` (the structured view spawns an ACP agent subprocess).
- For Claude Code, a `claude auth login` session.

For the adapters aoe pins, a Session start downloads a Node when none fits. For other adapters, a missing or too old Node makes the session fall back to the terminal view with an actionable warning. Verify with `aoe acp doctor`:

```bash
aoe acp doctor                                  # reports Node + each configured agent's reachability
aoe acp doctor --fix                            # install every declared adapter, plugins' included, now
aoe acp doctor --fix --adapter codex-acp        # install one bundled adapter instead
aoe acp doctor --fix --all-adapters             # install every bundled adapter and every plugin-declared one
```

`--adapter` also takes an agent id. Each agent's row in the report says how to get a missing command and whether the version a session on this host would run is too old. When your config, a plugin, an exported variable the agent gets, such as an API key, a relative folder on `PATH`, or a running Daemon with another `PATH`, `HOME` or `XDG_*` folder can make a session run another copy, the row only notes the version it found, and the session checks it at start. Doctor asks the Daemon which `PATH` and variables it would give the agent and which versions of its own adapters it runs, and reads your shell's when no Daemon runs. Such a row is marked `[-- ]` when that version is below the minimum, and doesn't change the exit code. An `agent_config_dir` counts only for Claude, Codex, OpenCode and Pi, and only when every name that starts the agent has one, `agent_detect_as` agents included. When your profile's `agent_command_override` replaces an adapter aoe installs for a plugin, the row notes that too. When your profile's `agent_acp_cmd` or `agent_detect_as` replaces every name of a plugin's agent (its id, its tool, its aliases, and `claude-code` for `claude`), doctor doesn't check that row's minimum version. Names that `acp.allowed_agents` refuses don't count for any agent. A version manager that picks a version per folder is read from the folder you run doctor in. The report lists each plugin-declared adapter with its plugin id as installed, not installed, or installed at the first session start.

`--fix` installs a pinned adapter under the [app directory](guides/configuration.md#file-locations) at `acp-worker/adapter-versions/<adapter>/<version>/`, and a plugin-declared one under `acp-worker/plugin-adapters/<plugin_id>/<agent_id>/<binary>/<version>/`, the same install a Session start runs, without sudo or a global npm install.

It exits 0 when Node and at least one agent are usable, 1 when neither is, and 2 for anything in between, including an agent known to be outdated or unavailable. Pass `--json` for machine-readable output; it uses the same exit codes. Install the native CLIs (opencode / gemini / vibe / omp / kimi / prime-agent) through their own channels.

## Choosing the view per session

- **Web wizard and TUI dialog:** `acp.structured_view = "auto"` defaults to structured in the web wizard and terminal in the TUI. Set it to `terminal` or `structured` to preselect that view in both, or `off` to hide the option. `off` still hides structured view for every Agent, above this list; otherwise `acp.structured_view_agents` names Agents that default to structured in place of `auto` or `terminal`, so pairing it with `acp.structured_view = "terminal"` keeps OMP structured while the rest stay terminal. The per-session choice wins, and switching the Agent in the dialog updates the toggle until you set it yourself.
- **CLI and MCP:** `aoe add` and the MCP `create_session` tool open the Agent's configured default view, the same list first and then `acp.structured_view`, falling back to terminal for an Agent that cannot run structured view. `--structured-view`, `--terminal-view` or `--agent` (and an explicit MCP `view`) still win.
- Either way, an existing active session can switch views: the web sidebar's right-click menu or the session header menu (**Show structured view on this device** / **Show terminal on this device** where the Session's runtime serves the surface, and **Switch to structured view…** / **Switch to terminal…** where it does not) and the TUI's right-click context menu (requires a healthy runtime; archived, trashed, and still-creating rows are excluded until they leave that state). Where the Session's runtime already serves the requested surface, the web action changes only this browser's surface choice and leaves the Session's runtime alone, so another device keeps its own view. Where the requested surface is not served (a worker runtime has no terminal, or a pane runtime has no transcript feed for cards), the web action opens the runtime-conversion dialog, which names the effect on other clients, and both surfaces confirm first. The worktree, open files, and commits are always preserved. For a **claude** session, the conversation is kept in both directions only when AoE can resolve a shared native store. A terminal switch whose store cannot be resolved, or which the structured worker does not share, is refused with HTTP 409 and `set-session-id --store` recovery guidance. A switch that chooses `conversation: fresh` (the web dialog's start-fresh choice) starts a new conversation instead. A switch that sends the plan the dialog showed (`expected`) is refused with 409 `plan_changed` when the plan has changed since, so the dialog asks again. Every other agent starts fresh on the target surface, unless the session already has a stored conversation that Terminal view can resume: it resumes that one, and the check reports it as `earlier_conversation`. A stored conversation the Terminal launch cannot resume (a sandboxed copilot session, for example) starts fresh, and the check reports `agent_not_resumable`. A stored conversation the launch cannot attest (a Codex thread with no verifiable rollout, for example) refuses a switch without `conversation: fresh` with 409 `resume_unverifiable` while the session stays in structured view; restore the agent's store, or run `aoe session set-session-id <session> ""` to start fresh. The web dialog offers the start-fresh choice, and a switch with `conversation: fresh` starts a new conversation. A session whose command or arguments carry the agent's own session flag (`--resume <id>`, for example) lets that flag pick the conversation. A switch that also chooses a conversation is refused with 409 `command_selects_conversation`, and one where AoE also holds a conversation for the session with 409 `command_selector_conflict`; remove the flag to switch. A switch owed from before that refusal ends in Terminal view with the session in Error: restart it with the flag removed, or run `aoe session set-session-id <session> ""` and restart it to run its command as written. While a switch of the agent or provider of a sandboxed session is not finished, the switch to terminal view is refused with 409 `lifecycle_locked`. A switch to terminal view of a sandboxed session whose container cannot start is refused with 409 `sandbox_start_failed` and the session stays in structured view; sandbox login, hook and lifecycle failures keep their own codes. A fresh start against a stopped sandbox is refused with 409 `sandboxed`: start the container first, then switch. A switch that adopts a terminal pane that is already live launches nothing, so no container is set up. When a pending agent switch finds the previous agent's container running under the same name, the destination's container is built after the switch instead, and a failure there leaves the session in terminal view with the error in its startup banner. Fix the cause and restart the session, or switch back to structured view.

If the agent cannot resume a prior conversation, AoE does not silently replace it or resend a prompt. Recorded terminal context and an explicitly selected conversation count as prior context. Reattaching to the same live conversation does not add a reset.

- **Definite refusal:** The requested operation did not succeed. If the dashboard offers **Retry**, it attempts to open the exact selected conversation in its bound store. It does not start a different conversation or resend the failed prompt.
- **Unconfirmed outcome:** AoE cannot verify which conversation can receive messages. The retained transcript remains available, but its presence does not prove that the agent's conversation was saved or can be resumed. Prompts cannot run against unconfirmed context.
- **Start fresh:** Confirm this choice in the dashboard to start without the previous context. Saved messages stay visible. The new context must be confirmed before it can receive prompts. If your selection changes before recovery, review the updated session and choose again.

A supported clear command, such as `/clear`, changes the active conversation only after AoE confirms the replacement. If AoE refuses it because work or a request is still pending, finish that work or answer the request before trying again. An unconfirmed clear is not a refusal: the agent may already have started a new conversation. Check the dashboard rather than assuming either context is ready.

See [Session persistence](structured-view/controls.md#session-persistence).

Non-ACP tools always run in the terminal view.

See the [local Daemon workflow](guides/web-dashboard.md#starting-the-server) for startup, shutdown, and recovery. Structured sidebar statuses arrive through the runtime WebSocket. Reconnecting restores live state.

In the native TUI, wrapping and copying keep Unicode grapheme clusters intact
across ANSI style changes. A cluster uses its first code point's style.

### Inspecting Trash in the TUI

Select a session in the expanded **Trash** section to read its retained ACP
transcript. Inspection never starts an agent or prepares a terminal or tool pane,
regardless of the session's current view or click preference.

Scroll with the mouse wheel. Without reader focus, use **Earlier/Later** in the
footer or **Shift+PageUp/PageDown**. Press **Enter** to focus the reader and use
**Up/Down**, **PageUp/PageDown**, and **Home/End**. Drag over text to copy it.
**Esc** returns to the session list. Restore and permanent deletion remain
separate management actions shown in the footer.

Opening **System Health** releases reader keyboard focus. Press **Enter** to
return to the selected Trash transcript.

Tool arguments, structured changes, and retained text output are shown without
the active view's preview limits, including successful calls. Scroll and drag to
copy their full retained text. Media stays represented by descriptive placeholders.
Text retained before a media-only completion remains readable beside those
placeholders.
Unfinished text snapshots remain readable even when their start or completion
event is unavailable. They are labeled **completion unavailable**, not marked
successful or stopped. Wrapping and copy preserve painted Unicode graphemes.

The reader refreshes available content automatically, including replacements or
backfills that leave sequence bounds unchanged, and preserves focus and scroll
position. Read failures keep the last loaded content visible with an error.
Content, size, or theme changes clear the previous text selection.

Retained reads use one complete history snapshot. If stored history changes,
including an append, the reader rejects mixed content and retries while keeping
the last readable view. An incomplete but unchanged history does not repeatedly
reload. See [retained history internals](development/internals/structured-view.md#retained-history-consistency)
for the storage and migration contract.

Dialogs close when their target session changes or disappears. Trash context
menus reject actions if their original session, profile, lifecycle generation,
or runtime epoch changes. Restore and permanent deletion never target a
replacement selection.

An unfinished Trash transition offers **Retry Trash** in the TUI context menu and
web Trash controls. A fresh owner remains busy; an unverified retained checkout
can still prevent completion. Retry is an explicit management action, never part
of opening the transcript.
The TUI command palette exposes Restore and Retry Trash using
the same lifecycle-gated actions as the context menu. Opening Trash confirmation
captures its runtime epoch; a daemon replacement invalidates the confirmation.
Trash remains read-only without discarding untargeted pending composer paste.
Web recovery lists unfinished members of mixed live/Trash workspaces separately.
It never retries or restores a live sibling. Restore receipts keep their native
revision so a late older Retry cannot replace the restored row.

If Retry cannot verify the checkout, keep the record in Trash and inspect its
retained history read-only. There is no record-only removal action. A fresh
runtime, profile, or lifecycle generation requires fresh recovery consent.

The reader shows retained ACP history, including events
recorded before a switch to terminal view. Missing or unreadable event ranges
trigger a global incomplete-history warning, even when no readable transcript
rows remain. The reader does not import native agent history files: their formats
and availability vary by agent and execution environment.
Missing content and read failures are shown without restarting the agent.
Destroyed tmux scrollback cannot be recovered by this reader.

### Launch command and session naming

`--cmd <tool>` uses `session.agent_command_override`, preserving required ACP arguments, such as `opencode acp`. Adapter-backed agents use `session.agent_acp_cmd` for a full command swap. The wizard displays the resolved command read-only.

`aoe add` names a session from `--title`, then its worktree branch, then a generated name. `-i` or `--interactive` prompts as the TUI and wizard do. Set per-agent web defaults under `[acp.acp_defaults.<agent>]`, as shown below.

A structured session with a generated name can be titled after its first completed turn. Automatic rename changes only the title, never the directory or a manually chosen title. See [smart-rename settings](guides/configuration.md#session) for agent, sandbox and model rules.

Naming uses the whole first-turn transcript and waits until that turn ends, avoiding a concurrent one-shot against the live agent.

`session.smart_rename_agent` selects a one-shot-capable agent for titles and conversation summaries; empty uses the session's agent. **Auto-name now**, TUI `v`, or its command-palette action runs even with automatic naming off and can replace the current title. Automatic naming never replaces a manually chosen title.

Manual structured rename waits for the result and reports a skipped operation, provider failure, or deadline expiry without exposing provider output. An unsuccessful rename leaves the existing title intact.

The sidebar shows **Auto-name** for an eligible default-named session and **Naming…** while its title call runs.

Two chips flag a session that has parked itself but is still alive, so an agent waiting on background work does not read as a dead idle session. A `⏰` countdown shows when the agent scheduled a wakeup (a `ScheduleWakeup` call or a `/loop` run) and ticks down to the fire time. A `👁 monitoring` badge shows when the agent armed a `Monitor` (a background watch, for example waiting for a build or `cargo clippy` to finish); it has no fixed end time, so it stays put while the monitor keeps re-invoking the agent and clears once you send the session a new prompt.

```toml
[acp.acp_defaults.opencode]
model = "openai/gpt-5.5"
effort = "high"           # default thinking level
mode = "plan"             # default mode, applied when the agent advertises one

# Per-model thinking: overrides `effort` when that model is the resolved model.
[acp.acp_defaults.opencode.effort_by_model]
"openai/gpt-5.5" = "high"
"anthropic/opus" = "low"
```

`model` applies at worker start. `effort` and `mode` use advertised ACP config options and are skipped with a warning when unsupported. A matching `effort_by_model` entry overrides flat `effort`. Web **Agent defaults** exposes the same values from each agent's last advertised choices.

The `[acp]` block holds the structured view's global tuning knobs (timeouts, concurrency, watchdog grace). See [Structured View Internals](development/internals/structured-view.md#global-tuning-acp) for the full list.

## Agent artifacts

Each session gets a managed artifact directory, exposed to the agent as `AOE_ARTIFACT_DIR` (bind-mounted at `/aoe/artifacts` inside a sandbox). A screenshot or status file the agent writes there is served over an authenticated, session-scoped route and opens in the dashboard: transcript links open the file in a new tab, and markdown images render inline. Files written elsewhere (an arbitrary `/tmp` path, for example) cannot be served and render as plain, non-clickable text. To make a generated artifact viewable, write it under `$AOE_ARTIFACT_DIR`.

## Cross-machine attach

Set `AOE_DAEMON_URL` (and optionally `AOE_DAEMON_TOKEN`) to point at a remote `aoe serve`:

```sh
AOE_DAEMON_URL=https://aoe.example.com AOE_DAEMON_TOKEN=… aoe   # remote session picker
aoe acp attach <session_id> --daemon-url https://aoe.example.com
```

`AOE_DAEMON_URL` selects that Daemon for the TUI, `aoe serve --status` and Daemon-backed ACP commands. The TUI shows a remote session picker; tmux attach, `aoe stop`, file editing and worker recovery still need the original machine or SSH. Unset the variable to select the local endpoint again.

The remote picker uses bearer authentication only. Credentials require HTTPS outside loopback; an authenticated plaintext remote HTTP endpoint is refused. Runtime CLI reads alone permit non-loopback HTTP without credentials, and pin `localhost` to loopback without DNS. See [runtime CLI reads](api.md#runtime-cli-reads) for endpoint and fallback rules.

With no explicit remote or TCP endpoint, native clients use the local owner-verified Unix API and need neither credential variable. The kernel peer identity authorizes the connection, including when the dashboard runs with `--behind-proxy`. This is a same-OS-user trust boundary, not daemon-instance authentication; namespace and tmux checks establish runtime consistency. See the [native transport trust model](api.md#authentication).

For runtime reads and ACP requests to a daemon running `--auth=passphrase`, use `AOE_DAEMON_PASSPHRASE` instead of a bearer token. These clients share the `/api/login` handshake, device binding, and persisted session cache. Login secrets never follow redirects; loopback login bypasses environment proxies. ACP TCP discovery can also read the saved `serve.passphrase` file. A revoked cached session triggers a fresh login; failed authentication never substitutes local rows. TCP loopback clients must authenticate and step up for sensitive writes, with or without a proxy. See [dashboard authentication](guides/web-dashboard.md#authentication).

## Headless CLI verbs

These `aoe acp` commands operate against the same daemon. Targeted conversation recovery (**Retry** and **Start fresh**) is available in the web dashboard, not in the TUI or CLI. A regular worker restart does not authorize either recovery choice.

| Verb | What it does |
|------|--------------|
| `aoe acp history <id>` | Print the transcript: whole agent messages, user prompts, one line per tool call. `--last N` and `--role user,agent,tool,notice` select entries; `--json` emits raw frames |
| `aoe acp status <id>` | Print highest/lowest seq and the daemon source |
| `aoe acp prompt <id> <text>` | Send a prompt (`-` reads stdin) |
| `aoe acp approve <id> <nonce> [--always\|--deny\|--option <id>]` | Resolve a pending approval |
| `aoe acp cancel <id>` | Cancel the in-flight prompt |
| `aoe acp set-option <id> <config_id> <value>` | Set a model, mode or effort option on a running session |
| `aoe acp tail <id>` | Stream broadcast frames as JSON lines |
| `aoe acp attach <id>` | Open the TUI structured view for this session |
| `aoe acp switch-provider <id> <provider> [--no-follow] [--json]` | Start a provider switch and, by default, follow confirmation through a real message |
| `aoe acp provider-switch-outcome <id> <switch_id> [--follow] [--json]` | Inspect or resume observation without submitting another switch |
| `aoe acp stop` / `kill` / `restart` / `logs` / `switch-agent` | Worker management |
| `aoe acp recover <id> --confirm-prime-stopped` | Retire an identifiable missing-route Prime record after operator-confirmed native shutdown |
| `aoe acp recover <id> --confirm-worker-stopped` | Retire malformed or unattested legacy ownership after external shutdown confirmation |
| `aoe ps --acp` | List workers with their ACP columns (BUILD, MODEL, CWD, SOCKET); add `--dead` to include dead and orphaned ones. Replaces the removed `aoe acp ps` |

Daemon-backed verbs start a detached local daemon (loopback only) when none answers and print `Started aoe daemon (pid N)` on stderr. They never start one with `AOE_DAEMON_URL`/`--daemon-url` set, or with `--no-autostart` / `AOE_NO_AUTOSTART=1`; then they exit with a hint. Recovery operates on the local worker registry, so run it on the original worker host, using SSH for a remote host.
