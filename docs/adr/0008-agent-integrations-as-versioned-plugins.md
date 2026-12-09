# Agent integrations are versioned plugins

Status: proposed. Answers #4571 and sets the direction for epic #5289. Terms follow
`CONTEXT.md`: **Plugin**, **Manifest**, **Contribution**, **Capability**, and the
**Agent declaration** this record adds.

#4571 asked how far AoE should go in managing the agent-side half of a provider
integration, such as status hooks, extensions and session capture, and what the
abort criterion should be. Most of the framework its comments sketched already
landed. What is left is a single contract hole, and the question of where
provider code lives once that hole is closed.

## Context

- The `agent_integrations` section of a Manifest (API 19, with these
  declarations from API 21 through 40) already declares a tool's launch
  command, flags, ready markers, resume argv, capture contexts, reply keys,
  status hooks, trust record and structured-view profile.
  Core consumes those declarations through `DeclaredAgent`, with offline
  fallbacks in `assets/agents/` for the tools AoE still bundles.
- OMP is already out: it is no longer in `AGENTS`, and `plugin-omp` is pinned in
  `plugins/featured.toml`. Its two historical session behaviours, a launch
  wrapper and a pane-scoped conversation store, are the reason a plugin now
  needs a launch-time hook at all.
- Core still carries provider-specific routing and capture:
  `src/session/instance/omp.rs`, `src/session/capture/omp/`, and OpenCode
  preassigned session ids.
- `session_id.launch_method` is validated and never called (#6062). No host
  applies a plugin-supplied wrapper, so a provider whose launch cannot be
  expressed as a command plus flags keeps that detail in `AgentDef`, in core.
- What core actually does at launch for OMP is not a wrapper the provider asks
  for. `wrap_omp_launch` rewrites OMP's per-terminal breadcrumb, installs a
  pending sentinel, and gates the launch on the host publishing
  `AOE_OMP_CAPTURE_READY`, all so the host can find the conversation file it is
  about to parse from outside. `plugin-omp` #28 removes that reason by having
  the agent-side extension publish the id it already knows into the session's
  sidecar. What remains of OMP's launch detail is store routing, which OMP reads
  from environment keys.
- A provider with no plugin for status or replies leaves the user on a pane
  heuristic (#3379), and the opt-in first-use flow for a companion extension
  does not exist yet (#4740).
- `AgentDef` remains the extension point for the sixteen tools in `AGENTS`,
  Claude Code among them (#5308).

## Decision

- **A supported agent is an Agent declaration in a Plugin, not an `AgentDef` in
  core.** A new agent arrives as a plugin in its own repository, pinned in
  `plugins/featured.toml`, and core gains no new provider module.
- **Core keeps the generic mechanisms and the fallbacks.** That is the capture
  protocol, pane detection used while a declaration is missing or disabled,
  hook and trust installation, the reserved-namespace rules that let a plugin
  replace a bundled fallback, and the precedence of custom agents and
  `agent_command_override` over any declaration.
- **A plugin supplies launch detail through declaration fields, not through a
  call.** `launch.env` (API 40) carries the environment a provider's launch adds
  on the host and in a sandbox, with values templated over a closed set:
  `{cwd}`, `{home}`, `{instance_dir}`, `{instance_id}`, `{launch_id}`. Each is
  resolved for one launch and quoted as a single `env` assignment. An unknown
  name, or an unclosed brace, fails manifest validation at install, so a missing
  value never becomes a refused launch. The host validates the field today and
  applies it in the follow-up that uses it (#6062), the same way API 22 declared
  session-id capture before #6060 consumed it.
- **`session_id.launch_method` is not built.** A worker RPC returning a launch
  wrapper would put an async call into a synchronous launch pipeline that runs
  where no plugin worker does (a TUI launch holds no worker handle, and workers
  only run under `aoe serve`), and would force a policy for the timeout, error,
  malformed and oversize cases: either refuse a managed launch or run the agent
  unwrapped after promising to wrap it. Both answers are worse than not asking.
- **A provider that needs more than data ships its own executable.** A launch
  declaration whose `command` names a program the plugin builds can wrap itself,
  so dynamic launch logic has a home that needs no host call and no new field.
  The launch resolves that executable the way it resolves any other command,
  from `PATH` and the session's directory, and never against the plugin
  directory, whose `.aoe-build/` holds worker entrypoints instead. So the
  plugin installs the program somewhere the launch can find it and names that
  place in the command: a leading `PATH=` assignment, which the manifest
  grammar allows, or an absolute path.
- When a provider needs behaviour no field expresses, core adds a contract field
  and bumps `api_version`. It does not add a branch keyed on a tool name.
- **Retirement is per provider and follows its declaration:** a host release
  that applies `launch.env`, then the plugin declaring its launch, then the core
  path is deleted. OMP (#6063), OpenCode (#6064), then the detection-only and
  install gaps (#3379, #4740), then Claude Code (#5308).
- **The abort criterion from #4571 stands.** If the second provider needs a new
  provider-specific core path rather than a contract field, this decision is
  revisited. Pi (#5292) is the test, because it has no plugin and no capture yet.

## Considered options

- **Keep `AgentDef` as the extension point and add plugin fields ad hoc.**
  Rejected: adding one agent then means rebuilding AoE, every provider change
  waits on a core release, and the declaration and the core entry drift until
  neither can be removed without breaking the other. It also fails #4571's own
  abort test on the first provider.
- **A compile-time registry behind cargo features.** Rejected: the code stays
  in tree and still ships only when AoE ships, so it buys selection without
  buying independent release.
- **One external binary per provider that AoE shells out to.** Rejected: a
  second lifecycle, transport and version contract to design and keep, which is
  the duplicate lifecycle machinery #4571 said would end the attempt.
- **Move every provider at once and delete `AgentDef`.** Rejected: Claude Code
  is still the bundled default and an offline fallback, so the table shrinks as
  each plugin proves it can replace its entry.
- **A `launch_method` worker RPC returning a wrapper argv and tmux env.**
  Rejected: it is the only shape that needs a call, and a call at launch needs a
  worker that a TUI launch does not have. It also duplicates what a templated
  environment already says for the provider that motivated it, and leaves an
  answered question (what happens on timeout) that no field asks.

## Consequences

- #4571 closes as superseded by epic #5289 once this record lands.
- `docs/plugin-api.md` documents `launch.env` with the same "validated, not yet
  applied" status `session_id.method` already carries, and the sentence that
  promised a `launch_method` wrapper is gone.
- Agents ship on their own cadence, so `api_version` is the compatibility
  boundary. A plugin pinned in `featured.toml` may lag or lead core, and the
  host keeps failing closed: a declaration that is present but unusable owns the
  status as `Unknown` rather than handing the session back to the pane, though a
  provider reporting a version outside its declared ranges and a sandbox whose
  report has not arrived keep pane detection.
- Retiring a provider's core code is a breaking change for anyone who assumed
  the tool worked without its plugin. A release that retires one says so, and
  the bundled fallback stays the only guaranteed offline support.
- Pane detection stays in core as the fallback for a tool with no approved,
  active declaration, so retiring a provider's core path deletes its
  provider-specific launch and capture code and leaves that fallback in place.
- [`docs/development/adding-agents.md`](../development/adding-agents.md)
  describes the plugin path. Its core checklist is for a bundled fallback, not
  for new support.
