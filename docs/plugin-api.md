# Plugin API Reference

The field-by-field reference for `aoe-plugin.toml`, the manifest every Agent of Empires plugin ships. The schema lives in the `aoe-plugin-api` crate (`PluginManifest`) and is the source of truth; the host parses it strictly, so unknown keys are rejected and every key here maps to a schema field. For a guided introduction, see [Writing Plugins](development/writing-plugins.md).

## Versioning

A manifest carries two independent version axes.

| Key | Meaning |
|---|---|
| `api_version` | The manifest *schema* version. The current schema is `76`. The host rejects a manifest whose `api_version` is newer than it supports. |
| `aoe_version` | A semver requirement on the *host app* version, e.g. `">=1.11.0, <2.0.0"`. The host refuses to install, and skips loading, a plugin whose requirement excludes the running version. Optional; requires `api_version >= 4`. |

Each key below notes the `api_version` it needs. Target the newest schema your plugin uses, and set `aoe_version` to the host range you have tested.

The schema version rises at most once per `aoe` release, so keys added for the same release share a number. Until that release ships, a nightly can support the number without having every key that will need it; it then rejects such a key as an unknown field, not the number as too new.

Schema 44 adds the page input hints `input.touch`, `input.key`, and `input.focus`. A page loads them with the bridge script and does not have to raise `api_version` for that. Set `api_version` to 44 when the plugin requires a host that accepts those hints.

Schema 45 adds the page bridge method `openUrl`. The dashboard does not read the manifest's `api_version` for it, only the `browser_open` grant. Set `api_version` to 45 when the plugin requires a host that has it.

## Top-level fields

```toml
id = "dev.example.my-plugin"
name = "My Plugin"
version = "0.1.0"
api_version = 76
aoe_version = ">=1.11.0, <2.0.0"
description = "What the plugin does."
capabilities = ["runtime.worker"]
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `id` | string | yes | Plugin id (see [Plugin id](#plugin-id)). Namespaces config, events, and action names. |
| `name` | string | yes | Human-readable display name. |
| `version` | string | yes | Semantic version of the plugin. |
| `api_version` | integer | yes | Manifest schema version, `1` to `76`. |
| `description` | string | no | Shown in plugin listings. Defaults to empty. |
| `aoe_version` | string | no | Host-app semver requirement. Requires `api_version >= 4`. |
| `capabilities` | array of string | no | Runtime grants the worker needs (see [Capabilities](#capabilities)). A manifest with `[runtime]` must declare `runtime.worker`. Static contributions need none; provider-native agent status and replies require `session.integration`. |
| `command_groups` | array of tables | no | Named CLI verbs that nest their commands under `aoe <verb>`. Requires `api_version >= 27`. See [Command groups](#command-groups-api_version--27). |
| `screenshots` | array | no | Up to 8. Requires `api_version >= 5`. See [Screenshots](#screenshots). |
| `suggestions` | table | no | Suggested-session sources the worker publishes. Requires `api_version >= 23` and `runtime.worker`. See [Suggested sessions](#suggested-sessions). |
| `setting_defaults` | table | no | Overrides for core host settings, keyed by canonical path (e.g. `"theme.idle_decay_minutes"`). Resolution is user value, then plugin override, then core default. |
| `agent_integrations` | array of tables | no | Agent tools may declare provider-native communication or optional launch metadata. Requires `api_version >= 19`; the launch, detection, and reply-fallback extensions require API 21, the session-id capture extension requires API 22, and the `hooks` and `trust` tables require API 28, the ready-markers extension requires API 31, `display_name` and `icon` require API 33, the extension-sidecar capture backend requires API 34, `profile` requires API 35, the blocked-markers extension requires API 36, the `acp` table requires API 37 and `acp.agent.provide`, `profile`'s `free_text_options` requires API 38, `detection.pane` requires API 39, and `acp.adapter_args` requires API 42, `extension` requires API 46, `launch.oneshot_flag_takes_prompt` requires API 48, `profile`'s `mcp_title_separator` requires API 49, and `launch.session_name_flag` and `launch.oneshot_cheap_model` require API 52, and a nonempty `launch.env` requires API 54, and `sandbox_mounts` requires API 55, and `profile`'s execution fields require API 57 and `acp`, and `json_named_groups` hooks, the `PreInvocation` and `PostInvocation` events and `root_conversation_id` require API 58, and `location = "home"` trust and list pointers require API 59, and `acp.profile.initial_mode` requires API 60, and `launch.capture.preassign` requires API 62, and `store` requires API 68, and `launch.resume_command` and `launch.managed_argv` require API 72, and `profile`'s `tool_presentations`, `use_agent_wording`, `sign_in` and `startup_error_hints` require API 74, and `profile`'s `startup_banner`, `store`'s `transcript`, `acp.adapter.agent_cli`, `acp.transcript_shared_with_cli`, `acp.structured_fork`, `launch.fork` and `launch.startup_turns` require API 75, and `providers`, `acp.provider_switch_model`, `launch.yolo` `either_generation` and a bare-subcommand `launch.oneshot_flag` require API 76, each with a host implementing them. Provider-native status and replies require `session.integration`. |
| `provider_calls` | array of tables | no | Worker methods the host can call on request. Requires `api_version >= 30`, a `[runtime]` and `runtime.worker`. See [Provider calls](#provider-calls-api_version--30). |

## Agent integrations

Provider-native integrations connect a plugin to status and prompt replies for a terminal agent, separately from ACP and worker RPCs. The host owns session creation, approvals, and lifecycle. The user chooses each response; declaring an integration does not approve tools automatically.

An agent integration declares an optional launch command for an agent tool. Active plugins with a command contribute that tool to AoE's agent picker and CLI when its name is unique across plugin declarations and does not match a configured custom agent. Built-in names and aliases retain precedence under AoE's case-insensitive substring resolver, so a plugin tool containing any such token is omitted from the catalog and a warning names the plugin ID and tool. `aoe add` and a project's default tool also accept a plugin tool's executable or launch alias when only one tool has it; a tool's own name wins over another tool's executable or alias.

Available plugin agents can be selected with `session.default_tool`. Discovery checks the executable after leading `NAME=value` assignments, using the process PATH and then the user's login shell without running the agent command or its arguments.

`command` is a launch line, not a shell script. Up to and including the executable it may contain only literal words separated by spaces or tabs: optional `NAME=value` assignments with valid environment names, followed by the executable. Quotes, backslashes, `$`, backticks, `~`, `#`, empty words, invalid assignment names, and anything the launch shell would act on in that prefix (`;`, `&`, `|`, parentheses, redirections, globs, braces, and whitespace such as a newline) are rejected when the manifest is validated, because discovery cannot reproduce a shell's expansion and field splitting closely enough to agree with the launch. The same rule refuses an executable beginning with `-`, which `env` would read as its own option. Arguments after the executable are passed through untouched and may use any syntax; the agent receives them from the shell exactly as written.

```toml
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "session-helper"
provider_versions = ["^1.2"]
command = "session-helper"
replies = true
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `tool` | string | yes | Lowercase agent id; each tool may appear only once per plugin. |
| `provider_versions` | array of strings | conditional | Required for every entry when the manifest declares `session.integration`, including launch-only entries in a mixed manifest; nonempty valid alternative semver requirements for the agent runtime. A report's `provider_version` must match at least one. Omit only when the manifest declares no `session.integration` (launch-only agents). |
| `command` | string | no | Launch command: optional literal `NAME=value` assignments, then the executable, then free-form agent arguments. |
| `replies` | boolean | no | Explicitly enable provider-native prompt replies; defaults to false. Requires `session.integration`. Status-only integrations do not take over quick-response actions. |

Installing a plugin with agent integrations requires explicit approval. The install preview and CLI/TUI/web prompts show each tool, its command, and its agent declarations. Control and format characters are displayed as escapes. Updates require approval when an integration is added or any declaration changes; removals alone do not. AoE runs the declared command as the user only when that agent is launched.

The host matches status integrations to terminal sessions and rejects missing, malformed, or unsupported runtime versions before consuming reports or sending replies. A live provider that keeps reporting while naming a version outside, or unparseable against, `provider_versions` steps aside even under `native_only`: its report is not consumed and the session keeps pane detection rather than becoming an owned `Unknown`, with a warning naming the tool, the reported version, and the declared ranges. Any other absent, stale, or invalid report is still an owned `Unknown` for `detection.mode = "native_only"`: the declaration owns status once approved. A sandboxed session with no usable report is the exception, because its reports arrive through a bind-mounted hook directory a pre-existing container may lack, so pane detection remains available there.

With `native_or_pane`, daemon polling and `aoe session capture --json` use the same fallback when no report describes the session. Configured status rules decide the result, including `idle` when none matches. Only in the absence of configured rules does a plugin-defined agent use a hook status before `detection.pane`. A `running` hook expires after 900 seconds without a write. A plugin taking over a built-in agent follows the [takeover precedence](#launch-detection-and-reply-fallback-declarations-api-21) below.

The host logs one warning per session, tool and failure kind (missing, stale, rejected) naming that report's own detail and the fix it needs, so a report that never arrived is distinguishable from one that stopped describing the session. A missing report stays quiet for one report lifetime after the launch, and a symlink or other non-regular entry at the report path is rejected rather than reported as missing. The runtime extension must also enforce supported versions before activation. These requirements are independent of the plugin's `version`, AoE host `api_version` / `aoe_version`, and report/reply `schema_version`. Launch-only agent declarations do not enable provider-native status or replies.

For status, a session's own integration takes precedence; an unowned tool may use the integration selected by its detection alias. Reply ownership remains tied to the session's own tool.

### Launch, detection, and reply-fallback declarations (API 21)

These declarations require API 21 and a host that implements them. API 20 hosts reject them; API 20 agent integrations remain supported. Built-in agents and aliases retain precedence. Claude, OMP, OpenCode and Antigravity ship as bundled fallbacks; the OpenCode fallback also keeps opt-in host id preassignment until a plugin takes it over. An approved, enabled launch declaration for `claude`, `omp`, `opencode` or `antigravity` supersedes the bundled contract, including for existing sessions with no stored command, only when the plugin id is in a reserved namespace (`aoe.*` or `agent-of-empires.*`, which load only when featured or installed as a dev plugin) and the declaration has a `launch` table and a `command`; provider status and replies still require their capability and valid reports. If that declaration is absent, disabled, not approved, or from another namespace, the bundled launch remains available; OMP pane detection is available only through an approved, enabled declaration with API 39 or later that supplies `native_or_pane` and `detection.pane`, while Claude's, OpenCode's and Antigravity's bundled detectors remain available. An API 21 launch declaration can take over OMP launch without supplying a pane detector. A session launched through such a declaration records it as its launch declaration (plugin id and declared command); for a session whose launch declaration matches an enabled declaration with pane rules, status follows the precedence under `detection.mode = "native_or_pane"` below (see [ADR 0008](adr/0008-agent-integrations-are-plugins.md)). Core captures nothing for OMP, so an OMP session gets no automatic conversation id without an approved, enabled identity-publishing plugin. The OpenCode fallback preassigns a host conversation id only when `session.opencode_preassign_session_id` is on, and sandboxed OpenCode capture is unsupported; its plugin's extension is a separate install inside OpenCode, and the pinned plugin-opencode 0.2.1 declares no launch or capture and does not take over. An OpenCode plugin release declaring API 76 with launch, capture, `either_generation` yolo and pane rules takes over the bundled launch and gets only the resume and capture it declares. The TUI quick permission response also follows `reply_fallback` for a session that runs the declared bundled program directly with flags, including under a configured command override. A wrapper command gets no quick response, and neither does any such session while the configuration cannot be read.

An approved, enabled `agent-of-empires.prime-agent` replaces the built-in launch for new host Terminal sessions with persistence and restarts of sessions it already owns. The declaration must name the installed `prime-agent` executable with no arguments, use an empty `launch` table, and declare no other agent behavior. AoE keeps the native launch options, conversation store, status and pane readiness. Ineligible declarations do not take over, and the CLI and TUI consent prompts say so. ACP, sandbox, explicit resume, fork, and configured command overrides remain native.

A Prime session that has never been launched by the plugin stays native. An owned session retains its restart owner across a native launch without marking that pane plugin-owned. Ordinary restarts use Prime's native `--resume` for the bound conversation and use the recorded plugin only while its takeover grant remains valid. An explicit [conversation pin](guides/session-resume.md#pinning-or-resetting-a-conversation) remains sticky and uses the native route while armed.

An existing pane launched under a previous Prime declaration can keep provider status and replies only while its recorded plugin and command match an active, separately approved status integration. The launch-only declaration does not grant those capabilities.

AoE validates saved arguments against native Prime rules. Requests for `--no-session` or `--mode rpc`, `--mode daemon`, or `--mode acp` remain native. AoE checks approval when it spawns the tmux client, before waiting for a pane receipt. If approval no longer applies at dispatch, AoE launches the same native command once without assigning plugin ownership. Later revocation does not change ownership recorded for a launch already dispatched; each restart checks approval again.

Approval covers effective Terminal and ACP takeovers and whether the Terminal takeover's sandbox mount rules apply. If a host upgrade newly enables one of these, the plugin pauses until approved again. This applies to the whole plugin, like a change to the inherited ACP environment. If the pause removes a previously approved MCP rewrite hook, sandboxed sessions receive no MCP servers until reapproval or explicit disablement of the plugin. Grants for unchanged behavior remain valid, including when a host upgrade only removes the Prime Terminal takeover from an otherwise unchanged manifest.

Launch flags, instruction templates, environment values, install hints, ready markers, and literal reply keys reject control and Unicode format characters.

The example gathers every launch extension into one entry, so its minimum is `api_version >= 75`. A manifest that omits the newest keys needs correspondingly less, as the list below notes for each.

```toml
capabilities = ["session.integration"]

[[agent_integrations]]
tool = "example-agent"
command = "example-agent"
provider_versions = ["^1.0"]
replies = false

[agent_integrations.launch]
aliases = ["example"]
oneshot_flag = "-p"
oneshot_flag_takes_prompt = true
instruction_flag = "--prompt={}"
model_flag = "--model"
session_name_flag = "--name"
oneshot_cheap_model = "haiku"
resume_command = "/resume {id}"
host_only = false
install_hint = "Install example-agent from its vendor"
send_keys_enter_delay_ms = 150
ready_markers = ["ask anything"]
blocked_markers = ["reached the concurrent session limit"]

[agent_integrations.launch.container_env]
EXAMPLE_HOME = "/state"

[agent_integrations.launch.env]
EXAMPLE_STATE = "{home}/.example/state"
EXAMPLE_ID_FILE = "{instance_dir}/session_id.{launch_id}"

[agent_integrations.launch.yolo]
kind = "flag"
flag = "--auto-approve"

[agent_integrations.launch.managed_argv]
value_options = ["--model", "--settings-source"]
switches = ["--verbose"]
forbidden_subcommands = ["login", "mcp"]
selector_flags = ["--continue"]
hook_disabling = ["--safe-mode"]
hook_disabling_unless = [{ option = "--settings-source", contains = "user" }]

[agent_integrations.launch.fork]
args = "--fork {parent}"

[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"

[agent_integrations.launch.capture]
backend = "extension_sidecar"
host = "pane_scoped"
sandbox = "unsupported"

[agent_integrations.detection]
mode = "native_only"

[agent_integrations.reply_fallback]
allow = [{ kind = "named", value = "Enter" }]
deny = [{ kind = "literal", value = "n" }]
```

The example's `detection` requires `session.integration` in the manifest's capabilities. Every declaration type, `session_id` included, requires a nonblank `command`: the plugin must contribute the tool it captures for, because only the plugin that owns a tool may attribute an id to a session using it.

- `launch.aliases` are unique lowercase agent ids, distinct from the tool. `oneshot_flag` is one shell-safe flag or, from `api_version >= 76`, a bare subcommand such as `run`, and `model_flag` is a single shell-safe flag. `oneshot_flag_takes_prompt = true` says the one-shot flag takes the prompt as its value, so the host runs `<command> -p PROMPT --model MODEL`; without it the prompt comes last. It requires `api_version >= 48` and a `oneshot_flag`. `session_name_flag` is a single shell-safe flag of at most 128 bytes naming the agent's own session at launch, used when `session.name_agent_session` is on. The host injects it only for a directly attested host executable (agents without attested native execution get no flag) and only when the launch's `--help` advertises it. `oneshot_cheap_model` is one shell-safe model alias of at most 128 bytes, not starting with `-`, passed to `model_flag` for cheap one-shot calls such as titles. Both require `api_version >= 52`, and `oneshot_cheap_model` also requires `model_flag` and `oneshot_flag`. A `claude` takeover keeps `--name`, model selection and the `haiku` title default only if it declares `session_name_flag`, `model_flag` and `oneshot_cheap_model`. `instruction_flag` has one `{}` placeholder, as a whole argument or after `=`, and otherwise contains shell-safe words.
+- `launch.resume_command` is the agent's in-session command that reopens a prior conversation, such as `/resume {id}`: one template of at most 128 bytes with exactly one `{id}`, spaces allowed, no other braces and no shell metacharacters. It requires `api_version >= 72`. When a terminal Start reports that a fresh launch replaced the previous conversation association, it can include this hint. The host fills in the id only when it is at most 128 bytes of letters, digits and `._:-`. A `claude` takeover keeps this Start hint only if it declares `resume_command`. Restart outcomes do not include the hint. A failed resume does not start fresh; see [Pinning or resetting a conversation](guides/session-resume.md#pinning-or-resetting-a-conversation).
- `launch.managed_argv` lists the native arguments a managed conversation (one AoE resumes and attests) may carry in its command or extra arguments; any other argument makes the launch unmanaged. It requires `api_version >= 72`. `value_options` take one value, as `--opt value` or `--opt=value`; `switches` take none and refuse `=value`. `forbidden_subcommands` are refused as the final word where the backend rules read a final bare word as the startup prompt (Claude and Codex); elsewhere a bare word is refused, or sent as a turn when the agent declares `launch.startup_turns` or has OMP's capture rules. `selector_flags` pick a native conversation, so AoE injects no resume of its own while one is present. The word after a value option is its value, not a selector. `hook_disabling` flags turn off the agent's user hooks by their presence, and each `hook_disabling_unless` rule turns them off unless the option's comma-separated value lists `contains` (entries trimmed and matched exactly, the last occurrence decides, and a missing value turns hooks off), so AoE does not count on its session-id hook. Each list holds at most 64 distinct entries of at most 64 bytes: options match `--?[A-Za-z0-9][-A-Za-z0-9_]*` with no `=`, subcommands and `contains` are bare words, and no option is both a switch and a value option. A selector flag, and a declared `resume` or `fork` flag, must not be a switch or a value option, so a launch that picks its own conversation is never managed; a hook flag may also appear in the other lists. The host's backend rules still apply: Prime value shapes, Codex `--config` keys, Pi's separate `--thinking` value, Claude's multi-value `--mcp-config`, and `--session-dir` only for Pi, OMP and Prime capture. A `claude` or `omp` takeover keeps the bundled agent's backend rules whatever capture backend it declares, and an entry with `omp` capture follows OMP's. The Prime host Terminal takeover also keeps Prime's native rules. Without `managed_argv`, the declaration inherits the native table for those backends, otherwise the host's generic table (`--model`, `-m`, `--system-prompt`, `--append-system-prompt`, `--agent`, `--session-dir` and a few yolo switches). A declared `managed_argv` replaces `value_options`, `switches` and `forbidden_subcommands`, never the backend rules. Its `selector_flags`, `hook_disabling` and `hook_disabling_unless` add to the native agent's. The declared `resume` and `fork` flags are selectors too, whichever table applies. So are the flags of the bundled fork a takeover keeps: a `claude` takeover without `launch.fork` reads `--resume`, `--fork-session` and `--session-id` as selectors. A declared, inherited or generic switch or value option that is a conversation selector is ignored. This includes Prime's `--resume` and `--fork`, and OMP's `--resume`-style flags `-r`, `--session` and `--restore` for entries with `omp` capture. Approval and update previews list the tables, with selector and hook-disabling flags on their own lines.
- `launch.startup_turns` declares that the agent reads bare positional words as startup turns. It requires `api_version >= 75`. Presence makes positional words turns, even with empty lists; absence means the agent has no startup turns, unless it uses OMP's argv grammar. `value_options` take the next word as their value, even a flag-shaped one; `optional_value_options` take the next word unless it starts with `-` or is empty; `switches` take no value. Each list holds at most 64 distinct options of at most 64 bytes, matching `--?[A-Za-z0-9][-A-Za-z0-9_]*` with no `=`, and no option appears in more than one list. An unknown long option fails open and takes a following non-flag word. An agent whose declaration has this table may strip a delivered startup turn from its stored command or extra arguments on relaunch, owes a replacement when a restart changes its turns, and is admitted bare turns by managed validation while its `forbidden_subcommands` stay refused. Effective `managed_argv` option arities override both an explicit and an inherited startup-turn table, including arities from the inherited or generic managed table when the plugin declares no `managed_argv`: a managed value option is a startup-turn value option and a managed switch is a switch, even when the table lists it differently. A plugin whose option differs from the inherited or generic managed table should declare `managed_argv` as well. A takeover that omits this table keeps the bundled OMP tables when it has OMP's argv grammar (an `omp` takeover, or any entry with `capture.backend = "omp"`), with its effective managed-argv option arities merged in. Approval and update previews list the tables.
- `launch.fork` declares how the agent forks a conversation. It requires `api_version >= 75`. `args` holds the launch arguments: at most 128 bytes of options separated by one space, with exactly one `{parent}` and at most one `{child}`, each right after an option, such as `--resume {parent} --fork-session --session-id {child}`. `launch.fork` requires `launch.capture` with `host = "pane_scoped"`. AoE chooses the id it puts in `{child}`, so `{child}` also requires `capture.preassign = true`, for every tool. It requires `session_id` too, whose worker can report the child missing, except for a `claude` takeover. Without `{child}` the agent creates the child id. None of these options may be a `managed_argv` switch or value option. A declared fork needs a parent that runs on the host: AoE does not copy the conversation out of a sandbox. While `session.capture.exists` reports the parent's last launch as unwritten (`exists = false`), AoE refuses to fork it, unless a nonempty id was set with `aoe session set-session-id` since (clearing it with `""` does not lift the refusal). A `claude`, `omp` or `opencode` takeover that omits `launch.fork` keeps the bundled fork.
- `launch.send_keys_enter_delay_ms` is the pause, in milliseconds, that the host leaves between typing a message into the agent's pane and sending Enter. Some agents read a fast burst as a paste and drop the Enter, which leaves the message as an unsent draft that looks like a running session. It requires `api_version >= 22` and is capped at 2000. An agent that declares nothing falls back to the host's built-in pause for its tool.
- `launch.blocked_markers` accepts up to 16 case-insensitive substrings of at most 128 characters each. A match on the visible screen blocks a send even when a ready marker is visible. An agent can still show its input box behind a question, account limit or first-run dialog. The host refuses the initial prompt and its turn fails with `agent_blocked`. A `sessions.message.send` to a terminal session (CLI, MCP and dashboard) fails with the same code. The TUI home screen's send dialog (`m`) checks the agent pane once without waiting. If a marker matches, it explains why the send failed and keeps the draft for you to resend after dismissing the agent's dialog. This check does not apply to paired shells, direct typing in the pane or structured (ACP) sessions. Requires `api_version >= 36`. A blank marker, or one holding a control or Unicode format character, is rejected in either list. Declare the modal captions rather than short fragments: the check reads the visible screen, so text such as `(y/n)`, which a parked session can legitimately show, would refuse every prompt instead of the one blocked state.
- `launch.ready_markers` is an optional list of at most 16 case-insensitive substrings of the agent's pane, each at most 128 characters; any one of them on screen means the input box is up, so the host may type a prompt into a running session. It requires `api_version >= 31` and has the same semantics as a built-in agent's markers. An agent that declares none gets a fixed 5-second startup allowance before its first prompt is typed, because stable output cannot tell an input box from a dialog. A `sessions.message.send` still waits on the host's markerless readiness instead: two captures over 20 bytes that match, which a running agent usually reaches.
- `launch.env` is environment the provider's launch adds on the host and in a sandbox. A nonempty map requires `api_version >= 54`. A host older than API 54 accepts the key from API 40 but does not apply it, so a plugin that relies on it must declare 54. Declaring the table empty requires nothing of a host that knows the field, but a host that predates it rejects `env` as unknown even when empty, so omit the table when targeting one. Values are templates of at most 4096 bytes over a closed set: `{cwd}` (the directory the agent starts in), `{home}` (the home the launch inherits; a `HOME=` assignment in the command line does not change it), `{instance_dir}` (the session's private hook directory), `{instance_id}` and `{launch_id}`. Each name is resolved for that one launch and the whole value quoted as a single `env` assignment, so a path containing a space or a quote cannot split the launch. A name outside the set, or a `{` with no `}`, is rejected when the manifest is validated, so it never reaches a launch. A name in the set whose value the host cannot resolve refuses that launch instead of starting the agent without its environment. Keys follow the same rule as `container_env`: ASCII letters, digits and `_`, not starting with a digit; `HOME`, `PATH`, `SHELL`, `USER`, `LOGNAME` and `PWD` are rejected, as is any name starting with `AOE_`, `LD_` or `DYLD_`. `launch.env` overrides a same-named entry from the user's own environment settings. `container_env` is applied after this key, so in a sandbox it wins a shared name. A `launch.env` key may not be a `config_dir_env_var`, since it would move the directory the host writes hooks, trust and extension files under.

  `{instance_dir}` is `/tmp/aoe-hooks-<effective uid>/<instance id>` on the host, canonicalized as [Report and reply files](#report-and-reply-files) describes. It does not survive the session: AoE deletes its files when the session stops and treats a subdirectory there as stale, so it holds single files such as a sidecar, never a store. In a sandbox it is the same directory bind-mounted at `/tmp/aoe-hooks/<instance id>`. A new container mounts it only for a declaration that reports status, installs hooks or captures an id through `extension_sidecar` with a `pane_scoped` sandbox (plain session-id capture such as `omp` gets no mount). `{instance_dir}` renders only when the running container has that writable mount; a container created before a declaration started mounting it must be recreated, and until then the launch is refused. Keep anything that must outlive a launch under `{home}`, or under a `container_env` path in a sandbox.

  The host applies the entries on host launches, sandbox launches, and resume or restart, which share one launch path. In a sandbox `{home}` is `/root` and `{cwd}` the container workdir. A host launch with no prepared execution mints its own `{launch_id}` and does not export it as `AOE_SESSION_SOURCE`, so a plugin must not use it to name a file the host reads.
- `launch.yolo` is `kind = "flag"` with `flag`, `kind = "always"`, `kind = "env"` with `key` and `value`, or `kind = "either_generation"` (`api_version >= 76`) with `legacy` and `current`, each a `flag`, `always` or `env` declaration, and an optional `legacy_help_flag`. The host picks the arm against the installed binary's `--help`: `legacy` when help lists `legacy_help_flag` (default `--fork`), and `current` for any other nonempty answer. The help command must exit successfully for its output to count; output from a failed command is ignored and leaves the generation unknown. When the generation cannot be established, managed launches that depend on the answer (such as a generation-dependent fork or OpenCode's database-routed launch) are refused rather than guessed; a fresh unbound launch runs without applying the requested YOLO mechanism and reports that it did not apply it. The arms must not nest another `either_generation`. An `always` declaration applies while active without changing the session's saved Yolo preference. `container_env` is applied to sandbox launches. Protected environment names are rejected.
- `launch.resume` is `kind = "flag"` with `flag`, `kind = "flag_pair"` with `existing` and `new_session`, or `kind = "subcommand"` with `command`. Resume and capture require each other. Capture accepts `backend = "extension_sidecar"` (`api_version >= 34`) or the deprecated `backend = "omp"` (kept for the bundled OMP fallback; new declarations use `extension_sidecar` with `store` and `launch.startup_turns`), with `pane_scoped` in at least one of `host` or `sandbox` and `pane_scoped` or `unsupported` in the other. `host` and `sandbox` say where the id is read. `preassign = true` (`api_version >= 62`) says who creates it: for a fresh launch the host mints a UUID and puts it on the command line through `new_session`, then resumes with `existing`. The host mints only where the context in use is `pane_scoped` (`sandbox` in a sandboxed session, else `host`) and it resolves the launch's native execution; for example, the session's command must run the declared executable directly, with no wrapper or shell syntax. Any other launch gets no id and no flag, and live capture applies to it as it does without `preassign`. Capture also needs the command to run the declared executable directly, so a launch through a wrapper or with unquoted shell syntax, such as `--verbose; true` in its extra arguments, gets no id from either path. It requires `resume` to be `flag_pair` and `backend = "extension_sidecar"`; `omp` is rejected because OMP resume needs a transcript path a minted id lacks until OMP writes the conversation. Pane-scoped tracking still follows the live id, for example across `/clear`. The host does not check that the agent wrote the minted conversation: if the session restarts before it did, the `existing` launch can fail unless the plugin worker reports the id missing with `session.capture.exists` (see `session_id` below; a declared launch without a resolved execution is #7611). `extension_sidecar` means the agent-side extension the plugin ships writes the conversation id into the session's hook sidecar, so the host parses no provider format and carries no provider-specific resume code of its own. Every launch sets `AOE_SESSION_SOURCE` to its launch id, and the extension names the file `session_id.<launch id>`, or plain `session_id` when the launch names no source, so an id an earlier launch published is never read as the current one. A declaration whose sandbox capture is `pane_scoped` makes a sandboxed launch bind-mount that same directory and name it in `AOE_INTEGRATION_DIR`; a host-only declaration mounts nothing in the container. The host reads an id of 1 to 256 ASCII bytes drawn from letters, digits, `-`, `_` and `.` that does not start with `-`, and ignores any other value. It opens that file as the host's effective uid, so a sandboxed extension must write it readable by that uid: a rootful runtime writes as `root`, where mode `0644` is what a non-root host needs, since it cannot change the mode of a root-owned file. An id file the host cannot open counts as no id.
- `detection.mode = "native_only"` requires `session.integration`; the integration owns status rather than falling back to pane parsing when a report is missing or invalid. A sandboxed session is the exception: its reports arrive through the bind-mounted hook directory, which a container built before that mount existed, or a provider that has not written yet, leaves empty, so a missing or invalid report keeps pane detection rather than an owned `Unknown`. A pane that has ended is the other exception, and it holds in both modes and inside a sandbox too: the session reads `Error` rather than an owned `Unknown` or a `detection.pane` verdict. Pane rules are rejected with this mode, because it says the report alone decides.
- `detection.mode = "native_or_pane"` (`api_version >= 39`) keeps a report's status when one describes the session. For a plugin-defined agent without a usable report or configured status rules, `detection.pane` applies when there is no hook status or a `running` hook has gone 900 seconds without another write. After the agent returns to a shell, if a `waiting` rule matches only in scrollback, the first rule matching the visible rows decides. If none matches, the host checks the shell for signs that the agent exited. Disabling or removing the plugin restores the host's detector for that tool, if any.

  A built-in agent keeps its own detector unless the session's recorded launch declaration matches the plugin's takeover declaration and command. Configured status rules still decide the result, including `idle` on a miss. Without configured rules, a matching `detection.pane` rule wins, followed by a hook status, then `idle`. The same 900-second limit applies to `running`. Core skips its hook and screen reconciliation but still reads the mode line, the prompt box for MCP readiness and any dialog that blocks input regardless of the declared status. A plugin cannot supply those rule ids. If the visible rows cannot be read, MCP `send` answers `waiting` and the Daemon's initial prompt fails with `agent_blocked`.

  A configured custom command of that name is a different program and never reads through a declaration. Two active plugins claiming one command-bearing tool are an ambiguous claim, so neither one's rules are installed, whether or not the other declares any.
- `detection.pane` holds at most 32 rules, applied in declaration order with the first match winning and no match reading `idle`, against the same ANSI-stripped capture configured status rules read. Each rule names `status` and exactly one of `contains` (a case-insensitive substring, 1 to 256 characters) or `regex` (Rust syntax, 1 to 256 bytes); anything else is rejected at install. It requires `mode = "native_or_pane"`, which in turn needs at least one rule and a `command`, the program those rules read.
- `extension` declares agent-side extension files AoE installs, on the user's request, into the agent's own config directory. It requires `api_version >= 46` and holds `config_dir`, a relative directory under the home directory, an optional `config_dir_env_var` that relocates it, and 1 to 16 `files` of a plugin-relative `source` and a `target` under that directory. Both paths are relative, hold no `.` or `..` segment, and targets appear once each, do not contain another target, and do not differ only by case. It requires the entry's `command` and, like the other declarations, an approved and active plugin. Installation is opt-in and never a side effect of selecting an agent: the Daemon offers the extension once, when a Client first creates a Session for that tool, and the TUI, the web dashboard and `aoe add --interactive` ask it; the answer is recorded per plugin, tool and resolved config directory, and skip writes nothing. Every file AoE writes is recorded with its content hash and the directory it was written in, and an update, a later declaration or an uninstall touches only a file that still matches that hash in that directory; a target another tool wrote, or one AoE cannot read or verify, is left untouched and refuses the install before any file is written. AoE writes under the resolved directory, with symlinks already followed, so the record names the directory it really wrote into; writes and removals below it do not follow links. Uninstalling or removing the plugin removes the extension and keeps a file the user changed. A sandboxed Session is offered the files only when its sandbox mounts the agent's config directory, since that seed is how a host file reaches the container; an agent without that mount is not offered the install.
- `session_id` declares that the plugin worker owns session-id capture for the tool, so the provider's store layout and wire formats stay in the plugin. The one exception is the optional store [`transcript`](#native-conversation-store-api-68), which names where the file sits; capture and the file format stay with the plugin. `session_id` requires `api_version >= 22` and a manifest that declares a `[runtime]` worker. The declared worker reports what it captured with the `session.capture.set` RPC, taking `session_id` (the session to attribute), `agent_session_id` (the provider's id) and an optional `launch_id`, and requiring `session.write`. Only the plugin that owns the session's tool may report; any other caller gets `not_capture_owner`. The host applies the id through `persist_session_with_storage`, the guarded observation path the pollers use, and answers `applied = false` with one of four reasons: `pinned` (the row pins a different conversation for its next launch), `owned_elsewhere` (another session durably owns the id), `stale` (the report does not fit the current launch as described below, the row changed since the host read it, or the id is capture-excluded), or `active` (a start holds the session, as described below, so retry). An entry with both `session_id` and `launch.fork` requires the `session.write` capability in the manifest, and from `api_version >= 75` so does every `claude` entry with `session_id`. An older `claude` takeover without `session.write` cannot report, so AoE reads the transcript itself.

`launch_id` in a `session.capture.set` report is the [`launch_id` of `sessions.list`](#session-listing), which is also the sidecar file suffix. A report naming any other launch answers `stale`. An agent that declares `launch.fork` must send `launch_id`: a report without it answers `stale` while a fork is pending and once a launch recorded an id. An `omp` takeover that declares no `launch.fork` keeps the bundled fork and needs `launch_id` only while a fork is pending. A report that names a launch, and any report while a fork is pending or its parent is still kept, answers `active` while a start holds the session, so retry it. Any other report without `launch_id` is not tied to a launch: one that arrives late for an earlier launch is applied to whatever the row holds at that moment, subject to the reasons above. A worker should send `launch_id`, report only the id that launch produced, and stop reporting once it is gone. A report that names the active launch this plugin's capture ran binds a new conversation, or a reserved one that was not yet known, to that launch's execution, so it can be forked. Only `session.capture.exists` confirms that the conversation was written. While a fork is pending, only a report that can be bound is taken; others answer `stale`. Other reports store the id unbound: peer ownership and capture excludes are then judged over the whole id namespace rather than a single conversation's store. Polling, with its launch-scoped generations, is what will close both gaps. `method` and `timeout_ms` are reserved for host-driven polling and are validated but not yet called by this host version: hosts do not poll the worker or enforce `timeout_ms`, so a plugin must not rely on them yet. When they are implemented, `method` will be the per-poll worker RPC that returns `session_id` with the generation it was captured for, and `timeout_ms` a per-call bound defaulting to 5000 and valid from 250 to 30000. Method names are dotted identifiers like `omp.session_id`. `launch_method` is reserved: accepted and validated, never called by a launch. Launch detail is `launch.env` above, because a wrapper RPC would need a worker call inside a synchronous launch that a TUI launch cannot make. See [ADR 0008](https://github.com/agent-of-empires/agent-of-empires/blob/main/docs/adr/0008-agent-integrations-are-plugins.md).
- `session.capture.exists` (`api_version >= 75`, `session.write`, the same owner rule as `session.capture.set`) answers for an id the host minted under `launch.capture.preassign`, because only the plugin knows the provider's store. Params: `session_id` (the AoE row), `agent_session_id`, `exists`, and `launch_id`, required. The host never calls the worker on the launch path, so the worker reports on its own. `exists = true` promotes the row's reserved conversation to a known one, which clears the binding check for a fork and resumes it as a known one (a declared agent also needs `launch.fork`), and drops any absence report; both values need the tool to declare `launch.capture.preassign`, the row to hold that id under a binding of an execution, and the last launch to have run under this plugin's capture, else `reason = "unbound"`. For an asserted or imported binding, presence is an idempotent `applied = true`. A row that no longer holds the id, or whose last launch is not `launch_id`, answers `stale`, so a late report from an earlier launch changes nothing. Both values are refused with `active` while a start is in progress, including one that holds the instance lifecycle lock before it reserves. `exists = false` also applies only while the row is `Stopped`, or `Error`, and the session's agent pane may not be live or unreadable (otherwise `active`); a paired terminal or tool pane does not count. It also applies only for an id that no `exists = true` report confirmed and that the launch named in `launch_id` started fresh rather than resumed; any other absence answers `stale`. A row with an explicit resume pin that passes these checks answers `pinned`. The next launch starts the id fresh through `new_session` instead of resuming it only if the current declaration still enables preassignment and its resolved execution context (agent, filesystems, working directory, configuration and stores) still matches the one the reported launch ran in; otherwise it does not use the report to start fresh. A Claude or plugin-captured fork child reported absent forks from its parent again instead of starting fresh, and is refused if the context no longer matches the parent's. The host consumes the report when it durably publishes the next launch. `active` also comes back while the status poller has not yet persisted `Stopped` or `Error`, so retry after the stop is recorded. A refusal answers `applied = false` with `active`, `pinned`, `unbound` or `stale`.
+
+  If a restart resumes the id before the worker reports absence, the later report is `stale`. This includes a restart that resumes a still-running session, because the worker has no reporting window. Switching the session's tool away and back drops an accepted absence report. Without an applicable report, the host may attempt to resume an unwritten id unless [AoE checks it itself](#native-conversation-store-api-68). If the resume probe fails, AoE preserves the id and binding and records the failure. With automatic resume enabled, subsequent `Default` starts and restarts refuse the failed target with `managed_resume_refused` (`previous_probe_failed`). They do not start fresh or re-fork. See [Pinning or resetting a conversation](guides/session-resume.md#pinning-or-resetting-a-conversation) for explicit retry and fresh-start choices.
+
+  The launch id is `launch_id` in [`sessions.list`](#session-listing), also after the session stopped. It is also the suffix the agent extension gives its sidecar files (`session_id.<launch id>`, from `launch.env` `{launch_id}`), which AoE deletes on stop. The worker is the authority on existence: it must report absence only after it has watched the launch that minted the id end without writing it. If the id exists by the time the fresh launch runs, what `new_session` does with it is provider-defined; the host does not check.
- `reply_fallback` contains nonempty `allow` and `deny` arrays, and an optional nonempty `allow_always` array, of literal or named keys. Named keys are `Enter`, `Tab`, `Escape`, `Space`, `Backspace`, `Up`, `Down`, `Left`, `Right`, `Home`, `End`, `PageUp`, `PageDown`, and `F1` through `F12`. Fallback is allowed only with `replies = false` and does not automatically approve a prompt.

For reply-enabled integrations, the provider report's `reply_keys` must contain at most eight distinct function-key names from `F1` through `F12`; the host rejects a report with more than eight keys or any duplicate. AoE sends those keys only after the user submits a response. A status-only report may omit `reply_keys` or send an empty array. Prompts are ignored unless the integration enables replies and the report supplies wake keys. Missing or invalid reports for reply-enabled integrations never fall back to terminal approval keystrokes.

### Agent profile (API 35)

`[agent_integrations.profile]` declares how the web dashboard and TUI render the agent's structured view, with the field names of the host's built-in agent profile. It requires `api_version >= 35` and the entry's `command`. Every field is optional.

- Execution (API 57, needs `acp` in the same entry): `clear_aliases` and `compact_aliases`, `clear_requires_driven_reset`, `yolo_mode_id`, `legacy_mode_fallback`. See [Execution fields](#execution-fields-api-57).
- Capabilities: `supports_exit_plan_mode`, `supports_wakeup_tools`, `emits_heartbeat_keepalives`, `supports_subagents`, `todos`, `skills`, `mobile_monitor_only`.
- Names: `parent_meta_namespaces`, `subagent_tool_names`, `mcp_prefixes`.
- Tool cards: `card_aliases` with `execute`, `read`, `edit`, `delete`, `search`, `fetch`, `think`; `special_titles` with `skill_names`, `workflow_names`. `special_titles.schedule_names` and `harness_names` are deprecated: a manifest may still declare them at any `api_version`, and the host ignores them. Header cards come from `tool_presentations`.
- `tool_presentations` (API 74): a table keyed by exact tool title, each `{ icon, label, primary_templates, primary_args, fallback_primary, chips, chip_templates, omit_args, role }`, the card header a call of that tool gets when its `_meta.aoe` carries no `tool_presentation`. `icon` is a lucide kebab-case name of at most 32 bytes, `label` 1 to 64 characters, `chips` at most 6 of 1 to 32 characters, `role` is `todo_list` or `workflow` (`workflow` applies only to a call of kind `other`; `todo_list` applies to any kind but needs a `todos` array in the input). The primary text (cut to 256 characters) is the first of `primary_templates` whose placeholders all resolve, else the first of `primary_args` holding a string, else `fallback_primary`. A template is text with placeholders: `{arg}` takes a nonempty string argument, `{arg:duration}` a number of seconds and `{arg:duration_ms}` a number of milliseconds, both written like `5m` or `3m 14s`. `chip_templates` take the same placeholders plus `{arg:flag}`, which writes the argument name when the argument is `true`; each chip whose placeholders all resolve follows `chips` (cut to 32 characters, at most 6 chips in all). `omit_args` names input arguments the card leaves out of its input block. Bounds: `primary_templates` at most 2 of at most 96 bytes, `primary_args` at most 4 names of at most 64 bytes, `fallback_primary` at most 48 bytes, `chip_templates` at most 3 of at most 48 bytes, `omit_args` at most 2 names of at most 48 bytes. Templates, `fallback_primary` and `omit_args` may not contain `"` or `\`, and each template needs at least one placeholder (`{arg:flag}` only in `chip_templates`). At most 32 titles of at most 64 bytes. It needs `acp` in the same entry, applies to ACP sessions this plugin's agent launches (a pane transcript has no structured input, so its tool cards stay generic), whatever the plugin's trust, and replaces the built-in table for that agent; the daemon puts the header on `ToolCall.tool_presentation`. Clients draw a header only for a call of kind `other`. A header cannot express text computed from the call's start time, such as a wakeup's "wakes at HH:MM".
- `memory_path_regex`: a path regex that marks memory file operations. It must be printable ASCII (match a non-ASCII path segment with `[^/]*`; a browser reads `.` as one UTF-16 unit, so it misses emoji), compile with the Rust `regex` crate and, because browsers run it, must not repeat a group (with `*`, `+`, `?` or `{n,m}`) that contains a quantifier or an alternation, and must not use any `(?` group other than `(?:` (so no inline flags and no named groups in any spelling), or the `\A`, `\z` and `\Z` anchors, or the Rust-only escapes `\p`, `\P`, `\U`, `\a`, `\<`, `\>`, `\x{...}`, `\u{...}` and `\b{...}`, or the Unicode-aware `\d`, `\D`, `\s`, `\S`, `\w`, `\W`, `\b` and `\B` (a browser matches ASCII only or a narrower set; write `[0-9]`, `[ \t]` or `[A-Za-z0-9_]`), or inside a bracket class a nested `[` (POSIX classes), the set operators `&&`, `--` and `~~`, or a `]` right after the opening `[` or `[^` (write `\]`), which a browser reads as something else. It may hold at most two quantifiers (`*`, `+`, `?`, `{n}`, `{n,}` or `{n,m}`; a lazy `?` and `(?:` do not count), because sequential overlapping ones backtrack polynomially in a browser. Do not stack a second quantifier on one atom (`a+*`, `a{2}+`); a lazy `?` suffix is fine.

The dashboard runs `memory_path_regex` only over a path of at most 1024 characters; a longer path is not matched. A built-in agent's regex has no such limit.

- `mcp_title_separator` (API 49): the text between the server and the tool in the title the agent gives an MCP call, such as `": "` for Claude's `aoe: send`. A Client reads a call of kind `other` whose whole title is a valid MCP server name, the separator and an MCP tool name (letters, digits, `_`, `-` and `.`) as that server's tool, so it gets the MCP tool card. Unset, titles are not parsed and only `mcp_prefixes` names match. It is 1 to 4 printable characters, not all whitespace, with no letter, digit, `_`, `-` or `.`, so it can never split inside a name.
- Help (API 74): `use_agent_wording`, `sign_in`, `startup_error_hints`. See [Help fields](#help-fields-api-74).
- `startup_banner` (API 75): `{ gate, lines }`, the agent's startup banner, which auto-naming drops from a terminal capture before asking for a title. The leading lines that match any of `lines` are dropped; with the optional `gate`, only when the capture also matches it. `lines` holds 1 to 32 patterns, and each pattern is a nonempty, printable Rust `regex` of at most 256 bytes, matched ignoring case. `lines` as a set and `gate` must each compile within 1 MiB. The capture is kept whole when dropping would leave fewer than 12 letters. The TUI's and the dashboard's approval previews list the patterns. A session whose own agent has no banner uses that of the agent its `agent_detect_as` names, unless its own agent has `status_rules` in the user's config, which take precedence over `agent_detect_as`.
- `free_text_options` (API 38): `{ selected, labels }`, the options that ask for typed text, sent to Clients on the agent profile so they can recognise one on screen. `selected` is the marker drawn before the highlighted option (1 to 4 printable characters, no whitespace); `labels` holds 1 to 8 unique, nonempty, printable strings of at most 128 bytes, with no leading or trailing whitespace, taken literally rather than as patterns. A Client matches an option by its text as drawn: it joins a wrapped option's rows, drops the `selected` marker or the indent, a leading `<digits>.` number with the spaces after it, and trailing spaces, and the option is a free-text one when that text starts with a label, compared exactly, case included. It takes the lowest highlighted option on screen and reads it within its option list, the rows between blank rows: rows bordered at both ends in the same columns are read without those borders when two or more line up or one meets a frame edge across them; a marked row that starts where another marked row in the list has its option number isn't a highlight, so a `2.` marker isn't taken for option `2.`; and a row indented to an option's text column continues that option, even when it starts with the marker's characters or a number; that column counts the marker in terminal cells and whitespace one column a character, so a row lines up with it only when indented with ASCII spaces. A label never matches later in an option, so `Type something` doesn't match `Skip, or Type something later`, and the number is never part of a label, since it shifts with the option count. A start match is what lets a label match an option the agent draws with a suffix, such as `No, and tell Claude what to do differently (esc)`.

A custom agent the user configures with the same name as a plugin's tool shadows that tool, so the plugin's profile does not apply to it.

The declaration sets the client profile's presentation fields. One it omits takes the neutral default, not a value from the host's profile for that agent: lists are empty, flags are off, and an omitted or empty `mcp_prefixes` is `["mcp__"]`. A plugin that replaces a bundled fallback such as Claude therefore restates every presentation field it needs. `startup_banner` is the exception: a profile without it keeps the host's banner for that agent. Separately, the execution fields come from the profile the daemon executes the session with, described below.

The presentation fields only change the payload the web dashboard and TUI receive (`startup_banner` is not in it), and a profile never makes an agent reviewed.

Lists hold at most 32 unique, nonempty, printable strings of at most 128 bytes; `memory_path_regex` is at most 256 bytes. The agent key, native config agent, MCP handling, silent-orphan grace floor and background job reporting are daemon-only and not declarable.

#### Help fields (API 74)

The web dashboard shows these when the agent hits a usage limit, needs a login or fails to start. Core's own profile for an agent carries the same data, so an agent without a plugin keeps it.

- `use_agent_wording`: when a usage limit has no reset time, the banner quotes the agent's own status text. Omitted means on; Claude's profile turns it off.
- `sign_in = { command, api_key_env, sandbox_command }`: the command a user runs in a terminal where the agent runs, such as `claude auth login`, and the environment variable of the API key alternative, such as `ANTHROPIC_API_KEY`. `sandbox_command` replaces `command` in a sandboxed session, for an agent whose browser sign-in calls back to localhost. Commands are 1 to 256 printable bytes; `api_key_env` is an environment variable name. The approval preview lists the commands.
- `startup_error_hints = [{ match, title, body, docs_url }]`: at most 8 hints. A startup error whose message contains `match`, ignoring case, shows the hint's `title` and plain-text `body`, with a link to `docs_url` when set. `match` is 4 to 128 printable bytes (trimmed, so spaces do not count), `title` 1 to 128, `body` 1 to 1024, and `docs_url` an `https://` URL of at most 256 bytes.

#### Execution fields (API 57)

The daemon executes a session's prompts with these fields, and the client profile carries the same values:

- `clear_aliases`, `compact_aliases`: at most 8 unique slash commands each, such as `/reset`: `/` then ASCII letters, digits, `-` or `_`, at most 32 bytes. The two lists must not share an alias, and this also holds after an omitted list takes the host's value: when a declared alias is the host's command of the other kind, such as `clear_aliases = ["/compact"]` on Claude, the host ignores every execution field of that declaration and keeps its own, and logs a warning when the plugin is featured or compiled in. A clear or compact command runs as its own turn and bounds queue batching.
- `clear_requires_driven_reset`: a clear alias opens a fresh ACP session instead of reaching the agent as a prompt. A declared alias in a message a plugin sends with `sessions.message.send` never does: it reaches the agent as text. The host's own reset commands, such as Claude's `/clear`, still reset.
- `yolo_mode_id`: the ACP mode id that bypasses permission prompts, one printable token of at most 64 bytes. A YOLO session starts and resets in it, unless the user has picked a mode in that session: the picked mode is stored with the session and applied on later starts and resets instead. Approval classification always treats it as `unattended`, as it does the host's own YOLO mode id for that agent.
- `legacy_mode_fallback`: Clients may offer Claude's mode taxonomy when the agent advertises no modes.

They apply only while the session runs the ACP agent of the same entry's `acp` table, and only when that plugin is featured or compiled in. The host resolves them when the session's worker starts and passes them to the worker, which records them before its agent starts and keeps them across a daemon restart until the worker stops, so installing, disabling or demoting the plugin changes a running session only after its worker restarts. A worker started by an older host, which recorded none, runs the host's own fields after a reattach. A worker that starts on the neutral boot, without the plugin's proxy, runs the host's own fields too. For any other plugin, including a development install in a reserved namespace, the host ignores them and uses its own profile for the agent id. An omitted field, or an empty alias list, keeps the host's value, so a takeover of Claude that declares only `yolo_mode_id` keeps `/clear` and `/compact`. A reset alias the user configures for a custom agent (`session.agent_clear_alias`) is not affected, because such an agent runs the user's own command. It applies only to an agent launched through its own valid `agent_acp_cmd`, not to one that inherits a built-in adapter through `agent_detect_as`, and it is read when each slash command arrives, so a change reaches a running session whose worker that command launched. A worker a plugin's agent launched keeps its fields until it restarts, even if the user configures a command of the same name meanwhile.

### Display name and icon (API 33)

`display_name` and `icon` on an `[[agent_integrations]]` entry require `api_version >= 33`. `display_name` names the agent in the TUI new-session tool cycler, the no-agents hint, web push titles, the web dashboard's agent names and `/api/agents`; the web new-session picker and the TUI default-tool setting do not use it. `icon` is only reported by `/api/agents`; no TUI or web surface renders it yet. `display_name` is 1 to 40 printable characters without surrounding whitespace and defaults to `tool`. `icon` is a lucide kebab-case icon name. A plugin that takes over a bundled fallback shows "Replaces bundled <name> support" in its approval and update previews.

### ACP agent contribution (API 37)

An `[[agent_integrations]]` entry may carry an `acp` table that supplies the agent's ACP adapter, launched behind a plugin proxy (see [ACP proxies](#acp-proxies)). It requires `api_version >= 37` and the `acp.agent.provide` capability. The host resolves the table into its ACP agent registry; the plugin supplies data and the proxy executable.

```toml
[agent_integrations.acp]
id = "example-acp"
aliases = ["example"]
display_name = "Example"
failure_policy = "neutral_boot"

[agent_integrations.acp.proxy]
command = "bin/example-proxy"
protocol_version = 2
primitive_schema_version = 5

[agent_integrations.acp.adapter]
upstream_package = "@example/example-acp"
upstream_pin = "2.1.0"
package_dir = "adapter"

[agent_integrations.acp.adapter.agent_cli]
binary = "example"
env = "EXAMPLE_CLI_PATH"
display_name = "Example CLI"

[agent_integrations.acp.adapter.binary]
digests = "sha256_asset"
assets = { "aarch64-apple-darwin" = "example-acp-darwin-arm64" }

[agent_integrations.acp.env]
allowlist = ["EXAMPLE_API_KEY", "EXAMPLE_HOME"]
host_only = ["EXAMPLE_HOME"]
defaults = { EXAMPLE_REGION = "eu" }

[agent_integrations.acp.compat]
expected_agent_name = "@example/example-acp"
min_version = "2.0.0"
capability_min_versions = { steering = "2.1.0" }

[agent_integrations.acp.profile]
initial_mode = "default"

[[agent_integrations.acp.profile.modes]]
id = "default"
approval_class = "interactive"
```

- `id` is 1 to 64 lowercase letters, digits, `-` or `_`. `aliases` hold at most 64 further ids, unique and distinct from `id`. `display_name` is 1 to 40 printable characters without surrounding whitespace. The agent is spawned for structured sessions of the entry's `tool`.
- `proxy.command` is a plugin-relative path without `..`; the host resolves it with symlinks followed and refuses one that leaves the install directory. `protocol_version` must be `2` and `primitive_schema_version` must be `5`, what the host speaks, or `3` or `4`, which it still accepts. The proxy's hello also lists the primitives it handles; see the [primitive contract](development/internals/acp-primitive-contract.md#hello).
- `adapter` is optional. `upstream_package` is a package name (`name` or `@scope/name`). The host installs `upstream_package@upstream_pin` (an exact semver version, not a range) from the `package.json` and `package-lock.json` in `package_dir` (a plugin-relative path), with `npm ci --ignore-scripts`, and launches the package's unscoped binary name behind the proxy. It refuses a lock that does not match the pin, and a change to either file needs re-approval of the plugin before aoe installs it. Without `adapter`, a plugin that takes over a bundled agent keeps that agent's adapter; any other plugin launches a command named like the tool.
- `adapter.agent_cli` requires `api_version >= 75`: the user-installed CLI the adapter drives. `binary` is a bare command name the host looks up on the session's `PATH`; `env` is the variable that carries the resolved path to the adapter and is refused when it is one the host denies (see `env` below); `display_name` is optional, names the CLI when it is missing, and defaults to the declaration's `display_name`. A session start fails with a message naming the CLI when it is not found. Declaring `agent_cli` installs the adapter with `npm ci --omit=optional`, so platform-native optional dependencies are not installed.
- `transcript_shared_with_cli` (optional) requires `api_version >= 75`: the ACP adapter's session id is the id the agent's own CLI resumes, so a view switch keeps the conversation. It takes effect only for an agent whose `store` declares `transcript`. When a takeover omits it, the bundled agent's answer applies; otherwise it defaults to `false`. Among bundled agents, only Claude has it, built into the host and not declared in its manifest.

- `structured_fork` requires `api_version >= 75`: whether the adapter supports `session/fork`, which offers **Fork session** in Structured view unless the user's `agent_acp_cmd` replaces the adapter. Omit it on a takeover to keep the bundled agent's answer. A sandboxed session forks only through the bundled adapter of an agent whose bundled [store](#native-conversation-store-api-68) names a `transcript`, which a takeover keeps by declaring no `adapter` or `adapter_args`; a plugin-declared `transcript` does not add one. An agent the plugin adds forks only on the host. A user's own `agent_acp_cmd` with `agent_execution_as` and `agent_config_dir` forks in a sandbox as the agent it executes as, provided the session's tool executes as that agent too: the sandbox is set up from the tool name.
- `adapter_args` requires `api_version >= 42`: at most 32 nonempty, printable arguments of at most 4096 bytes each, which the adapter command starts with on the host and in a sandbox. The host passes them verbatim, with no shell and no placeholders, in place of the chosen command's own arguments; an empty or omitted list keeps those arguments. So a plugin without `adapter` can start its tool's ACP server: `adapter_args = ["agent", "stdio"]` on tool `grok` runs `grok agent stdio`.
- `provider_switch_model` requires `api_version >= 76`: the id of a model the adapter always lists and resolves to the default of the provider it runs on, up to 4096 printable bytes. A [provider switch](#provider-routing-api-76) stores it as the session's model. Without one the switch clears the session's model, and the adapter's own default or a model pin decides the next one. A takeover without `adapter` inherits the bundled adapter's value, which is `default` for Claude; one with its own `adapter` gets only what it declares. A user's `agent_acp_cmd` has none.
- `adapter.binary` is accepted metadata the host does not act on yet. This is separate from the npm install above: installing a release binary is tracked in #7592. `assets` is a nonempty map from a Rust target triple, such as `aarch64-apple-darwin`, to a release asset name; neither contains whitespace, `/` or `\`. `digests` is `sha256_asset` (a `<asset>.sha256` file in the same release) or `release_api` (the digest the release API reports).
- `env.allowlist` holds at most 64 exact variable names the host forwards to the adapter. `env.host_only` must be a subset of the allowlist and names variables kept out of sandboxed containers. `env.defaults` (at most 64) sets a value that applies to every launch of the adapter unless a higher layer sets the same variable. On the host, the layers over a default are the host variables core inherits (a graphical login's desktop and session variables, every variable its policy permits when `session.inherit_host_environment` is on, and `XDG_CONFIG_HOME` and `SSH_AUTH_SOCK`), then the host value of a variable in `allowlist`, then the session's provider environment. Any other host variable is not forwarded and does not displace the default. In a sandboxed container the order is the session's provider environment, then the allowlisted host value, then the default. The manifest refuses a name the host denies: `AOE_*`, `PATH`, `HOME`, `USER`, `LANG`, `LC_ALL`, `TERM`, `LD_*`, `DYLD_*`, `NODE_OPTIONS`, `BASH_ENV`, `ENV`, `PYTHONPATH`, `PYTHONSTARTUP`, `GIT_SSH_COMMAND`, `SHELL` and `TMPDIR`. The host also drops names its provider-environment policy denies at resolution. A reserved-namespace takeover that omits `env` keeps the bundled adapter's allowlist; your approval covers that inherited env, and AoE asks for approval again when it changes.
- `compat` holds `expected_agent_name` (the `agentInfo.name` the adapter must report), `min_version` (the lowest accepted semver version), and `capability_min_versions`, a map from a capability name to the lowest version that offers it. `steering` is the only accepted key: it floors the adapter's `_session/steering` support, and any other key is refused. An adapter outside the compat is an invalid hello. Without a `compat` table, the host's built-in checks for the adapter command still apply, and a table replaces them.
- `profile.modes` lists adapter mode ids, each unique, with an `approval_class` of `interactive`, `guarded` or `unattended`. `yolo`, `bypassPermissions`, `acceptEdits` and `agent-full-access` stay unattended even when declared `interactive` or `guarded`; any other mode follows its declared class. A request that omits the mode is classified as the riskiest class the plugin declares, after those floors, because the adapter then starts in a mode of its own choosing. A plugin on an agent the host has not reviewed that declares only interactive modes is still treated as unattended on omission, so such an agent needs an explicit `mode_id` or a declared `initial_mode` to run interactively.
- `profile.initial_mode` (API 60) names a declared mode id. When a plugin's `session.create` omits `mode_id`, the session is created in it, so it is applied at start and on reset and re-asserted before each plugin turn; a turn fails unless the adapter confirms it. Sessions created from the TUI or web are unaffected. An omitted `mode_id` is classified as that mode's class, after the same floors, instead of the riskiest declared class.
- `failure_policy` is `neutral_boot` (start the session on the neutral bundled boot) or `refuse` (fail the session) for when the proxy or adapter cannot start or fails its hello. It applies to failures during startup only; when the host cannot find the adapter before the session is created and no preparation hook applies, the session is refused regardless of this setting. A takeover with `refuse` whose approval is void because a file it runs changed also refuses its sessions until it is approved again, instead of leaving them to the bundled agent.

A plugin that claims the same id, alias or tool as another plugin loses both, and a built-in id or alias always wins. The exception is a takeover: an `acp` table on a bundled fallback tool, such as `claude`, replaces that tool's built-in ACP agents, and only a plugin in the reserved `aoe.*` or `agent-of-empires.*` namespace may do it. A takeover's `acp.id` must equal the tool name, because sessions, profiles and pins key on the built-in id; any other id is ignored with a warning. For any other built-in tool name the table is ignored with a warning.

The install and update previews list the id, aliases, proxy, adapter and pin, adapter arguments, provider switch model, forwarded and default env (host-only marked; a takeover that declares no `env` shows the bundled adapter's, which it keeps), compat, modes and failure policy. A change to the `acp` table needs re-approval, as any other agent declaration does. A session start or respawn runs the whole declaration in force when it starts, its env and profile included: one that changes while a session starts prepares that start again once, and a change during an adapter setup, its install included, moves that setup to it once before anything starts; a further change fails the start.

### Hooks and folder trust (API 28)

`[agent_integrations.hooks]` and `[agent_integrations.trust]` let a declared agent get the agent hooks and pre-trusted folders a built-in agent has. Both require `api_version >= 28` and a nonblank `command`; a manifest below 28 that declares either is rejected. The host runs its own installer and writer, so the plugin supplies data, never code. The approval prompt shows the declared paths as `~/...` or `$VAR/...` templates, without resolving a session `agent_config_dir`. `aoe hooks status` lists the resolved hooks files, and the resolved trust files that are written only when `session.pre_trust_agent_folders` is on.

```toml
[agent_integrations.launch.container_env]
EXAMPLE_CONFIG_DIR = "/opt/example"

[agent_integrations.hooks]
settings_rel_path = ".example/settings.json"
config_dir_env_var = "EXAMPLE_CONFIG_DIR"
format = "json_settings"

[[agent_integrations.hooks.events]]
event = "PreToolUse"
status = "running"
waiting_tools = ["AskUserQuestion"]

[[agent_integrations.hooks.events]]
event = "Notification"
matcher = "permission_prompt"
status = "waiting"

[agent_integrations.trust]
file = ".example.json"
location = "config_dir_or_home"
config_dir_env_var = "EXAMPLE_CONFIG_DIR"
pointer = "/projects/{path}/hasTrustDialogAccepted"
value = true
sandbox = "yolo_only"
```

- `hooks.settings_rel_path` is a `.json` file inside a directory, relative to the home directory. When `config_dir_env_var` is set, the file's name is placed in that directory instead. Paths hold only plain components: no absolute paths, `.`, `..`, `:`, `,` or `\`, and at most 256 bytes. The host refuses to write a file that is another agent's settings file.
- `config_dir_env_var` (hooks and trust) is an ordinary launch variable name: not `HOME`, `PATH`, `AOE_*`, `LD_*`, `DYLD_*` or `XDG_*`, and not credential-shaped (containing `TOKEN`, `SECRET`, `KEY`, `PASSWORD`, `CREDENTIAL` or `AUTH`). It must also be a `launch.container_env` key. That value is the directory the sandbox mounts read-write, so it must be absolute and normalized, with no `..`, `:` or `,`, at most 256 bytes, and not `/`, `/root`, `/workspace*`, `/aoe*`, `/proc*`, `/sys*`, `/dev*` or `/tmp/aoe-hooks*`. The host checks it again at launch, and a directory that overlaps a mount it already binds is skipped with a warning rather than failing the sandbox.
- `hooks.format` is `json_settings`, the `hooks.<event>[].hooks[].command` layout, or `json_named_groups` (API 58). `events` holds 1 to 32 entries; each `event` is one of `SessionStart`, `PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `Stop`, `StopFailure`, `Notification`, `ElicitationResult`, `PermissionRequest`, `BeforeTool`, `BeforeAgent`, `AfterAgent`, `PreInvocation` or `PostInvocation` (the last two API 58). An event may repeat only with different `matcher` values. `status` is `running`, `waiting`, `idle` or `error`; `identity_field` is `session_id`, `conversation_id_or_session_id` or `root_conversation_id` (API 58, reads only `rootConversationId`, so a subagent's hook names its top-level conversation); `waiting_tools` lists tools that block on the user. Each event needs a `status` or an `identity_field`. A declaration with a `status = "running"` event counts as status detection, so Clients show its terminal sessions' Idle and Unknown as they are, unless the profile turns `agent_hooks` off or launches its own command under the tool's name. Declare it on the event that starts a turn (`UserPromptSubmit`, `BeforeAgent` or `PreInvocation`), so a turn with no tool calls is reported too. Without a `running` event, `detection.pane` rules, `session.integration` or configured status rules, Clients show a live Idle or Unknown session as Running, because nothing reports when a turn starts. With any `identity_field`, the `command` must name a bare executable matching `[A-Za-z0-9._-]+`.
- `trust.file` is one `.json` file name, without `:`, `,` or `\`. The host refuses to write the default trust file of another built-in agent (`~/.claude.json`, Codex's `config.toml`, Gemini's `trustedFolders.json`), or another built-in agent's hooks settings file. `location = "config_dir_or_home"` resolves to the session's `agent_config_dir`, else the `config_dir_env_var` directory, else the home directory. `location = "home"` (API 59) is the home directory alone: `file` may then be a relative path through folders, such as `.gemini/antigravity-cli/settings.json`, and `config_dir_env_var` is refused. `pointer` is absolute, has exactly one `{path}` segment, and at most 8 segments. `{path}` receives the project path as a single object key, with no escaping. The value is written at the last segment. `value` is a boolean or a string.
- A `pointer` ending in `/-` with no `{path}` segment (API 59), such as `/trustedWorkspaces/-`, appends the project path to that list, and needs `value = "{path}"`. Nothing is written when the path is already there; a missing list is created.
- `json_named_groups` writes AoE's hooks as a top-level `aoe` group of `<event>` lists, for agents such as Antigravity. An event with a `matcher` holds `{ "matcher", "hooks": [...] }` entries, one without holds the commands directly. Every command prints `{}` first, so an agent that parses hook stdout as JSON gets an empty object and no decision. An install replaces AoE's own commands in `aoe` and keeps the rest: the user's entries there, also a user's matcher entry that held one of AoE's commands, `aoe.enabled` and the other groups. Uninstall removes AoE's commands, and the group once only `enabled` is left. `waiting_tools` is refused with this format, because the tool gate matches a `tool_name` field.
- The hooks writer is strict too: a settings file that is not a JSON object is an error and is left untouched, never replaced. So is an event AoE writes to whose value is not an array. Built-in agents that use this writer refuse that event too, but still reset a file that is not valid JSON and replace a `hooks` value that is not an object.
- The trust writer is strict. It creates missing objects but fails, without writing, when the file is not valid JSON, a segment on the pointer exists and is not an object, or the list to append to is not an array. The host chooses whether to follow symlinks; a plugin cannot.
- `trust.file` and `hooks.settings_rel_path` must not be the same path, or one below the other, in the sandbox or, with `location = "home"`, under the home directory: a path cannot be both a file and a directory, and a trust mount over the hooks file would hide it. Other files in the hooks directory are fine.
- `trust.sandbox` is `always` or `yolo_only`; `yolo_only` writes the record only for a sandbox launched in Yolo mode. In a sandbox the host stages a per-session copy of the declared hooks file and trust file, so a declared agent needs no config mount of its own. A directory named by a `launch.container_env` entry for `config_dir_env_var` is where the container sees them, else the home directory. The staged files hold the AoE hooks and the trust record only; the host files are not copied. A sandbox write never follows a symlink. The staged directory lives as long as the session, so the agent's own files in it persist across relaunches. The staged trust file is reset when the declaration changes, so an entry written by an earlier declaration does not outlive it. The trust file is bind-mounted as one file, so an agent that replaces it by rename inside the container fails with `EBUSY`. On the host the trust record is written only when `session.pre_trust_agent_folders` is on, as for built-in agents.
- Uninstalling AoE removes the hooks from the declared settings file, including one relocated by `session.agent_config_dir`, while the plugin is active. Hooks left behind by a plugin that was removed or disabled before the uninstall stay in place. Trust entries stay, as built-in ones do. Host trust entries written by an earlier declaration are not retired when the declaration changes.

### Companion extension (API 46)

`[agent_integrations.extension]` declares files an agent-side extension ships. The Daemon offers them the first time a Session uses that agent: accepting copies them into the Agent's config directory and records the answer, and a later plugin `version` offers an update when its files or config directory change. It requires `api_version >= 46`, a host that implements the key, and a nonblank `command`.

The Daemon answers the offer at `GET /api/plugins/agent-extensions/offer` (`tool`, `profile`, optional `path`, `sandbox` and `inherited_tool`) and records the answer at `POST /api/plugins/agent-extensions/decision`. An empty `tool` lets the Daemon resolve the agent the Session will launch, as it does for creation. The TUI new-session flow, the web dashboard and `aoe add --interactive` all call these two endpoints, per [ADR 0003](adr/0003-local-transport-uds-service-and-disk-fallback.md) and [ADR 0004](adr/0004-cli-writes-through-the-daemon.md). The offer reads only. The decision re-checks the installed plugin and the offered `targets` it echoes, and refuses a changed offer or a target AoE did not install with `AoE-Error-Code: agent_extension_refused`. Another plugin operation holding the lock answers `AoE-Error-Code: agent_extension_busy`.

```toml
[agent_integrations.extension]
config_dir = ".example/agent"
config_dir_env_var = "EXAMPLE_CONFIG_DIR"

[[agent_integrations.extension.files]]
source = "extension/session-id.js"
target = "extensions/session-id.js"
```

- `config_dir` is the Agent's config directory, relative to the home directory, which is the directory the Session already mounts. It holds only plain components and at most 256 bytes.
- `config_dir_env_var` names the variable that relocates `config_dir` on the host. The name follows the shared variable-name rules; unlike `hooks.config_dir_env_var`, it needs no `launch.container_env` entry, and extension installation adds no sandbox mount.
- `files` holds 1 to 16 entries. `source` is a path in the plugin tree and `target` is a path under the config directory. Both are relative, without `.` or `..` segments, and at most 256 bytes. A `target` may appear only once.
- AoE records every file it writes with its SHA-256 and the directory it wrote into. It replaces or removes a file only while that record still owns the file's contents in that directory. A file the user changed, or one AoE never wrote, stays where it is.
- `config_dir` is resolved with its symlinks followed, and the record keeps the resolved path. Writes and removals below that directory never follow a link.
- An install refuses before it writes anything when a target exists that AoE did not install, or when a target exists that AoE cannot read or verify, such as a symlink or a directory. When such a target exists the offer is not made at all, and neither is an update offer, because the user manages that file.
- Two active plugins declaring an extension for one `tool` make the offer ambiguous, so neither is offered and a warning names both.
- A sandboxed session offers the extension only when its sandbox seeds every offered target, because that seed is how a host file reaches the container. An Agent whose directory the sandbox does not mount, or a target outside the mount's seeded paths, is not offered, per [ADR 0008](adr/0008-agent-integrations-are-plugins.md).
- Each resolved config directory has its own record, because a profile can resolve `config_dir` differently. Declining the first offer is remembered for that directory, so the same install is not offered again there. Declining an update keeps the files AoE installed in that directory and remembers the declined version. A plugin version bump that ships the same files in the same directory needs no new answer.
- Removing the plugin removes the files AoE recorded. The extension runs inside the Agent process and inherits that process's user and sandbox, as [ADR 0008](adr/0008-agent-integrations-are-plugins.md) describes.

### Sandbox config mounts (API 55)

`[[agent_integrations.sandbox_mounts]]` declares the agent config directories a sandbox seeds into its store. It requires `api_version >= 55`, a nonblank `command` and a host implementing it. Rows are honoured only when a reserved-namespace plugin takes over a bundled tool, and each row's `host_dir` and `container_dir` must equal a row of the bundled fallback. Omitting the table, or declaring it empty, inherits the fallback rows; a non-empty array replaces them. Credentials are not declarable: when any row lists a credential or home seed file name (such as `.credentials.json` or `.claude.json`, compared without regard to case) in `copy_files`, `copy_dirs` or `preserve_files`, the whole declaration is ignored and the fallback rows apply. The same holds when any row is not pinned to a fallback row. A path that is absolute, non-ASCII or has a `.` or `..` segment is a manifest error, not a fallback.

```toml
[agent_integrations.launch.container_env]
CLAUDE_CONFIG_DIR = "/root/.claude"

[[agent_integrations.sandbox_mounts]]
host_dir = ".claude"
container_dir = ".claude"
config_dir_env_var = "CLAUDE_CONFIG_DIR"
copy_files = ["settings.json", "CLAUDE.md"]
preserve_files = ["settings.json"]
follow_imports_in = ["CLAUDE.md"]
native_state = ["projects/*/memory.md"]
home_seed_files = [{ name = ".claude.json", seed = "claude_onboarding" }]
```

- `host_dir` is relative to the home directory and `container_dir` to `/root`; the latter is the row's unique key. Every path is relative, has no `.` or `..` segment, and is at most 256 bytes. At most 4 rows, and at most 32 entries per list.
- `config_dir_env_var` is a `launch.container_env` key whose value is `/root/<container_dir>`.
- `copy_files` refresh from the host each launch. `copy_dirs` seed only while individually absent in the store. `preserve_files` is a subset of `copy_files` that is not overwritten once present. `native_state` holds guarded globs relative to the mount, where `*` is the only wildcard. `host_process_markers` and `follow_imports_in` (files whose imports are followed, such as `CLAUDE.md`) are plain names. A `copy_files` entry must not equal or sit under a `copy_dirs` entry. Each `follow_imports_in` file must be in `copy_files` and not in `preserve_files`. Every directory and name in a row is ASCII, so no name can fold onto a credential file on a case-folding filesystem. `retains_native_resume = true` on any row keeps native resume for the agent.
- `home_seed_files` names a host-owned seed, `claude_onboarding` (`.claude.json`) or `github_credential_gitconfig` (`.sandbox-gitconfig`). `name` must be that seed's file name; the plugin never supplies content.
- When the fallback seeds a private credential, a takeover can only narrow its `copy_files`, `copy_dirs`, `follow_imports_in` and `native_state` lists. AoE still seeds and preserves the credential itself.

Current limits of a takeover's rows, which core does not yet apply:

- `retains_native_resume` is ignored. The resume check reads only the bundled fallback's rows.
- The first fill of a new store uses the fallback's copy lists. An explicit array replaces the lists for later refreshes, but cannot leave a fallback file out of a new store's first fill.
- Imports named in `follow_imports_in` are followed from the sandbox store copy, so a file the sandbox wrote survives while the host file is absent, as for the bundled agents.

The install and update consent prompt lists each row a launch applies: its source, its destination and the files copied.

### Native conversation store (API 68)

`[agent_integrations.store]` declares where the agent keeps its conversations, so a resumed conversation runs on the store it was recorded in. It requires `api_version >= 68` and a nonblank `command`. As with `sandbox_mounts`, it is honoured only when a reserved-namespace plugin takes over a bundled tool, and it must equal the bundled fallback's `store`, except that `transcript` may be left out. Otherwise the whole declaration for that tool, launch and `acp` parts alike, is refused (dropped with a warning), including a `store` on a tool that is not a bundled fallback. An agent with `omp` capture is not routed through its store. One with `extension_sidecar` capture is: AoE routes and records the store, but a launch reads it only to find the store that holds a reserved id, and the status poller does not read it to confirm a conversation, so the plugin worker still answers whether one exists with `session.capture.exists`. AoE checks that itself only when the session's last launch did not run under the capture of a plugin that still owns it: on the first launch after a takeover, after a takeover that only launches the agent, or after a switch back from another tool. A conversation that was never written then starts fresh, or forks from its parent again if it is a Claude fork.

```toml
[agent_integrations.store]
config_dir_env = "CLAUDE_CONFIG_DIR"
default_dir = ".claude"
export_default = false
pin_per_conversation = true
transcript = "projects/{cwd}/{id}.jsonl"
```

- `config_dir_env` is the variable that relocates the store. It is a non-credential name and not a `launch.env` key.
- `default_dir` is the store relative to the home directory, with no `.` or `..` segment.
- `export_default` (default `false`) sets `config_dir_env` even for an implicit default store. Leave it off for an agent that reads other files from that directory once the variable is set.
- `pin_per_conversation` (default `true`) must be `true`: a recorded conversation keeps its store when configuration later moves it.
- `transcript` (optional, `api_version >= 75`) is where a conversation's file sits in the store. The one accepted shape is `<dir>/{cwd}/{id}<suffix>`, and the suffix starts with `.`. `{id}` is the conversation id. `{cwd}` is the agent's working directory with every character other than an ASCII letter, a digit or `-` replaced by `-`. The host uses it to copy a conversation on an account swap, a cross-store fork or a Structured view fork in a sandbox, to check a view handoff, and to check `aoe session set-session-id --store`. These work with no plugin worker running. Among bundled agents, only Claude Code declares it.

A host launch takes the store the conversation recorded, else `session.agent_config_dir`, else the ambient `config_dir_env`, else `<home>/<default_dir>`. The launch exports `config_dir_env` unless the store is the default one, left implicit, and `export_default` is off. A sandboxed launch always exports its isolated store.

### Provider routing (API 76)

`[[agent_integrations.providers]]` lists the LLM backends a session of the agent can be pinned to, with `aoe acp switch-provider` or the dashboard's provider picker. It requires `api_version >= 76`, a nonblank `command` and a `launch` table, since a bundled tool's entry without one never becomes the active agent. An agent that declares no providers cannot switch, and gets no routing flags, forwarded variables or provider mounts. A custom agent or wrapper with none of its own routes, switches and shows the picker through the providers of the native agent it resolves to, such as its `agent_detect_as` base. A custom agent that runs Claude through a command AoE cannot identify as Claude, with no bare `claude` binary and no `agent_detect_as`, declares no providers and gets no routing, Vertex forwarding or mounts; set `agent_detect_as` to inherit them. A sandbox's forwarded variables and mounts follow the profile's `agent_detect_as`, never a repository's: when a repository routes a session to another agent, the session gets the grants of the agent the profile alone picks, unless the user switched agents explicitly. A takeover of a bundled tool that omits the table inherits the fallback's providers; a non-empty array replaces them, and an entry for a bundled tool from outside the reserved namespace keeps the fallback's. The bundled Claude fallback declares `api`, `bedrock` and `vertex`.

```toml
[[agent_integrations.providers]]
id = "api"
label = "Anthropic API"
env = { CLAUDE_CODE_USE_BEDROCK = "", CLAUDE_CODE_USE_VERTEX = "" }

[[agent_integrations.providers]]
id = "vertex"
label = "Vertex AI"
description = "GCP credentials from the host"
env = { CLAUDE_CODE_USE_BEDROCK = "", CLAUDE_CODE_USE_VERTEX = "1" }
active_when = "CLAUDE_CODE_USE_VERTEX"
forward = ["ANTHROPIC_VERTEX_PROJECT_ID", "CLOUD_ML_REGION"]
mounts = [{ host_path_env = "GOOGLE_APPLICATION_CREDENTIALS", host_path = ".config/gcloud/application_default_credentials.json", container_path = ".config/gcloud/application_default_credentials.json" }]
```

- `id` is a unique lowercase id; `label` and the optional `description` are what clients show. At most 8 providers.
- `env` holds the literal routing flags a pick writes, ahead of the host environment, `environment` and request auth, in a sandbox and for the ACP adapter. Every provider declares the same keys, so a pick turns the others' flags off explicitly; `""` is off. An `env` key may not be a `config_dir_env_var`, for the same reason as a `launch.env` key. At most 16 keys.
- With no pick, or a pick the agent no longer declares, the first provider whose `active_when` host variable is non-empty is in effect, without writing its `env`. Nothing is in effect when none matches.
- While a provider is in effect, a sandbox inherits each `forward` host variable that is set, and mounts each `mounts` file: the file `host_path_env` names when that variable is set (a missing file then mounts nothing), else `host_path` under the home directory. `container_path` is under `/root`. Paths are ASCII and relative, with no `.` or `..` segment. At most 16 entries in each list. Mounts are read-only, except on Apple Container, which cannot mount a file read-only and gets it writable.
- Every launch of a session's agent compares its existing sandbox container with the one it would create now. For each variable (`env`, `forward`) and `container_path` the agent's providers declare, and each one declared by the agent the container was created for, the container must hold the value or read-only bind of the same file that a new container would get, and an unset variable or absent mount must be so on both sides. Which source supplies a value does not matter: a provider, `sandbox.environment`, `extra_volumes`, a `before_start` hook or the image. AoE keeps a container that matches. One that does not match needs a new container: on Docker and Podman AoE keeps the old one until the new one runs, and on Apple Container it refuses the launch and keeps the old one. See [When AoE replaces a container](guides/sandbox.md#when-aoe-replaces-a-container) for what is lost and what to do. So a changed host variable, credential file, provider pick or plugin declaration, or a Daemon restarted under another environment, calls for a new container when it changes what the agent's container gets, and not otherwise.
  - The comparison reads the runtime's `inspect` output in memory. The container's label lists the declared variable names and container paths, and which of them the sources AoE reads set or mounted at its creation, never a value or a host path. A container without the label was created before AoE wrote it, and is compared on the current agent's declarations and, when it was created for an agent AoE bundles, on that agent's. A label that does not parse fails the launch.
  - A launch whose inspect fails reports the error and keeps the container. That includes a runtime that reports no readable environment.
  - `sandbox.extra_run_args` counts like any other source, in the runtime's own order: `-e` outranks an env file, an env file outranks the image, and proxies from Docker's `config.json` or forwarded by Podman count too. Within `-e` and within env files the user's entry outranks AoE's. AoE passes a host value with `-e` and a configured one in an env file, so a user's env file replaces the second but not the first. AoE reads each `--env-file` as the runtime would, on every launch.
  - A declared path gets what the deepest mount over it holds, from `extra_volumes`, `-v`, `--mount` and `--volumes-from` too. A named volume is compared by its name and the path inside it, so the same volume mounted at another depth, or another `volume-subpath` of it, counts as a change. An anonymous volume, one the image declares or a tmpfs counts as nothing; which volumes are anonymous comes from the container's record, its image or Podman, not from their names. A bind is compared by its source path. When that differs, AoE follows links and checks for the file only on an engine that reads this machine's files; elsewhere a changed bind over a parent of the path fails the launch, since AoE cannot tell whether the file changes.
  - A variable AoE leaves to the image is compared with the image a new container would use. When that image is not present locally the answer is unknown.
  - A value or mount the container holds that those sources did not give it, and that a new container would not get from them, comes from the runtime's own configuration. A new container may hold it too, so the launch fails and keeps the container. A value those sources did give it and no longer do calls for a new container.
  - When AoE cannot tell what a new container would get for a declared name, the launch fails, names the source and keeps the container. See [Sandbox](guides/sandbox.md) for the sources and the way out.
  - An agent without `providers`, in a container created for one without, is never replaced for this.
  - A terminal session's paired container shell reuses a running container as it is.
- Every variable name passes the same denylist as `acp.env`.

`forward` and `mounts` pull host secrets into a container, unlike `sandbox_mounts`, which cannot name credentials. They apply only when a reserved-namespace plugin takes over a bundled tool with a launch declaration; for any other plugin the host drops them and keeps `env`. The consent prompt lists the providers that apply: each one's routing keys with their values, and for a takeover, inherited ones included, the forwarded variable names and mounted paths. Approval covers the fallback providers a takeover inherits, and AoE asks for approval again when they change. The host never logs or returns a forwarded value, and `/api/agents` reports only each provider's `id`, `label` and `description`.

### Report and reply files

The provider writes `integration-<plugin id>.json` in the session's private hook directory, `/tmp/aoe-hooks-<effective uid>/<instance id>/`. A sandboxed session has only that one directory bind-mounted, at `/tmp/aoe-hooks/<instance id>`, and the launch sets `AOE_INTEGRATION_DIR` to that path so a provider inside the container writes where the host reads. AoE reads that report and writes `integration-<plugin id>.reply.json` in the same directory after the user responds. The daemon publishes an `Approval` from that report on the session row under a nonce, and answers `POST /api/sessions/{id}/acp/approvals/{nonce}` by writing the reply file and sending the report's `reply_keys` into the pane, so every client can answer the prompt the tui draws, not only the one that read the file. It publishes only while the declaration's `replies` is true and the session's configuration leaves the tool name to the plugin, which are the same checks the answer is validated against. A report it cannot read or trust is refused with `503` instead of being reported as answered, and an answer from a launch, provider version or approval that no longer matches the report is refused under its old nonce. One prompt takes one decision: the daemon holds the answer it published and refuses a second one under the same nonce, so two clients cannot each replace the reply file before the provider reads it, and a pane it could not wake keeps that decision rather than the answer being reported as unsent.

Both files must be regular files. The reply file, and the report of a host launch, must be owned by the host's effective uid with exact mode `0600`. Reports are limited to 64 KiB and rejected when their modification time is more than 15 seconds old or in the future. Providers should refresh reports at least every 15 seconds. `writer_pid` must identify a live process while a host report is consumed.

A rootful runtime leaves the container's uid unchanged, so a sandboxed provider writes as `root` and a non-root host could not open a `0600` report at all. For a sandboxed session the host therefore accepts a report owned by `root` at exactly `0600` or exactly `0644`, the latter so a non-root host can read it. Other users still cannot reach it, because the enclosing directory is mode `0700` and owned by the host. Such a report is not tied to its writer's lifecycle: `writer_pid` is a container pid, and freshness alone would let a report from a replaced launch describe the new pane. A sandboxed report therefore carries `launch_id`, which the provider copies from `AOE_SESSION_SOURCE`, and while the session's own launch has one the host accepts the report only while it names that launch, so one an earlier launch wrote is ignored. AoE records and exports an id for every launch it starts in a sandbox, a custom or wrapper command included, so a replacement launch never reads its predecessor's report. Only a launch that minted no id at all is held to the freshness bound alone.

AoE owns report validation and reply creation. The provider owns reading and removing its reply file after processing it; AoE replaces it on the next response and removes the per-instance directory during hook-status cleanup. This is a same-user trust boundary: file ownership, a live `writer_pid` and a matching `launch_id` do not authenticate a provider against another process running as the same uid. When `replies = false`, AoE drops any prompt from the report and does not offer provider-native replies.

The snapshot's `revision` changes only when the prompt changes, not when runtime status changes. Single-choice questions require exactly one selected option or a nonblank custom answer. Enter selects the highlighted option for an unanswered single-choice question before advancing or submitting; custom answers and multi-choice selections are preserved. The response dialog stays open for incomplete answers. While editing a custom answer, the viewport follows the input cursor.

Shell-hook sidecars and native-plugin reports remain distinct transports. Native reports retain their heartbeat and live-writer checks; shell hooks keep their existing freshness and publisher rules. Both reuse hardened host I/O and the established guarded session-identity persistence path where applicable. Declaring launch or reply metadata does not install hooks or companion extensions.

## ACP proxies

A proxy is a per-session process between the runner and an ACP adapter; the wire contract is in [the primitive contract](development/internals/acp-primitive-contract.md). A plugin declares one with the [`acp` table](#acp-agent-contribution-api-37), whose `failure_policy` and `compat` apply to it. What a proxy process must do once launched:

- It runs in the agent's process group as the direct child of the runner. Its argv is its declared args followed by the full adapter argv, including the `docker exec` wrapper for a sandboxed session. It must start that adapter argv unchanged as a child process in the same process group (no `setsid`, no daemonizing), relay the adapter's stdin and stdout, and stay running to add the hello and translate frames. It cannot `exec` into the adapter. The runner kills the group, which is how the adapter dies with it. If the runner is killed with SIGKILL, the adapter can be orphaned.
- `AOE_PROXY_LAUNCH_CONFIG` holds the path of an owner-only JSON file, removed when the session ends: `{"version": 1, "session_id": "...", "container_id": "..." | null, "store_root": "..."}`. It holds no secrets. Strip the variable from the adapter's environment.
- For a sandboxed session the container environment travels on file descriptor 9, which the runner passes to the proxy and the adapter argv names as `--env-file /dev/fd/9`. The proxy must pass descriptor 9 to the adapter's `docker exec` as descriptor 9 (not remapped to another number) and must not close or read it.
- It must not change which conversation store the adapter uses. To list sessions for import, AoE starts the adapter without the proxy and asks `session/list`; the imported session then loads through the proxy.
- The `initialize` response must carry the hello with the declared `plugin_id`, and forward the adapter's own `agent_info` unchanged so it can be checked against the declared compat. A missing or invalid hello, a different `plugin_id`, or an `agent_info` outside the compat counts as a hello failure.

A hello failure, a proxy that cannot start or one that exits before its hello follows the declared failure policy. `refuse` fails the session start. `neutral_boot` launches once without the proxy (on the first launch and on a respawn), posts a "features unavailable" notice, and keeps that state across a reattach and a respawn, until a respawn finds the plugin's declaration changed. A takeover of a bundled agent such as Claude then runs that agent's bundled adapter and settings, not the adapter the plugin declares; another agent runs its own adapter. Failures after a valid hello never fall back; see [Failure](development/internals/acp-primitive-contract.md#failure).

A proxy is trusted as the user: it can run anything the user's `docker` can, not only the adapter it was handed, and reads the filesystem with the user's rights ([ADR 0006](adr/0006-meta-aoe-primitive-contract.md)).

## Plugin id

A dotted, lowercase ASCII identifier such as `dev.example.review-helper`. Each dot-separated segment starts with a lowercase letter and may contain digits and hyphens; the whole id is at most 64 bytes. The `aoe.*` and `agent-of-empires.*` namespaces are reserved for bundled and officially featured plugins; a community install cannot claim them.

## Capabilities

Capabilities gate plugin resource access and host interactions. They are prompted once at install and pinned to the manifest and [the files it runs](plugins.md), so an update that widens them must be re-approved. Declare only the capabilities the plugin uses; static contributions (commands, keybinds, themes, ui, status) need none.

| Capability | Grants |
|---|---|
| `runtime.worker` | Launching a plugin worker and using its base host RPCs. Required for either runtime kind. |
| `session.read` | Reading sessions of the host's profile: the attached session, `sessions.list`, `sessions.reach.check` (`api_version >= 75`, see [Checking a session's reach](#checking-a-sessions-reach)), `projects.list` (`api_version >= 23`, the registered projects), `sessions.status.list` (`api_version >= 75`), and the `session.status.changed` (`api_version >= 14`) and `session.lifecycle.changed` (`api_version >= 19`) notifications. |
| `session.write` | Mutating any session of the profile: `session.meta.set`/`cas`, `session.capture.set` and `session.capture.exists` for a tool the plugin owns and declares `session_id` for, and archive/trash from a plugin page. |
| `config.read` | Reading host or other-plugin configuration (not the plugin's own settings). |
| `config.write` | Writing host or other-plugin configuration. |
| `process.spawn` | Spawning processes beyond the plugin's own worker, and a page's [terminal view](#terminal-view). |
| `net` | Outbound network access. |
| `fs.read` | Filesystem reads outside the plugin directory. |
| `fs.write` | Filesystem writes outside the plugin directory. |
| `clipboard.read` | Reading the clipboard. |
| `clipboard.write` | Writing the clipboard. |
| `notifications` | Showing messages in the dashboard and the TUI with `ui.notify`, and sending them to the user's devices as [push notifications](#phone-notifications). |
| `browser_open` | Opening a URL in the user's browser from a command `action`, the worker method [`ui.open_url`](#opening-a-url), a page's [web links](#web-links) and [`openUrl`](#page-bridge) (on a host with schema 45 or newer), or a row status link from the TUI session menu or command palette. |
| `composer.read` | Reading a click-scoped snapshot of the active ACP composer draft from a `composer-action`. |
| `composer.write` | Publishing a host-validated draft edit from a `composer-action` UI-state payload. |
| `acp.capabilities.read` | Discovering available agents and their advertised models/modes via `acp.capabilities.get` (`api_version >= 9`). |
| `acp.capabilities.probe` | Triggering a handshake-only catalog probe via `acp.capabilities.probe`: the host spawns the agent adapter, runs initialize + `session/new` (no prompt turn, so no tokens), records the advertised models/modes/thought-levels, and tears it down. Distinct from `acp.capabilities.read` because it spawns a real process (`api_version >= 11`). An agent row that declares a proxy is not probed (the probe spawns the adapter directly), so its catalog appears only after a real session runs; a Claude takeover also does not offer the bundled disk import of Claude conversations, and `aoe session import --structured` refuses it. |
| `session.create` | Creating a host-owned structured session via `sessions.create` (`api_version >= 9`). |
| `session.prompt` | Delivering a turn to a session the plugin created via `sessions.turn.send`, and the initial turn on `sessions.create` (`api_version >= 9`). |
| `session.unattended` | Creating a session in a host-classified *unattended* approval mode. A distinct, high-severity grant, never implied by `session.create` or `session.prompt` (`api_version >= 9`). See [Session-driving RPCs](#session-driving-rpcs). |
| `session.message` | Pushing a text message into **any** session, including ones the plugin did not create, via `sessions.message.send`. A structured session shows the message as sent by the plugin, and the call reaches sessions the plugin did not create, so it is a separate grant, never implied by `session.prompt` (`api_version >= 15`). |
| `session.integration` | Provider-native status and user-requested replies for an agent (`api_version >= 19`). Launch-only agent metadata does not require this capability. |
| `mcp.rewrite` | Serving the `mcp.rewrite` hook. The worker receives each session's resolved MCP server definitions **including secret env and header values**, and returns the set AoE forwards to the agent (`api_version >= 24`). A distinct, high-severity grant, never implied by another. See [Hooks](#hooks). |
| `mcp.serve` | Serving MCP servers from the plugin's worker (`api_version >= 26`, requires a `[runtime]` worker). Gives the plugin an authenticated per-session MCP endpoint, so it can answer tool calls an agent makes in that session; the worker never sees the credentials. A distinct, high-severity grant, never implied by another. |
| `mcp.confirm` | Asking the user of the session that made an MCP tool call to allow or deny something, from inside that call, via `mcp.call.confirm` (`api_version >= 53`, requires `mcp.serve`). The host shows the prompt in that session's transcript with a push notification and returns the answer; it applies nothing itself. See [Asking the user from a tool call](#asking-the-user-from-a-tool-call-api_version--53). Prompted at install like any capability, not high severity: it cannot act by itself, only interrupt you. |
| `session.transcript.read` | Reading agent text from **any** session via `sessions.last_turn.get`: a structured session's own turns, and the turns a pane session's plugin provides. Transcript content is sensitive, so this is a separate grant, never implied by `session.read` or `session.message` (`api_version >= 32`). |
| `session.transcript.provide` | Recording the turns of a **pane** session's agent through `sessions.transcript.append`, so a Client can read them as cards. A write grant, distinct from `session.transcript.read`, and never implied by it (`api_version >= 47`). See [Providing a pane transcript](#providing-a-pane-transcript). |
| `acp.agent.provide` | Supplying an agent's ACP adapter and proxy through an `[[agent_integrations]]` `acp` table (`api_version >= 37`). The proxy runs as the user and receives the declared environment variables. See [ACP agent contribution](#acp-agent-contribution-api-37). |
| `speech.input` | Letting the user dictate into a page, through the user's Speech server (`api_version >= 74`). The page gets the text, never the sound. For ease of use the approval is all it needs: while it is open it can record without asking again or a press. The dashboard draws each recording over the page, with Stop. See [Dictation](#dictation). |
| `suggestions.read` | Reading suggested-session providers, items, prefs, presets, mappings, links and registered project origins for the served profile, through `suggestions.get`, `suggestions.projects` and `suggestions.prepare` (`api_version >= 75`). See [Suggestions host API](#suggestions-host-api-api_version--75). |
| `suggestions.write` | Acting on suggested sessions for the served profile: dismiss, restore, source switches, prefs, presets, mappings, auto start, refresh, checks run, provider fix, and starting a Session from an item (`api_version >= 75`). A consumer UI plugin needs this capability, not `session.create`. See [Suggestions host API](#suggestions-host-api-api_version--75). |
| `search.provide` | Answering the command palette's search for one of its pages (`api_version >= 75`). The plugin gets what the user types there. See [Search in the command palette](#search-in-the-command-palette). |

A capability this host version does not recognize is rejected, not granted.

## Commands

Palette entries, namespaced by the host as `plugin.<id>.<command-id>`. Invoking a command with no `action` from a UI Client sends the worker a `plugin.command.invoke` notification. To offer result-bearing calls from the CLI as well, opt in with `cli`.

```toml
[[commands]]
id = "status"
title = "My Plugin: status"
description = "Show the status summary."
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `id` | string | yes | Nonempty command id. With `cli`, it must not start with `-` or contain NUL. |
| `title` | string | no | Display name. |
| `description` | string | no | Help text. |
| `action` | table | no | A client-executed action. Requires `api_version >= 6` and the `browser_open` capability. |
| `group` | string | no | Id of a declared `[[command_groups]]` entry. Requires `api_version >= 27`. See [Command groups](#command-groups-api_version--27). |
| `cli` | `"daemon"` or `"session"` | no | Enable result-bearing invocation on the selected Daemon. Requires `api_version >= 75`; cannot be combined with `action`. |

A command `action` is a client-executed action instead of a worker call. The only `kind` is `open-ui-link`, which opens the `href` from the plugin's own `(slot, id)` UI-state entry in the browser, with no worker round-trip; that pair must match a declared `[[ui]]` entry on a per-session slot.

```toml
[commands.action]
kind = "open-ui-link"
slot = "row-badge"
id = "my_badge"
```

`href` may also be a same-origin relative path, which is the only portable way
to link back into aoe (a plugin cannot know the host, port, or tunnel origin).
Relative hrefs must start with exactly one `/`; `//host`, backslashes, and
embedded tab/CR/LF are rejected because a browser would resolve them onto a
different origin. See [Link targets](#link-targets).

### CLI invocation (`api_version >= 75`)

Use `aoe plugin commands` to list aliases from the selected Daemon and
`aoe plugin commands <verb> [<leaf>]` or `<alias> --help` for help. Core help and
shell completions work offline. Listing and alias lookup never start a Daemon.
Use `aoe plugin run <plugin-id> <command-id>` for scripts or to allow startup
of a stopped local Daemon. `--no-autostart` disables startup; a remote endpoint
never starts a local Daemon.

A command with `cli = "session"` requires `--session <id>` before `--`; with
`cli = "daemon"` it does not accept a Session. After `--`, pass up to 128
arguments totaling 16 KiB. AoE forwards the tokens unchanged, not as a shell
command. The worker receives no Client working directory, environment, or
credentials.

The worker receives a JSON-RPC `plugin.command.run` request with `command_id`,
`argv`, and `session_id` only for a session-context command. Reply using the same
request ID, with a result such as `{"stdout":"up to date\n","stderr":"","exit_code":0}`.
The streams may total up to 64 KiB of UTF-8 bytes; the exit code must be 0 to 124.
The Daemon waits up to 30 seconds, including queueing. The CLI writes each stream
unchanged and exits with the returned code. CLI, API and transport failures exit
125 for `aoe plugin run` and for recognized aliases. Ctrl-C exits 130. If the CLI
cannot check whether an unknown verb is an alias, it keeps the core diagnostic
and exit code 2. Explicit plugin listing and help report catalog failures
directly and exit 125. A timeout or disconnect may leave the outcome unknown.
AoE does not retry or stop the shared worker.

Treat argv as untrusted. Return only output suitable for an authenticated Client.
A CLI opt-in does not grant capabilities. It also does not change the separate
[provider call](#provider-calls-api_version--30) or UI notification protocols.

### Command groups (`api_version >= 27`)

A group gives the plugin a short CLI verb instead of a name-prefixed one.
Declare the verb once and set `group` on the commands it carries:

```toml
[[command_groups]]
id = "linear"
about = "Linear issue commands"

[[commands]]
id = "refresh"
title = "Refresh Linear issues"
group = "linear"
cli = "daemon"
```

That grafts `aoe linear refresh`. A `[[commands]]` entry with no `group` keeps
its flat top-level name, so groups are additive and one level deep.

`id` on a group, and on a command that names one, is a single bare lowercase
verb (letters, digits, `-`, `_`), and `help` is reserved for the group's own
help subcommand. Nesting changes only the CLI path: the command id, the
`plugin.<id>.<command-id>` name the host sends in `plugin.command.invoke`
params, `action` targets, and `[[keybinds]]` stay as they are.

Core names, aliases and `help` win. Groups win over flat aliases. For other
collisions, the first plugin ID in lexicographic order supplies the group help
or wins the alias. Use `aoe plugin run` to address a shadowed command by ID.

## Keybinds

```toml
[[keybinds]]
command = "status"
key = "Ctrl+Shift+G"
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `command` | string | yes | Target command id (a plugin or core command). |
| `key` | string | yes | Key chord, e.g. `Ctrl+Shift+G`. Core bindings win a collision. |

## Settings

Plugin-declared settings, rendered on the TUI and web settings surfaces and stored under `[plugins."<id>".settings]`. The worker reads them via the `config.get` host RPC.

```toml
[[settings]]
key = "refresh_secs"
label = "Refresh interval (seconds)"
type = "integer"
default = 120
min = 0
max = 86400
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `key` | string | yes | Setting key, stored under the plugin's settings table. |
| `label` | string | no | Display label. |
| `description` | string | no | Help text. |
| `type` | string | no | Value type (see below). Defaults to `string`. |
| `options` | array of string | no | Allowed values for `select`; ignored otherwise. |
| `min` / `max` | integer | no | Inclusive bounds for `integer`; ignored otherwise. |
| `default` | any | no | Declared default. Must match `type`. Absent means the type's zero value. |
| `advanced` | bool | no | Group under the Advanced fold. Defaults to `false`. |
| `multiline` | bool | no | Render a `string` field as a multi-line textarea; ignored for other types (`api_version >= 11`). |
| `option_source` | string | no | Host source for a `dynamic_select` (`api_version >= 9`). |
| `depends_on` | array of string | no | Sibling keys whose values parameterize a `dynamic_select` (`api_version >= 9`). |
| `fields` | array | no | Item fields of an `object_list` (`api_version >= 9`). |
| `item_id_key` | string | no | Item field holding each `object_list` row's stable id; defaults to `_id` (host-generated) (`api_version >= 9`). |
| `min_items` / `max_items` | integer | no | Inclusive item-count bounds for an `object_list` (`api_version >= 9`). |
| `per_project` | bool | no | Also settable per registered project, falling back to the global value. Defaults to `false` (`api_version >= 18`). See [Per-project settings](#per-project-settings). |

Setting types:

| `type` | Widget |
|---|---|
| `string` | Text input (default). |
| `bool` (or `boolean`) | Toggle. |
| `integer` | Number input, bounded by `min` / `max`. |
| `select` | Dropdown over a non-empty `options` array. |
| `dynamic_select` | Dropdown whose choices the host resolves from `option_source` (`api_version >= 9`). |
| `dynamic_multi_select` | Multi-select (checkbox list) whose choices the host resolves from `option_source`; the stored value is an array of chosen values. Object-list item fields only (`api_version >= 11`). |
| `cron` | Validated 5-field cron expression text field (`api_version >= 9`). |
| `object_list` | A repeatable list of structured items described by `fields` (`api_version >= 9`). |
| `string_list` | Freeform add/remove list of user-typed strings; no closed option set. Top-level setting or object-list item field (`api_version >= 14`). |

### Dynamic selects (`api_version >= 9`)

A `dynamic_select`'s options are resolved by the **host** at render time, so the plugin never ships a list that could drift from the host's real agents, models, or projects. Set `option_source` to one of:

| `option_source` | Choices |
|---|---|
| `acp.agents` | ACP-capable agents the host knows *and whose adapter is installed on this host*. Uninstalled harnesses are not offered. |
| `acp.models` | Models the selected agent advertised. Needs the agent via `depends_on`. |
| `acp.modes` | Approval modes the selected agent advertised. Needs the agent via `depends_on`. |
| `projects` | Registered projects (value is the project path). |
| `groups` | Existing session group paths. |

`depends_on` names sibling keys whose values parameterize the source, which `acp.models` and `acp.modes` require. When that agent's catalog has never been discovered, resolving them runs a one-shot handshake probe (see `acp.capabilities.probe`), so the picker self-fills on first open. Saved ids are advisory: the host revalidates at session creation, so a model that later disappears surfaces as an error then rather than silently at save. The dashboard also offers a blank choice, saved as `""`, except once a `required` item field has a value; read `""` as unset.

### Object lists (`api_version >= 9`)

An `object_list` is a repeatable list of structured records (a scheduler's entries, say), stored as a TOML array of tables under `[[plugins."<id>".settings.<key>]]`. It is **one level deep**: item fields are declared in `fields` and cannot themselves be an `object_list`. Every item carries a stable id under `item_id_key`, host-generated on add and never changed on edit or reorder, so a worker can track an entry across edits.

```toml
[[settings]]
key = "jobs"
type = "object_list"
item_id_key = "id"
max_items = 50

[[settings.fields]]
key = "agent_id"
type = "dynamic_select"
option_source = "acp.agents"
required = true

[[settings.fields]]
key = "schedule"
type = "cron"
required = true
```

An item field takes the same keys as a top-level setting (`key`, `label`, `description`, `type`, `options`, `min`, `max`, `default`, `multiline`, `option_source`, `depends_on`) plus `required`. It may be a `dynamic_multi_select` (`api_version >= 11`), whose stored value is an array of the chosen option values, or a `string_list` (`api_version >= 14`), whose stored value is an array of freeform user-typed strings.

### Per-project settings

A top-level setting with `per_project = true` (`api_version >= 18`) can also be set for a registered project. The value is stored in that project's registry entry (`projects.json`), validated like a global write, and edited in the web project form. A profile-scoped registry entry shadows a global one for the same path.

A worker reads the resolved value with `config.get`, passing the project's repository path:

```json
{ "key": "depth", "project_path": "/home/me/work/repo" }
```

The result is `{ "value", "scope", "revision" }`. `scope` is `"project"` when the project sets the key, else `"global"` when the global value is set, else `"default"` for the manifest `default`; `value` and `scope` are `null` when none applies. Without `project_path`, or for a path that is not a registered project, the project step is skipped. A key that is not `per_project` only ever returns its stored global value, with no `default` fallback and `project_path` ignored.

Writing a per-project value sends `plugin.settings.changed` with the usual `{ revision, changed_keys }` plus the registry's `project_path`. Re-read those keys with `config.get` and that `project_path`.

## Session listing

`sessions.list` (capability `session.read`) returns `{ "sessions": [...] }`. The optional `exclude` param is an array of `archived`, `snoozed` and `trashed`; with none, every stored session is returned. A trashed session stays present with `trashed: true`; a permanently purged session is absent.

| Field | Type | Meaning |
|---|---|---|
| `id`, `title`, `tool`, `status` | string | Identity and current status. |
| `project_path` | string | The session's own working directory; for a worktree session this is the worktree, not the main repo. |
| `archived`, `snoozed`, `trashed` | bool | Lifecycle flags. |
| `unread` | bool | The session carries the unread marker; always `false` while `session.unread_indicator` is off. |
| `workspace_repos` | array | One `{ source_path, branch, worktree_path }` per repo checkout of a multi-repo workspace; empty otherwise. `branch` is the branch recorded at workspace creation and can be stale; read `worktree_path` for the live checkout. |
| `worktree` | object | `{ branch, main_repo_path, managed_by_aoe }`; present only for worktree sessions. |
| `error` | object | `{ kind, message, hint }`, why the session's agent failed to start; present only when `status` is `Error` and the daemon recorded the failure since it started. `kind` is a stable identifier such as `incompatible_agent_version`, `sandbox_login_required`, `auth_required` or `startup_failed` (no diagnosed cause); `hint`, when present, says how to fix it, usually a command to run. |
| `agent_session_id` | string | The provider's id for the conversation the session holds, including one AoE minted that the agent has not written yet. It is the terminal conversation only, so a structured session without this field still has a conversation. Absent when it holds none. |
| `launch_id` | string | The session's last terminal launch, kept after it stops; the `launch_id` that `session.capture.set` and [`session.capture.exists`](#launch-detection-and-reply-fallback-declarations-api-21) reports name. Absent when no launch recorded one. |
| `suggestion` | object | `{ provider_id, provider_name, id, profile?, source_url? }` for a session started from a published suggestion, absent otherwise. `provider_name` is the provider's manifest name, or its id when the provider is unavailable. `source_url` is the item's own source, stamped by the host when it claimed the link, so a provider can bind the thing the session is about (a pull request, an issue) instead of inferring it from the checkout's branch. |

`trashed`, `unread`, `workspace_repos` (and its `worktree_path` entries), `worktree`, `suggestion`, `agent_session_id`, `launch_id` and `error` were added after the first release; they are additive RPC fields and do not change the manifest `api_version`. Treat a missing key as absent on an older host.

## Session-driving RPCs

With `api_version >= 9` a worker can discover ACP capabilities and create host-owned structured sessions, the primitives an automation plugin (for example a scheduler) needs. These are worker RPCs, not manifest keys; the host enforces a strict security model around them.

| Method | Capability | Purpose |
|---|---|---|
| `acp.capabilities.get` | `acp.capabilities.read` | List agents and their advertised models / modes / thought-levels (never launches an agent; a never-run agent reports `catalog_status: undiscovered` with empty lists). |
| `acp.capabilities.probe` | `acp.capabilities.probe` | Populate the catalog for one agent (optional `agent_id`; otherwise every undiscovered registry agent) via a handshake-only probe, then return the same shape as `acp.capabilities.get`. Spawns the adapter and runs initialize + `session/new` with **no prompt turn** (no tokens); each probe degrades to a no-op on failure. `api_version >= 11`. |
| `sessions.create` | `session.create` (+ `session.prompt` for an initial turn, + `session.unattended` for an unattended mode) | Create a structured session, optionally with an initial turn and a plugin-scoped idempotency key. |
| `sessions.turn.send` | `session.prompt` | Deliver a turn to a session **this plugin created**. |
| `sessions.message.send` | `session.message` | Deliver a short text message to **any** session, like `aoe send`. See [Messaging any session](#messaging-any-session). `api_version >= 15`. |
| `sessions.last_turn.get` | `session.transcript.read` | Read the text of a session's last completed agent turn. See [Reading the last turn](#reading-the-last-turn). `api_version >= 32`. |
| `sessions.transcript.append` | `session.transcript.provide` | Record one finished turn of a pane session's agent, so the structured surface of a terminal session shows the same cards a worker's events produce. See [Providing a pane transcript](#providing-a-pane-transcript). `api_version >= 47`. |
| `plugin.storage.get` / `set` / `cas` / `remove` | `runtime.worker` | Plugin-private durable key/value storage (see [Plugin storage](#plugin-storage)). |
| `suggestions.set` / `error` / `sources` / `checks.set` | `runtime.worker` | Publish suggested sessions (see [Suggested sessions](#suggested-sessions)). `api_version >= 23`. |
| `projects.list` | `session.read` | Registered projects of the host profile, `{ projects: [{ name, path }] }`. `api_version >= 23`. |

**Project selection (`api_version >= 11`).** `sessions.create` takes an optional `project_path` (the trust-checked primary repo) and `extra_project_paths` (the other repos of a multi-repo session). Omitting `project_path` creates a **scratch** session: a throwaway directory with no repository, so extras alongside it are refused. Every path is canonicalized and existence-checked host-side, fail-closed and capped per call.

**Sandbox (`api_version >= 11`).** `sandbox: true` runs the session in the host's container sandbox, on the host's own configured image. It only narrows what the agent can reach, so it needs no grant beyond `session.create`. The create fails synchronously when no runtime is installed, but the container starts asynchronously, so image-pull problems surface on the session later. While [`sandbox.required`](guides/sandbox.md#requiring-a-sandbox) is on, every create is sandboxed whatever `sandbox` says, as it is when the global config can't be read. The `idempotency_key` covers the `sandbox` the plugin sent, so a retry of a create made before the setting turned on returns that session.

**Approval-mode classification.** The plugin proposes a `mode_id`; the **host** decides its security class. A mode is *interactive* (the agent asks before acting), *guarded* (a reviewed read-only or plan preset), or *unattended* (a bypass or auto-write mode, plus every mode the host does not recognize, which fail closed). A request that omits the mode creates the session in the adapter's declared `profile.initial_mode` and is classified as that mode's class; with none declared it is classified as the riskiest class the plugin declares for the adapter the host will launch, either way after the unattended floors (`yolo`, `bypassPermissions`, `acceptEdits`, `agent-full-access`); with no declared modes it is interactive for a reviewed adapter and unattended for an unreviewed one. An adapter is reviewed when the host has reviewed its mode taxonomy and it runs from core or a featured plugin; a plugin from any other source, including a dev install in a reserved namespace, the user's `agent_acp_cmd` and a custom tool that inherits an adapter through `agent_detect_as` are unreviewed. The class follows the adapter the host actually launches (the picker result, such as the configured default agent, `agent_acp_cmd` or `agent_detect_as`), not the request string alone. An unattended mode requires `session.unattended` on top of `session.create`.

**Mode on later turns.** Before a plugin turn or message (`sessions.turn.send`, `sessions.message.send`, the initial turn, or a queued plugin message), the host re-asserts the session's stored mode, if any, and withholds the turn unless the adapter confirms it. An agent switch clears the stored mode, except on a yolo session, which keeps it; the target adapter may then reject it and start in its own default mode. Only a turn the plugin sent (`sessions.turn.send` or the initial turn) on a session with no stored mode is re-classified: it is admitted on the new agent's `profile.initial_mode` by the rules for an omitted `mode_id`, with the plugin's current grants, and an unreviewed adapter with no declared modes is classified unattended, so the turn needs `session.unattended`. A queued row that no plugin sent (typed by the user or sent by another session) is delivered as an ordinary prompt: it neither re-asserts the stored mode nor is re-classified. A message into a session with no stored mode is admitted by the `session.message` grant alone. A turn whose mode is refused (the adapter rejects or does not advertise it, or its class needs a grant the plugin lacks) fails with `mode_application_failed`. An initial or queued turn is not retried: the session shows it as an undelivered initial prompt or a rejected prompt, with reason `mode_not_applied`.

**Repository trust holds regardless of grants.** A session against a repository whose hooks need approval is refused even with `session.unattended`; a plugin cannot pre-approve trust. See [Unattended sessions](development/internals/plugin-system.md#unattended-plugin-sessions).

**Ownership.** `sessions.turn.send` reaches only a session the calling plugin created. To reach any other session, use `sessions.message.send`.

**Busy sessions.** A turn aimed at an agent already running a non-steerable turn (or cancelling, or compacting) is refused with a retryable `agent_busy` rather than dropped. So is a `/compact` or `/clear` aimed at any running turn, steerable or not, since such a command runs on its own turn. A stopped or dormant session is not busy: the host wakes it the way a user prompt does, closes any turn the previous worker left open, resumes the worker, and waits. A sandbox session waiting for its removed container is not woken: the turn fails with `container_missing` and is not kept, so send it again once the container is back (see [Messaging any session](#messaging-any-session)). An archived or trashed session is never woken; the turn fails with `session_archived` or `session_trashed`. While `sandbox.required` is on, a host session whose agent isn't running or can't be reached is not started either: the turn fails with `sandbox_required` and is not kept. A `config.toml` that cannot be read fails it the same way with `sandbox_config_unreadable`. An ignored session fails with `ignored` and keeps its marker.

**Idempotency.** `sessions.create` takes a plugin-scoped `idempotency_key`: retrying with the same key and payload returns the existing session (`created: false`), while a different payload under that key is a conflict. `sessions.message.send` takes one too (`api_version >= 39`); see [Messaging any session](#messaging-any-session).

**Limits.** Per plugin: 20 creates per hour, 5 active plugin-created sessions, 120 turns per hour, 600 messages per hour, reported as `rate_limited` or `concurrency_limited`. Disabling the plugin stops all of its automation.
A pending revival occupies an active slot until a real counted or terminal
transition settles it. Metadata reloads and prompt recency writes do not release that slot.

**Settings-change events.** After a settings write the host notifies the worker with `plugin.settings.changed` carrying `{ revision, changed_keys }`; the worker re-reads those values with `config.get`, whose response carries the current `revision`. Polling that method is the fallback for a worker that was down.

**Session status events.** With `api_version >= 14` and the `session.read` capability, the host notifies the worker with `session.status.changed` on every status transition of a session in the host's profile (the same sessions `sessions.list` returns), for structured and terminal sessions alike. The params are `{ session_id, title, from, to, at }`: `from` and `to` use the same PascalCase spelling as `sessions.list` (`Running`, `Idle`, `Waiting`, `Stopped`, `Error`, and so on), and `at` is an RFC 3339 timestamp. A transition to `Error` also carries the `error` object of `sessions.list` when a start failure caused it. The host sends the transitions it processes, so filter on `to`. A terminal session's status is detected from its pane and agent hooks, so its `Idle` means detection sees no work, not that the turn finished: a command can still be running, for example once the 30-minute hold behind a Claude background shell ends. To act only on a newly completed turn, confirm it with [`sessions.last_turn.get`](#reading-the-last-turn) and compare `turn_id` and `mid_turn`. Do not treat the notifications as a complete transition log: a status change made by another process, such as the CLI or TUI, is reported when the daemon next reloads it, changes within one poll tick can merge into one event, and delivery is best-effort as described below. It is a best-effort, fire-and-forget notification: do not reply, and an event is never replayed. It is lost if the worker was down when it fired, if the daemon's status stream lagged and skipped it, or if the worker had stopped reading stdin (at most 64 unread status events are queued per worker; later ones are dropped until it catches up). Resynchronize with `sessions.status.list` (`api_version >= 75`) on startup and whenever you may have missed events. Below that version only `sessions.list` is available, which reads the stored sessions, so the `status` of a structured (ACP) session can be older than the live one.

**Live status snapshot.** With `api_version >= 75` and `session.read`, `sessions.status.list` takes `{}` and returns `{ at, sessions: [{ session_id, status }] }`: every session of the host's profile, archived and trashed ones included, permanently deleted ones absent. `status` is what the daemon shows its clients, spelled as in `session.status.changed`, so a session whose agent cannot report status, such as a plain shell, reads `Running` here while events carry its raw status. Use this rather than the `status` of `sessions.list`, which reads the stored sessions: the status of a structured (ACP) session moves without being persisted each time. Right after a daemon restart the reply waits for the daemon to finish restoring the profile's statuses from the session logs; a session whose log cannot be read keeps its stored status. A reply can overtake events already queued for the worker, so ignore a `session.status.changed` whose `at` is not later than the reply's `at`; compare them as timestamps, not strings. Both come from the host's wall clock, so a clock stepped backwards can make you ignore a newer change until the next snapshot.

Status notifications follow canonical row adoption. Rejected or stale operations emit no status transition, and status polling does not resend a transition already published by that commit.

**Session lifecycle events.** With `api_version >= 19` and the `session.read` capability, the host also notifies the worker with `session.lifecycle.changed` when a session in the host's profile changes lifecycle state. The params are `{ session_id, kind, at, summary }`. `kind` is `created`, `deleted`, `archived`, `unarchived`, `trashed`, `restored`, `renamed` or `workspace_changed` (the set of checkouts the session works in changed; a branch switch alone does not count), and `at` is an RFC 3339 timestamp. `summary` is the session's `sessions.list` entry at the time of the change. The events keep membership and the listed lifecycle fields current; other fields such as `snoozed` and branches can change without an event, so re-read `sessions.list` when you need their current values. A `deleted` event has no `summary`: the session is gone. The events follow the host's profile, like `sessions.list`: a session moved to another profile is `deleted` for a plugin in the old profile and `created` for one in the new profile. One change can produce several events, such as `archived` and `trashed` together. These events share the delivery guarantee and the 64-event queue of the status events above, and are never replayed. They are best-effort: a change made by another process (the CLI or TUI) is detected from the session store a moment later, and changes inside that window are coalesced, so a session created and deleted in quick succession may produce no event. A session created while the daemon was not running produces no `created` event. Resynchronize from `sessions.list` on startup and whenever you may have missed events.

## Messaging any session

`sessions.message.send` takes `{ session_id, message, idempotency_key? }` and delivers `message` to the session. For a structured session the message is marked as sent by the plugin, never as typed by the user: the transcript row and a queued message carry the plugin id, and the web and TUI show it. A terminal session receives the message as plain terminal input, with no attribution. It is for pings such as a PR notification, not for driving a session: it cannot create sessions. To read a session's output, see [Reading the last turn](#reading-the-last-turn).

**Result.** `{ disposition, revived }`. `disposition` is `sent`, `steered` or `queued`. A structured session takes the same path as the web composer: a running agent that accepts steering takes the message mid-turn (`steered`), one that does not has it parked on the session's queue until the turn ends (`queued`), and an idle one starts a turn (`sent`). A busy agent is never refused. A terminal session always reports `sent`. `revived` is `true` when the host had to start something to take the message. For a structured session that is a stopped, dormant or snoozed worker, which is resumed and given the message immediately rather than queued, unless it is a sandbox waiting on its agent's sandbox login (`sandbox_login_required` below), which keeps the message, or on its removed container (`container_missing` below), which refuses it without keeping it. For a terminal session it is a stopped or dead pane that was started or respawned. A snoozed terminal keeps its live pane, so it reports `revived: false`; the message still clears the snooze.

**Targets.** Any session, with no ownership check: the `session.message` grant is the gate. A structured session still runs the message under its persisted permission mode, as it does for turns from the plugin that created it. A woken session does not count toward the plugin's active-session limit, which only covers sessions the plugin created. Terminal (tmux) sessions are supported and a dead pane is revived first. In CityHall mode (`AOE_CITYHALL_MODE`) terminal sessions refuse plugin input with `terminal_unavailable`; this deliberately differs from `aoe send`, which does not check CityHall.

**Idempotency (`api_version >= 39`).** An optional `idempotency_key`, scoped to the calling plugin, makes a retry safe after `delivery_timeout` or a lost response: a message is delivered at most once per key. A repeat with the same key, session and message delivers nothing and answers with the first call's result, marked `replayed: true` (on an error, in `data.replayed`); a repeat is not charged against the message rate. While the first delivery is still running, a repeat waits for it within its own deadline and may answer `delivery_timeout` again. The same key with another session or message is `idempotency_conflict`. The host keeps a key for 24 hours after its delivery finished, across daemon restarts, when the session took the message: delivered, kept on the queue (`data.queued_id`), or already in the transcript or typed into the pane when a later step failed. Such an error is replayed like a success. A refusal before that point, such as `rate_limited` or a worker that did not come up, does not keep the key, so a repeat tries again, as does a message the queue could not save to disk (an internal error). If the daemon stops during a delivery, the key is not kept and a repeat delivers again. If the key itself cannot be written, the host holds it in memory and writes it again on a repeat with that key or after the next finished delivery; a daemon restart before that write succeeds loses the key, and a repeat then delivers again.

**Validation.** An empty or whitespace-only message is `invalid_params` (`message_empty`); one over 64 KiB is `invalid_params` (`message_too_long`). An `idempotency_key` that is empty, over 200 bytes or holds a control character is `invalid_params` (`idempotency_key_invalid`).

**Errors.** All carry a stable `data.kind`:

| `data.kind` | Meaning |
|---|---|
| `session_not_found` | No such session, which is also what a hard-deleted session looks like. |
| `session_archived` | The session is archived; it is never woken. Skip it and keep the registration. |
| `session_trashed` | The session is in the trash; it is never woken. |
| `ignored` | The session is managed by another session and ignored; a plugin send is never delivered or allowed to clear the marker. A person must unignore it or reclaim ownership first. |
| `rate_limited` | More than 600 messages per rolling hour for this plugin. A bucket of its own, separate from turns. |
| `resume_failed` | A terminal session's agent could not resume. `data.resume_session_id` holds the preserved session id. |
| `launch_indeterminate` | AoE could not confirm terminal readiness or pane ownership. The runtime and conversation are preserved; no input was sent. `data.cause` names the observation or ownership failure. Inspect the existing pane and follow the error message before sending again. |
| `session_not_running` | A terminal pane vanished between the revive and the send. |
| `session_transient` | A terminal session is mid-start or mid-stop; retry when it settles. |
| `input_line_busy` | A terminal session's input box held text a person had not sent for the whole 3 s wait; nothing was typed. Retry once they send or clear it. |
| `input_line_unreadable` | A declared input-line rule could not read the agent's input box; nothing was typed. Retry once it can be read. |
| `agent_folder_not_trusted`, `agent_folder_trust_refused`, `agent_bypass_not_accepted` | A terminal session's Claude Code is asking whether to trust the folder (the second code: although pre-trust is on) or to accept Bypass Permissions mode; nothing was typed. A person answers it in the terminal, then send again. |
| `worker_not_ready` | A structured session's worker did not come up, could not be resumed, or was lost after the message reached the transcript. Retryable; under an `idempotency_key` the last case is replayed rather than sent again. |
| `sandbox_required` | Delivering it would start the agent of a host session, which `sandbox.required` refuses. The message is not kept. |
| `sandbox_config_unreadable` | As `sandbox_required`, because the global `config.toml`, which may hold the setting, cannot be read. The message is not kept. |
| `container_missing` | The session's sandbox container was removed, or the host couldn't check. The session waits until a person starts it or recreates the container, or until the same container exists again. The message is not kept: send it again after that. |
| `sandbox_login_required` | Resuming a sandbox needs the sandbox login of its agent (`aoe sandbox login --tool <tool>`, with `-p <profile>` when the session runs under a non-default profile and `--command <command>` when it runs its own command, as the message says). A structured session keeps the message in its queue (`data.queued_id`) and gets it after the login: do not retry. A terminal session has no queue: send again after the login. `sessions.turn.send` keeps a refused turn the same way. |
| `before_start_hook_failed` | The `host_hooks.before_start` hook of a sandbox session failed, timed out, could not be started or is still running for that session while its launch was being admitted. The message is kept (`data.queued_id`) and goes out with the next revival; no hold is registered, so nothing revives the session when the hook is fixed, and no plugin session cap reservation is left behind. The error text is fixed (it never carries the hook's command or output). |
| `terminal_unavailable` | CityHall mode refuses terminal targets. |
| `delivery_timeout` | The call did not finish within its deadline. The outcome is unknown: the message may still have been delivered. Retry with the same `idempotency_key` to learn the outcome without a second delivery. |
| `idempotency_conflict` | The `idempotency_key` was already used for another session or message. |
| `capability_missing` | The manifest lacks, or the user has not approved, `session.message`. |

**Timing.** The call is synchronous. It returns, or fails with `delivery_timeout`, within 25 seconds (a 10 second worker-ready wait plus 15 seconds for a terminal resume), so a worker may call it from a scheduler loop.

## Hooks

### `[hooks.mcp_rewrite]` (`api_version >= 24`)

Lets a worker rewrite the MCP servers AoE forwards to a session's agent. Requires the `mcp.rewrite` capability and a `[runtime]` worker. The hook runs only while the plugin is active: enabled, loaded, and with a grant covering the current manifest and the files it runs. While it is inactive (disabled, failed to load, or awaiting re-approval after its manifest changed) no hook runs and sandboxes get the full resolved set. If only a file it runs changed, sandboxes get no servers until the plugin is updated or approved again.

```toml
[hooks.mcp_rewrite]
applies_to = "sandbox"   # "sandbox" (default) or "all"
timeout_ms = 5000        # 1..=30000
order = 0                # lower runs first; ties break by plugin id
```

Plugins that inject servers should keep the default or a negative `order`. A plugin that must see everything the others add, such as a security proxy, should declare a high `order` (for example `1000`) so it runs last.

After AoE merges the MCP layers and before it hands the set to the agent, on every launch and respawn, the host sends the worker a `mcp.rewrite` request. It also sends one, with no launch following, to compare a running session's set after an [MCP change](guides/mcp-servers.md#changes-to-running-sessions). It is a host-initiated JSON-RPC request whose `id` is a string of the form `h-<n>`. The worker answers with a JSON-RPC response carrying the same string `id` and either a `result` (the edit below) or an `error` object. A worker that is still starting is waited for until `timeout_ms` elapses.

```json
{
  "session_id": "…", "agent": "…", "sandboxed": true,
  "profile": null, "cwd": "/path",
  "sandbox": {
    "container_workdir": "/workspace/foo",
    "mounts": [ { "host": "/abs/host/foo", "container": "/workspace/foo", "read_only": false } ]
  },
  "servers": [
    { "name": "docs", "type": "http", "url": "https://…", "headers": { "Authorization": "Bearer …" } },
    { "name": "fs", "type": "stdio", "command": "…", "args": [], "env": { "K": "V" } }
  ]
}
```

`sandbox` is present only when `sandboxed` is true. `mounts` are the volumes AoE creates the container with, so a plugin can map container paths back to the host: a linked worktree lists both the worktree and its main repo, and a workspace (multi-repo) session lists the workspace directory plus every main repo outside it. Host paths are sent as they are: not redacted, and not secret. `container_workdir` is the directory the agent runs in, or `null` when AoE cannot determine it. When AoE cannot compute the mounts, `mounts` is empty and the session is still reported as sandboxed.

A server a plugin contributed carries `"plugin": "<plugin id>"`, so a hook can filter by who contributed it. AoE sets it, never a reply: on entries from `mcp.session.servers` (the serving plugin), and on entries an earlier hook added, full definitions and `serve` markers alike (that hook's plugin). A later hook that replaces the entry by name becomes its contributor, and a dropped entry loses it. User, project, agent-native and built-in servers never carry it, so the first hook sees it only on `mcp.session.servers` entries. `plugin` is accepted back on an `add` entry and ignored.

The hook request is built per hook, so every `mcp.rewrite` plugin sees the `mcp.session.servers` entries, not only the serving plugin. Their credential is a reference to an environment variable (`${AOE_PLUGIN_MCP_CRED_<id>}` for Claude Code, the bare `AOE_PLUGIN_MCP_CRED_AUTH_<id>` for OMP), never the value, and a reference only works in the entry AoE minted it for (see [Serving MCP servers](#serving-mcp-servers-api_version--26)), so a hook cannot obtain a working credential by copying, modifying or re-adding entries. `mcp.rewrite` is still a high-trust grant: a hook can add a stdio command that runs as you, or in the container, and read the agent's environment. This is defense in depth, not a boundary. Entries added with `serve` (below) are likewise never shown to any hook with a credential.

The `result` is an edit; unknown fields are rejected:

```json
{
  "drop": ["fs"],
  "add": [ { "name": "docs", "type": "http", "url": "http://gateway/mcp/docs" } ]
}
```

`drop` is a list of names or `"*"`. `add` entries use the standard `mcpServers` shape plus `name`; an added server replaces any server of the same name, and a later duplicate in `add` wins. Plugins run in ascending `order`, ties broken by plugin id, each seeing the previous result.

A plugin holding both `mcp.rewrite` and `mcp.serve` can also add a server it serves itself, which suits a plugin that decides its servers from the final set:

```json
{
  "add": [ { "name": "docs", "serve": {} }, { "name": "fs", "serve": { "prefix": false } } ]
}
```

- A `serve` entry has only `name` and `serve`, and `serve` only `prefix`; any other field, or any of `type`, `url`, `headers`, `command`, `args` or `env` next to it, makes the reply invalid. So does a `serve` entry from a plugin without both capabilities, or a `name` that is not a valid MCP server name.
- The entry key is `<prefix>__<name>` with `"prefix": true` (the default), as for [served servers](#serving-mcp-servers-api_version--26), and the bare `<name>` with `"prefix": false`. Like any added server it replaces an entry of the same key, without a notification.
- Later hooks see the entry as `{ "name": "<key>", "serve": { "prefix": … }, "plugin": "<plugin id>" }`, without `url` or `headers`, and can drop or replace it by name like any entry. A hook keeps a marker by leaving it alone; echoing it back in `add` is a new `serve` entry of the replying plugin (its `plugin` is ignored), and the reply is invalid if that plugin lacks `mcp.serve`.
- After the last hook, AoE turns each remaining `serve` entry into the same `http` entry a served server gets: `/mcp/plugins/<plugin id>/<name>` with the unprefixed `<name>`, a credential reference for that session and server, and `X-AoE-Session`. No hook ever sees the credential value.
- For a sandboxed session that reaches the daemon over its socket, the entry is the stdio forwarder entry described under [Serving MCP servers](#serving-mcp-servers-api_version--26) instead.
- When the session has no route to the daemon, the entry is omitted together with any entry of the same key, so nothing falls back to the server it replaced, and AoE raises one notification attributed to the plugin naming the cause, unless the launch already did.

A sandboxed session whose hook fails (no worker within the timeout, error reply, invalid reply) is given **no** MCP servers, and AoE raises a notification attributed to the plugin. A sandboxed session with an applicable hook also gets no servers when the plugin host could not start. An `error` reply is reported as a rejection without the worker's text, so a worker cannot write into AoE's logs or notifications through it. Other sessions keep their resolved set.

AoE does not copy host MCP definitions into a Claude sandbox's agent store, though `.mcp.json` files inside the copied Claude `plugins/` directory are copied as they are. Other agents' MCP-bearing config files are still copied into their sandbox stores verbatim, so for those agents the hook alone does not keep host MCP secrets out of the sandbox.

## Serving MCP servers (`api_version >= 26`)

A plugin with the `mcp.serve` capability and a `[runtime]` worker can offer MCP servers to agent sessions without running a process per server: the agent connects to the daemon, and the daemon forwards each request to the worker. No manifest table is needed. The user-facing view is in the [MCP servers guide](guides/mcp-servers.md#plugin-served-servers).

The host sends the worker these requests. All carry host-allocated string ids of the form `h-<n>`; a reply is a JSON-RPC response with the same id, either a `result` or an `error`.

| Method | Params | Result |
|---|---|---|
| `mcp.session.servers` | `{ session_id, agent, sandboxed, profile, cwd, sandbox? }` (same fields as the [`mcp.rewrite`](#hooksmcp_rewrite-api_version--24) request, without `servers`) | `[ { "name": "<server>", "prefix": true } ]` |
| `mcp.servers.list` (optional) | `{ agent, sandboxed, profile, cwd, session_id? }` | `[ { "name": "<server>", "prefix": true } ]` |
| `mcp.tools.list` | `{ server, session_id, cursor? }` | An MCP `ListToolsResult` |
| `mcp.tools.call` | `{ server, session_id, name, arguments }` | An MCP `CallToolResult` |

`session_id` is `null` when the daemon's own token made the call. The host also sends the notification `mcp.cancel` with `{ server, session_id, request_id }` when the agent abandons a call or the call times out; `request_id` is the `h-<n>` id of the request to stop. It needs no reply.

`mcp.session.servers` is asked of every serving plugin at every launch and respawn, and when a running session's set is compared after an MCP change, which may not restart it. It answers which servers that session gets. Each entry has `name` and an optional `prefix` (default `true`); other fields make the reply invalid. A name, and the entry key generated from it (see below), must each be 1 to 128 ASCII characters: a letter or digit first, then letters, digits, `.`, `_` or `-`. An entry that fails either test is silently dropped, without an error or notification, so a plugin cannot tell it was ignored. Entries are de-duplicated by entry key and capped at 64 per plugin (`MCP_SERVE_MAX_PER_PLUGIN`), a limit that also covers the serve entries its rewrite hook adds: those beyond it are dropped. A worker that errors, takes longer than 5 s, or replies with another shape contributes no servers, and AoE raises a notification attributed to the plugin. A JSON-RPC "method not found" error (`-32601`) counts as offering nothing, without a notification, so a plugin that only adds `serve` entries from its rewrite hook need not implement the method. A hung worker therefore delays a launch by up to 5 s.

`mcp.servers.list` is optional and only reads: AoE asks it when a client wants the servers a plugin could offer, for example the MCP toggle lists, which show every server a plugin offers before any session exists. It has the `mcp.session.servers` params, except that `session_id` is omitted when the view is not tied to a Session; with no `session_id` the worker answers with every server it could offer. `agent` and `profile` are those of the scope the client asked about, `cwd` is the project or session directory, or an empty string when the view has neither (also for a scratch Session, which has no project directory), and `sandboxed` is `true` only for a Session that runs in a sandbox. The reply has the same shape, and the worker must not record anything. A plugin that does not implement it (a "method not found" error), errors, or answers an empty list shows as having answered nothing in those lists; it still serves its servers to Sessions through `mcp.session.servers`.

The agent receives each server under the key `<prefix>__<server>`, where `<prefix>` is the plugin id with `.` replaced by `_`, or under the bare `<server>` with `"prefix": false`. The entry points at `/mcp/plugins/<plugin id>/<server>` on the daemon and carries a credential derived for that session and server, plus an `X-AoE-Session` header; the credential opens only that endpoint and lives as long as its session; it is revoked only when the session is trashed or archived. Being scoped to one plugin server of one live session, it passes the passphrase login on that endpoint from any source, including through `--remote`, `--behind-proxy` or any tunnel, so anyone holding it can reach that endpoint without logging in. Sandboxes need this: Podman with pasta delivers their traffic with the host's address as source, which is not local. The daemon-wide token and plain session credentials still need the login from a non-local source. Policy rules or allowlists written against tool names must use the entry key: agents see tools as `mcp__<key>__<tool>`. Plugin entries replace user-layer entries of the same key, and AoE raises one notification per launch for each plugin that did, naming the replaced keys. The notice fires at launch before the rewrite hooks run, so a hook that later drops or replaces such a key can leave it looking stale. When two plugins produce the same key, an entry under its own plugin's prefix beats an unprefixed one, so no plugin can take another's namespace; otherwise the lowest plugin id keeps it, counting only servers that are switched on. The other plugin's entry is skipped and AoE notifies that plugin, naming the key. How they are listed and switched off is in the [MCP servers guide](guides/mcp-servers.md#switching-servers-on-and-off).

Credentials stay off the agent's command line where the agent allows it. An agent's MCP entries can end up on its process command line, which every local user can read, so a plugin entry carries the credential only as a reference. For Claude Code, which expands `${VAR}`: `Authorization: Bearer ${AOE_PLUGIN_MCP_CRED_<id>}` for `http`, `AOE_PLUGIN_MCP_TOKEN=${AOE_PLUGIN_MCP_CRED_<id>}` in the forwarder's `env`, and the variable holds the bare credential. For OMP, which replaces a value that is exactly a variable name: the `Authorization` header is the bare `AOE_PLUGIN_MCP_CRED_AUTH_<id>`, the forwarder's `AOE_PLUGIN_MCP_TOKEN` likewise, and the variable holds `Bearer <credential>` for the header and the bare credential for the forwarder's `env`, so the two never share a name. `AUTH` in the name makes OMP treat the variable as a credential of the session that started a stdio server, so it does not share that process with another session. `<id>` is a short hash of the credential (or, for OMP, of the variable's value), so it is unique per server and session, stable across respawns, and cannot be computed from public data such as plugin and server names. The value is set in the agent process's environment and the agent expands the reference itself. That environment is readable by you and not by other users, but every child of the agent inherits it: each tool or shell command and every stdio MCP server, in sandboxes too. This is no wider than the old command-line exposure (the same user), but narrower than "only you can read". AoE drops, for every agent, any entry it forwards that mentions an `AOE_PLUGIN_MCP_CRED_` variable (a project, global, profile or native entry, a hook-added entry, or an entry a hook edited) unless it is the exact, unmodified entry AoE minted the reference for, and it delivers a value only when that entry exists. This covers only what AoE forwards. Claude Code also loads `~/.claude.json` and an approved project `.mcp.json` itself and expands `${VAR}` there, and AoE does not filter those files; a reference in such a file can still expand. That path is protected only by the variable name being unguessable to the file's author. The names are visible in the process list (the agent's `--mcp-config` holds the references) and to every `mcp.rewrite` hook. A gateway-style hook that copies a plugin's `Authorization` header into a new key now copies a reference and loses the entry, so that route breaks: use the plugin's own entry instead. This is done only for agents verified to take a reference in MCP entries from their own environment: Claude Code (`claude` and `claude-code`), which expands `${VAR}`, and OMP (`omp`), which replaces a value that is exactly a variable name. Every other agent gets no plugin-served servers: AoE never writes the literal credential into their entries, where it could sit on the agent's command line, and raises one notification per plugin naming the skipped servers. For a sandboxed session the value reaches the container through `docker exec -e <name>`, with the value passed through the runner's environment and never in the `docker exec` argv. `X-AoE-Session` and `AOE_PLUGIN_MCP_SESSION` are not secret and stay literal. If an agent that expands `${VAR}` cannot expand one, it sends the text `${AOE_PLUGIN_MCP_CRED_<id>}` as the bearer, which the daemon rejects. An unset variable reaches OMP as its bare name, which the daemon rejects too.

Forwarded calls have a fixed 600 s ceiling, applied to each call, and the daemon does not throttle or cap concurrent calls per server, so a plugin must bound its own work. The host waits up to 5 s for a worker that is still starting. Results over 4 MiB are rejected. The host always marks results `complete` (rmcp strips it for older clients), so a worker may omit it; any value other than `"complete"` counts as a failure. A failed `mcp.tools.list` surfaces to the agent as a JSON-RPC internal error, a failed `mcp.tools.call` as an MCP error result (`isError: true`). Both texts are fixed: worker error text is never logged or returned, so a worker cannot write into AoE's logs or an agent's context through a failure.

Limits:

- Structured-view (ACP) launches only. Terminal-view sessions get none.
- The endpoints do not depend on `mcp.enabled`: the daemon serves them, and creates the session credential secret, when a plugin holding `mcp.serve` is installed at daemon start. The built-in `/mcp` stays behind the setting, and a plain session credential opens nothing while it is off. A serving plugin installed later needs a daemon restart.
- Sandboxed sessions on Linux reach the endpoints through a unix socket, with no bind address, allowed host or network route involved, so any `sandbox.network` value works, `none` included. The daemon serves only the plugin endpoints and its MCP login proxy on `<app dir>/plugin-mcp/mcp.sock` (directory 0700, socket 0600) and accepts only the derived credential of each route there: no daemon token, login session or loopback trust, and a plugin credential never opens the proxy route or the reverse. Every sandbox container mounts that directory read-only at `/aoe/plugin-mcp`, so a daemon restart reaches running containers. Only the daemon that bound the socket writes `forward.mjs` there. The entry is then a stdio server, `node /aoe/plugin-mcp/forward.mjs /aoe/plugin-mcp/mcp.sock <plugin id> <server>` with `AOE_PLUGIN_MCP_TOKEN` (a credential reference, see above) and `AOE_PLUGIN_MCP_SESSION` in `env`, so a rewrite hook sees this form, without the credential value, for sandboxed sessions. The forwarder needs `node` in the image (the default image has it) and a container user that can open a 0600 socket owned by you: container root under rootless Podman or rootless Docker, or root under rootful Docker. At launch AoE runs `test -x` and `test -w` against the mounted directory and socket and `command -v node` as the container's default user; a container that fails any of them gets the HTTP fallback below when it is admitted, else a notification. Verified with rootless Podman and pasta on the default image, including `--network none`.
- Not covered by the socket: macOS, VM-backed runtimes such as Docker Desktop, a Podman machine or Apple Container (the socket does not cross the VM boundary; at launch AoE asks the container for its kernel boot id and treats a mismatch as VM-backed; a container it cannot check, for example one without `cat` or a runtime that does not answer, is treated as unable to use the socket), images whose user is not root (the forwarder then answers every call with a JSON-RPC error), and containers created before this mount existed or under another app directory. Those sandboxes fall back to `http://host.containers.internal:<port>` when the daemon listens on all addresses (a wildcard bind such as `0.0.0.0` or `::`; a specific interface address does not accept connections on the container gateway), `host.containers.internal` is in its allowed hosts (`--allowed-host`) and plaintext remote access is enabled, because the sandbox is a remote peer that the plaintext gate answers with 426 otherwise; Docker on Linux also needs `--add-host host.containers.internal:host-gateway`. Likewise a host session gets a URL on a specific non-loopback bind only with plaintext remote access enabled (a wildcard or loopback bind is reached over loopback).
- Over that fallback, a sandbox's requests come from a shared address (pasta shows the host's LAN address), so its failed attempts count against the same per-IP rate limit budget as every other client on that address.
- A daemon in CityHall mode serves no plugin MCP servers: it refuses the endpoints on every listener, binds no socket, and records no endpoint, so sessions get no entries and the no-endpoint notification below.
- A session with no route gets none of a plugin's servers, and AoE raises one notification per plugin and launch naming the cause: no endpoint, no socket on this platform, a socket that did not start, a container without this daemon's mount (recreate it), a VM-backed runtime, a container user that cannot open the socket, an image without `node`, a container that could not be checked, or a host session whose URL the plaintext gate would reject. The workers are still asked `mcp.session.servers`, so only plugins that offered servers are told.

Any plugin holding `mcp.rewrite` sees the entries from `mcp.session.servers`, with credential references instead of values and `plugin` set. An agent that takes no reference gets none of the plugin-served entries: they are dropped before any hook runs, so no hook sees them. Pi never connects MCP servers, so for a Pi session the host does not ask `mcp.serve` plugins for servers at all. For other agents a hook can replace them by key like any entry. Entries a hook adds with `serve` get their credential only after the last hook. See [Hooks](#hooksmcp_rewrite-api_version--24). If that hook fails for a sandboxed session, the session gets no MCP servers at all, plugin-served ones included.

### Asking the user from a tool call (`api_version >= 53`)

A plugin with `mcp.confirm` can ask the user of the session that made an `mcp.tools.call` to allow or deny something before it acts. While handling the call, the worker sends the host `mcp.call.confirm`; the host shows a **Plugin request** card in that session's transcript, sends a push notification, and replies once the user answers or the wait ends. The host applies nothing: on `accepted` the worker does the work and returns its result from the same tool call.

```json
{ "jsonrpc": "2.0", "id": 41, "method": "mcp.call.confirm", "params": {
  "request_id": "h-118",
  "title": "Schedule a wakeup for another session",
  "summary": "Once at 2026-12-13 09:00 CET",
  "details": [ { "label": "Conditions", "value": "none" } ],
  "verbatim": { "label": "Message", "text": "Check whether the PR is merged.\nIf so, rebase." },
  "sessions": [ { "label": "Target", "session_id": "3f2c…" } ],
  "timeout_s": 300
} }
```

| Param | Limits | Meaning |
|---|---|---|
| `request_id` | required | The `h-<n>` id of an `mcp.tools.call` this worker instance received and has not answered. The prompt goes to that call's session; there is no session param. |
| `title` | required, 1 to 80 characters | What the plugin wants to do. |
| `summary` | 300 characters | One more line. |
| `details` | 12 rows, `label` 40 and `value` 500 characters | Key/value facts. |
| `verbatim` | `label` 40 characters, `text` 10 KiB and 200 lines | Text the user must read in full, shown monospace with its newlines. |
| `sessions` | 4 entries, `label` 40 characters | Sessions the action touches. Each `session_id` must be a live session of the calling session's profile; the dashboard shows its title as a link. |
| `timeout_s` | 30 to 540, default 300 | How long to wait, cut further so 30 s of the call's 600 s ceiling stay for the reply. |

Text fields are single lines except `verbatim.text`: line breaks and tabs become spaces there, and control, bidirectional, zero-width, tag and private-use characters become a visible `⟦U+XXXX⟧` everywhere; trailing whitespace of `verbatim.text` is dropped. Limits apply after that and a field over its limit is refused, not cut. The dashboard renders every field as plain text inside a box captioned "From the plugin", under a header naming the plugin by name and id and the tool (`<server>.<tool>`); the Allow and Deny labels are fixed.

The result is `{ "prompt_id", "outcome" }`, where `outcome` is `accepted`, `denied`, `timed_out` (the wait ended; the prompt is withdrawn), `cancelled` (the daemon saw the agent drop the call, or the worker instance ended) or `unavailable` (the session was trashed, archived or deleted before the user answered; an answer already given stands). Errors carry `data.kind`:

| `data.kind` | Meaning |
|---|---|
| `capability_missing` | The manifest lacks, or the user has not approved, `mcp.confirm`. |
| `unknown_call` | `request_id` is not an open `mcp.tools.call` this worker instance received. |
| `no_session` | The call was made with the daemon token, so there is no session to ask. |
| `already_asked` | This call already asked; one prompt per tool call. |
| `too_many_pending` | One open prompt per plugin and session, three per session across plugins, eight per plugin. |
| `rate_limited` | Ten prompts per plugin and session or sixty per plugin in a rolling hour, or a deny of this plugin in this session in the last two minutes. `data.retry_after_s` says when to try again. |
| `invalid_params` | `data.field` names the field that breaks a limit. |
| `session_unavailable` | The calling session is trashed, archived or gone. |
| `not_structured` | The calling session is in the terminal view, which has no answer control. |
| `call_ending` | Less than 10 s of the wait would be left once 30 s of the call's ceiling are kept for the reply. |
| `read_only`, `cityhall_mode` | The daemon cannot take answers. |

While a prompt is open the session shows `Waiting`, and the host sends the agent a progress notification every 30 s, when the agent asked for progress, so its client keeps the call open. Plugin endpoints are stateless, so an MCP `notifications/cancelled` cannot reach the call: the prompt is withdrawn only once the HTTP server notices the agent closed the connection, which it does when it next writes to it. That usually means the next progress notification, so withdrawal within about 30 s is likely but not guaranteed. An agent that asked for no progress gets one JSON reply and nothing is written before it, so a call it drops keeps its prompt open until the prompt times out, and the user can still allow it. Allowing needs a recent passphrase on a login-gated daemon, denying never does (`POST /api/sessions/{id}/plugin-prompts/{prompt_id}` in the [HTTP API](api.md#post-apisessionsidplugin-promptsprompt_id)). No worker method, plugin page or session MCP tool can answer a prompt. Prompts live in memory: a worker or daemon restart ends the call and the prompt with it, and nothing was allowed. A worker that applied an allowed action and then died before replying leaves the agent with a failed call, so make the action idempotent and visible in your own state. Terminal-view sessions get no plugin servers, so every prompt lands in a structured view; the TUI has no answer control yet, so a user there sees the push notification and answers in the dashboard.

A worker process with `process.spawn` or filesystem access runs as you and can reach the daemon's owner socket like any of your processes, so these rules keep honest plugins and confused agents from answering, not a hostile process that already runs as you.

## Provider calls (`api_version >= 30`)

A worker can expose methods that the daemon calls on request, for `aoe plugin call <id> <name> [--params <JSON>]`, `POST /api/plugins/{id}/provider-calls/{name}` (the body is the params) and the plugin's own pages through [`request`](#page-bridge). Only an enabled, granted plugin is called, and only for a name its manifest declares.

```toml
[[provider_calls]]
name = "status"
timeout_ms = 5000
max_bytes = 1048576
```

| Key | Default | Notes |
|---|---|---|
| `name` | required | `[a-z0-9_.-]+`, unique in the manifest, not starting with `provider.`. |
| `timeout_ms` | `5000` | `1` to `60000`. |
| `max_bytes` | `1048576` | `1` to `16777216`. Bounds both the serialized request params and the serialized reply `result`. |

The host sends a JSON-RPC request with method `provider.<name>`, the params as sent, and a string id like `h-1`; answer with the same id. A worker that does not implement the method replies with JSON-RPC "method not found".

Failures keep their cause and map to distinct statuses and `AoE-Error-Code` values: plugin not active or call not declared (404), params over `max_bytes` (413), reply over `max_bytes` (502), no running worker (503), worker exited, method not found or request rejected (502), timeout (504), worker launched from a different manifest (409).

## Checking a session's reach

`sessions.reach.check` (`api_version >= 75`, `session.read`) answers whether a session may reach others, so a plugin that acts for a session (for example from `mcp.tools.call`) does not widen what that session can see. It takes `{ session_id, target_session_ids }` with 1 to 50 targets and returns `{ reachable }`: the targets `session_id` may send to and read through the built-in MCP server, in request order and within the host's profile, by its [`mcp.access`](guides/mcp-control.md#how-far-a-sessions-tools-reach) level, parent tree, links and sandbox.

A target that does not exist, one in another profile and one outside the caller's reach are all left out, and a `session_id` that is unknown, in another profile, trashed or archived, or whose level cannot be read, reaches nothing. Take `session_id` from the params of `mcp.tools.call`, which the host fills from the session's own credential, never from the tool's arguments; `null` there means no session is calling. Access can be revoked at any time, so ask again before each later disclosure.

## Reading the last turn

`sessions.last_turn.get` takes `{ session_id }` and returns the agent's last cleanly completed turn, so a plugin that sees `session.status.changed` to `Idle` can read what the agent said. It needs `session.transcript.read` (`api_version >= 32`). Any session can be read, with no ownership check and no profile limit, like `sessions.message.send`: the grant is the gate. A pane session's turns exist only once its plugin provides them, and are read exactly like a worker's. Calls are audited by plugin and session, never by content.

**Result.** `{ turn_id, text, truncated, at, mid_turn }`.

| Field | Meaning |
|---|---|
| `turn_id` | Opaque string, stable for a turn and different for every later completed turn. Compare it to tell whether you have seen a turn. |
| `text` | The agent's messages of that turn, separated by a blank line. Tool calls, tool output, thinking and the user's prompt are not included. Empty when the turn produced no text. |
| `truncated` | `true` when `text` was cut to 32 KiB, or when retention removed part of the turn. The end of the turn is kept, since that is where a question to the user sits. |
| `at` | RFC 3339 time the turn ended. |
| `mid_turn` | `true` when the session has open work after this turn: a running turn, a working subagent, or background work whose follow-up turn is pending. A newer turn is likely to follow, and a status of `Idle` may not be final. |

Only a turn that ended cleanly counts. A turn that was cancelled, stopped or parked by a rate limit is skipped, so the result can be older than the latest activity; compare `turn_id` and `mid_turn` rather than assuming it is the newest turn. The text comes from the retained event log. A turn whose start was pruned returns the surviving end with `truncated: true`, and one whose closing event was pruned is not found.

**Terminal sessions** are refused with `not_structured` until their plugin provides a turn through `sessions.transcript.append`, after which the provided turns are read like a worker's. The host does not guess from the pane.

**Errors.** All carry a stable `data.kind`:

| `data.kind` | Meaning |
|---|---|
| `session_not_found` | No such session. |
| `not_structured` | A terminal session. |
| `no_completed_turn` | The session has no cleanly completed turn yet, for example before its first reply finishes. Retry after the next `Idle`. |
| `capability_missing` | The manifest lacks, or the user has not approved, `session.transcript.read`. |

A failed read of the event log is an internal error with no `data.kind`, not `no_completed_turn`. Retry it.

## Providing a pane transcript

A pane session's agent writes to its terminal, so the Daemon sees no ACP events for it. `sessions.transcript.append` lets the plugin that observes that terminal record a finished turn in the Session's event log, which assigns `seq` in the same store and folds the same row projections a worker's turn does, so Clients that read cards need no pane-specific path. It needs `session.transcript.provide` (`api_version >= 47`).

Only a **pane** session accepts an append. A worker's runtime records its own transcript from the agent's own events, and a call against one is refused with `worker_runtime` rather than mixed into that log. A worker-to-Terminal handoff still owes cleanup of its former structured topic until it settles. An append during that handoff is refused with `handoff_pending` and records nothing; retry the same `turn_id` after the handoff finishes.

Only the plugin that provides the session's agent may append: the one whose `[[agent_integrations]]` entry supplies the row's tool. A `custom_agents` entry launches another program and owns nothing; an `agent_command_override` wraps the plugin's program and keeps ownership. Another holder of `session.transcript.provide` is refused with `plugin_not_declaring`, so no plugin can take the turn id the integrating plugin's own turn would use.

The append needs both the `session.transcript.provide` grant and ownership by the plugin whose `[[agent_integrations]]` entry supplies the session's tool. A plugin without the matching entry is refused with `plugin_not_declaring` and writes no turn. The Daemon's surface document reports `structured.transcript: plugin` when that owning plugin holds the grant and the session's configuration leaves the tool to the plugin rather than launching a `custom_agents` command under it. An `agent_command_override` still counts as the plugin's program, wrapped. The report does not follow the pane's live status: a stopped or archived pane keeps the turns it recorded, so the document keeps naming its source.

**Request.** `{ session_id, turn_id, entries }`.

| Field | Meaning |
|---|---|
| `turn_id` | The provider's identity for the turn, 1 to 256 bytes. The host records the id beside the turn, so appending the same id twice writes nothing: also for a turn of tools alone, and still after retention has dropped that turn's own rows. |
| `entries` | 1 to 127 entries, in the order they happened, holding at most 1 MiB of `text`, `args_preview` and `content` together. A tool entry records two events and every call records one more for the turn end, so the entry cap keeps one call under the stream a Client already drains. |

Append a turn once it has finished: every entry describes something already over, so the call has no way to say a tool is still running.

An entry is one of:

| Entry | Fields |
|---|---|
| `{ "kind": "user" }` | `text`, 1 to 64 KiB. The prompt that opened the turn, recorded as its `UserPromptSent` so a card shows the question before its answer. It must be the first entry; one later in the list is refused with `invalid_user_entry`. |
| `{ "kind": "agent" }` | `text`, 1 to 64 KiB, recorded as its own assistant message of the turn. Two agent entries therefore read back as two messages, not one run of text. |
| `{ "kind": "tool" }` | `id` and `name` (1 to 256 bytes each), plus optional `args_preview` (at most 16 KiB), `content` (at most 64 KiB) and `failed`. The call is recorded as finished, with `failed` choosing an error result. |

**Result.** `{ appended, last_seq }`. `appended` is false when the turn was already in the log, and `last_seq` is then 0; the call is safe to retry.

A turn is recorded whole or not at all: one call appends its entries and the turn end in a single transaction, so a Client folding the log never sees half a turn. Retention can later prune part of that turn; `sessions.last_turn.get` reports that with `truncated: true`. The recorded turn is what `sessions.last_turn.get` returns afterwards, and its committed events are published to every Client already streaming the session, so cards appear without a reconnect. A refused duplicate publishes nothing.

**Errors.** All carry a stable `data.kind`:

| `data.kind` | Meaning |
|---|---|
| `session_not_found` | No such session. |
| `worker_runtime` | The session runs a worker, which records its own transcript. |
| `handoff_pending` | The Terminal handoff is not settled; no turn was recorded. Retry after it finishes. |
| `plugin_not_declaring` | This plugin does not provide the session's agent, so it may not record its transcript. |
| `invalid_turn_id`, `invalid_entries`, `invalid_user_entry`, `invalid_text`, `invalid_tool`, `invalid_size` | A field is empty, too large or malformed, the entries hold more than 1 MiB together, or a user entry is not the first one; nothing was written. |
| `capability_missing` | The manifest lacks, or the user has not approved, `session.transcript.provide`. |

Every error above carries a `kind`. Two other failures do not: params that do not deserialize into a request, including an unknown entry kind or a field the request does not declare, are refused as `invalid_params` before validation runs, and a store or task failure is an internal error. Dispatch on `kind` only after checking `code`, or treat a missing `kind` as a failure worth retrying.

A prompt recorded as a `user` entry is the turn's question only. Sending input to a pane still needs the pane's own path (`sessions.message.send`).

## Plugin storage

A worker has a host-backed private key/value store, namespaced by its plugin id, that survives daemon and worker restarts (unlike the install directory, which an upgrade can replace). It needs no capability beyond `runtime.worker`, since a plugin can only reach its own namespace.

| Method | Params | Returns |
|---|---|---|
| `plugin.storage.get` | `{ key }` | `{ value }` (null if absent) |
| `plugin.storage.set` | `{ key, value }` | `{}` |
| `plugin.storage.cas` | `{ key, expected, value }` | `{ swapped, current }` |
| `plugin.storage.remove` | `{ key }` | `{ removed }` |

Quotas per plugin: 64 keys, 256-byte keys, 64 KiB values. `cas` (compare-and-swap) enables safe concurrent updates: the write applies only when the stored value equals `expected`.

## Suggested sessions

> **Availability:** the `[suggestions]` manifest block, the `suggestions.*` worker RPCs and the `/api/suggestions` routes are served by this host. The web dashboard and TUI workflows described below arrive with their own changes (#5599, #5600).

For using suggestions from the web dashboard and the TUI, see the [suggested sessions guide](guides/suggested-sessions.md).

A worker declares the criteria it publishes in a `[suggestions]` block:

```toml
[suggestions]
uses_agent = true                # optional; the provider runs an agent itself
[[suggestions.sources]]
criterion = "review_requested"   # stable key, matches each item's `criterion`
label = "Review requests"        # plural, user-facing
description = "Open PRs where your review is requested."
variables = ["pr_number", "repo"]   # `[a-z0-9_]+`, carried by every item
[[suggestions.sources]]
criterion = "ci_failed"
label = "Failing checks on your PRs"
default_enabled = false
```

Plugin [settings](#settings) whose key starts with `suggestion_` also show in Settings › Suggestions, in a "<plugin name> source settings" section unfolded even when `advanced = true`. They remain on the plugin's settings page and save to the same place.

`uses_agent` (default `false`) is informational: Settings shows that the provider spends the user's agent usage, and the host changes nothing. At least one source is required. Criteria are unique, non-empty and at most 256 bytes; labels are non-empty. The block grants no session authority: it needs only `runtime.worker`, not `session.create` or `session.prompt`.

| Method | Params | Result |
|---|---|---|
| `suggestions.sources` | `{}` | `{ sources: [{ criterion, enabled }] }` |
| `suggestions.set` | `{ items }` | `{ ok, accepted, dropped }` |
| `suggestions.error` | `{ message, fix?: { label, method } }` | `{ ok }` |
| `suggestions.checks.set` | `{ checks }` | `{ ok, stored }` |

Call `suggestions.sources` before discovering and skip every criterion that is not enabled. A source is enabled when the user's stored switch says so, else when its `default_enabled` (default `true`) does. The host sends the `suggestions.refresh` notification with `{ refresh_minutes }`, the user's refresh interval (5, 15, 30, 60 or 120; 15 until they choose); on it, discover again and call `suggestions.set` or `suggestions.error`. `refresh_minutes` is a hint for how often to discover on your own: refresh less often if your rate limits need it, never more often. The host re-sends `suggestions.refresh` when the user changes it, but not when a worker starts, so use 15 until the first one arrives.

An item is `{ id, title, reason, source_url, source_ref, preview, author?, project?, mapping_key?, criterion, stale?, variables, draft: { title, prompt }, previous_ids? }`. `variables` holds exactly the names the item's source declares. Clients may show `source_ref` as a short human-readable reference, cutting the text before a trailing `#…` first, so send a compact one such as `owner/repo#123`, not a URL; `source_url` is the link. `author` is the login of the item's author, such as a GitHub login; it requires `api_version >= 33`, and the TUI and web rows show it as "by <author>". `previous_ids` lists item IDs this item had before, in the same provider and profile, and requires `api_version >= 75`; on the first publish under a new ID, name the old ID there. For each previous ID, the host skips it when the same publication still lists it; otherwise it moves the item's dismissal, stale time, auto-start attempt and skip, primary Session link and Session attribution rows to the new ID. A row the new ID already has wins, and the old row is deleted, so repeating the same previous IDs moves nothing. For dismissals, the item's own dismissal and those of its previous IDs are ranked together: a permanent one wins, then one whose trigger matches the published item, then list order. The best is kept at the new ID and the rest are dropped. Treat `preview`, `author`, `variables` and `draft` as untrusted source content. `projects.list` returns the registered projects so a provider can map its own keys to a `project` name or path. A user's [mapping](#project-mappings) for `mapping_key` takes precedence over `project`.

`suggestions.set` fails with invalid-params, and publishes nothing, when:

- an item names an undeclared `criterion`, or its `variables` differ from the source's declaration;
- `source_url` is not an http(s) URL, or has an empty host, userinfo, percent-encoding in the host, or non-ASCII characters;
- `id`, `title` or `source_ref` is empty, `mapping_key` is present but empty, or an `id` repeats;
- `author` is present but empty, contains a control character, or the plugin's `api_version` is below 33;
- `previous_ids` has more than 32 IDs, an ID is empty or whitespace-only, is longer than 256 bytes or equals the item's own `id`, repeats within the publication, or the plugin's `api_version` is below 75;
- there are more than 500 items, or a string exceeds its bound (`id` and `mapping_key` 256 bytes, `title`, `author` and `draft.title` 512, `reason`, `source_url`, `source_ref` and each variable value 2 KiB, `preview` 16 KiB, `draft.prompt` 64 KiB, `project` 4 KiB).

After validation, items of a source that is not enabled are dropped and counted in `dropped`. `stale: true` marks an item whose source closed or changed; clients dim it and offer only Dismiss, and put the explanation in `reason`. Core drops a stale item, counted in `dropped`, at the first publish more than 24 hours after the one that first marked it stale, and keeps dropping it while the provider publishes it stale. Publishing it without `stale` starts it over. `suggestions.error` messages are limited to 4096 bytes.

Each `suggestions.set` replaces the provider's whole set, so an empty `items` clears it and an item left out disappears. `suggestions.error` records the failure on the provider and keeps the last published items; the next successful `suggestions.set` clears it. A user's dismissal is stored by provider and item `id` and never changes the source, so reuse an `id` only for the same suggestion unless the rename is named in `previous_ids`. A permanent dismissal (`scope: "item"`, the default) survives republishing. A trigger-scoped one (`scope: "trigger"`) hides only the occurrence published when the user dismissed it: the item stays hidden while it is republished unchanged and returns when a later publish changes what it shows or would start (`title`, `reason`, `preview`, `source_url`, `source_ref`, `variables`, `draft`). Changes to `author`, `project`, `mapping_key`, `criterion` or `stale` are not a new occurrence.

### Setup checks

A provider that cannot publish reports why with `suggestions.checks.set`, so the user sees what to fix instead of only a `suggestions.error` message. A check is `{ id, label, status, detail?, fix? }`, where `status` is `ok`, `warn` or `fail`, and `detail` and `fix` are plain display text the host never executes. Core never handles the credentials a check inspects.

Each call replaces the provider's whole list. It fails with invalid-params, and stores nothing, for more than 32 checks, an empty `id` or `label`, a repeated `id`, or a string over its bound (`id` 256 bytes, `label` 512, `detail` and `fix` 2 KiB). When the host sends the `suggestions.checks.run` notification (`{}`), run the checks again and call `suggestions.checks.set`. The host does not send it on its own.

### Suggestions API

Suggestions are stored per profile. The routes below list and act on them; only `POST /api/suggestions/start` and `start-batch` create sessions. Mutations return 403 `read_only` in read-only mode and are refused in CityHall mode; the `GET` routes below stay readable in both, and so does `POST /api/suggestions/prepare`, which mutates nothing (CityHall's "Start with changes" needs it, and `POST /api/sessions` is allowed there). `start` is refused. Item bodies name an item by `{ "provider_id", "id" }`, since an `id` is only unique within a provider.

| Route | Body | Result |
|---|---|---|
| `GET /api/suggestions` | none | `{ profile?, providers: [{ id, name, enabled, status, error?, updated_at?, refreshing, sources: [{ criterion, label, description, variables, enabled, preset, customized }], checks: [{ id, label, status, detail, fix }] }], items, prefs: { homepage, sidebar, refresh_minutes, show_source_ref, provider_order }, setup_offered }`; `setup_offered` says whether the host may offer suggested-session setup |
| `POST /api/suggestions/refresh` | none | `{ ok, notified }` |
| `POST /api/suggestions/checks/run` | none | `{ ok, notified }` |
| `POST /api/suggestions/push` | `{ title, prompt, reason?, project?, id?, pushed_by? }` | `{ ok, id }`; adds or replaces a built-in `builtin.agent` item. Used by `aoe suggest` and the `suggest_session` MCP tool |
| `POST /api/suggestions/dismiss` | `{ provider_id, id, scope?: "item" \| "trigger", trigger? }` | `{ ok }`; an omitted `scope` is `"item"`. When `scope` is `"trigger"` and `trigger` is sent, a value that no longer matches the stored occurrence fails with 409 `stale_suggestion` and stores nothing |
| `POST /api/suggestions/undismiss` | `{ provider_id, id }` | `{ ok }` |
| `PATCH /api/suggestions/sources` | `{ provider_id, criterion, enabled }` | `{ provider_id, criterion, enabled }` |
| `PATCH /api/suggestions/prefs` | any of `{ homepage, sidebar, refresh_minutes, show_source_ref, provider_order, provider_enabled }` | `{ ok }` |
| `GET /api/suggestions/presets` | none | `{ presets: [{ provider_id, criterion, customized, preset, defaults }] }`, one per declared source |
| `PUT /api/suggestions/presets` | `{ provider_id, criterion, preset }` | `{ provider_id, criterion, customized: true, preset, defaults }` |
| `DELETE /api/suggestions/presets?provider_id=&criterion=` | none | 204 |
| `PUT /api/suggestions/auto-start` | `{ provider_id, criterion, enabled, cap?, in_flight? }` | `{ provider_id, criterion, auto_start: { cap, in_flight } \| null }`; `cap` (per refresh) and `in_flight` (Sessions this kind auto started, running at once in one Project) are each 1 to 10, default 3; `builtin.agent` is refused with 400 |
| `POST /api/suggestions/start` | `{ provider_id, id, project?: { path }, approve_hooks?, review_fingerprint? }` | 201 `{ session_id, title }` |
| `POST /api/suggestions/start-batch` | `{ items: [{ provider_id, id }] }` (1 to 25) | 200 `{ results: [{ provider_id, id, status, body }] }`; each `status` and `body` is what `start` answers for that item |
| `POST /api/suggestions/fix` | `{ provider_id }` | `{ ok, notified }` |
| `POST /api/suggestions/prepare` | `{ provider_id, id }` | `{ title, initial_prompt, customized, source_ref, project, extra_projects, tool, view, yolo, sandbox, worktree }`; `view` is `structured` or `terminal` |
| `GET /api/suggestions/mappings` | none | `{ mappings: [{ provider_id, mapping_key, projects }] }` |
| `PUT /api/suggestions/mappings` | `{ provider_id, mapping_key, projects }` | `{ provider_id, mapping_key, projects }` |
| `DELETE /api/suggestions/mappings?provider_id=&mapping_key=` | none | `{ ok, deleted }` |
| `GET /api/suggestions/projects` | none | `{ projects: [{ name, path, origin }] }` |

Every route above except the `GET`s takes an optional `expected_profile`: a body field, or a query parameter on the two `DELETE` routes (`refresh` and `checks/run` take it in an optional JSON body; an empty body names none). It names the profile the caller selected its target under. When it is not the profile this Daemon serves, the route answers 409 `profile_mismatch` (also in the `AoE-Error-Code` header) and changes nothing, so a profile switch between selecting and sending cannot land the action on the new profile. Omitted, nothing is checked.

Providers are off until switched on. A provider with no stored switch is listed with `enabled: false`, so a client tells an installed but off provider from no provider (an empty `providers`); its items are not returned and `refresh` and `checks/run` do not notify its worker. `PATCH /api/suggestions/prefs` with `provider_enabled: { "<id>": true }` turns it on, and a switch stored earlier is kept as it was. Ordering a provider does not switch it on. Providers are listed in the user's `provider_order`; a provider never ordered follows, sorted by id. `prefs` defaults to `{ homepage: true, sidebar: false, refresh_minutes: 15, show_source_ref: true, provider_order: [] }` and is per profile. `show_source_ref` makes the web and TUI suggestion rows show each item's `source_ref`. `PATCH /api/suggestions/prefs` is partial: `refresh_minutes` is one of 5, 15, 30, 60 or 120, `provider_order` must list every provider exactly once, and `provider_enabled` maps provider ids to booleans. Other values fail with 400 `validation_failed`, and nothing is stored. `refresh_minutes` is a hint for plugins; core does not schedule refreshes yet. The route is denied in read-only (403 `read_only`) and CityHall mode.

`suggestions.error` may carry a `fix`: a `label` (non-empty, at most 64 bytes) shown on a button beside the error, and a `method` named `suggestions.fix.<name>` (at most 64 bytes, `a-z 0-9 . _ -`). Anything else fails with invalid params and stores nothing. `POST /api/suggestions/fix` sends that method, with `{}`, to the provider's worker as a notification; clients never choose the method, and the route fails with 400 `validation_failed` when the provider has no fix. The worker should open its own fix flow and publish again afterwards. The fix is dropped on the provider's next `suggestions.set` or `suggestions.error`. `GET /api/suggestions` lists `uses_agent: true` and `fix: { label }` (error only) on a provider; the method is never exposed. The route is denied in read-only (403 `read_only`) and CityHall mode.

A provider's `status` is `pending` before its first publish, `ok`, or `error`. Uninstalling a plugin, or updating it to a build whose `[suggestions]` block differs, clears its items, checks and status so it is `pending` again until its next publish; source switches, dismissals, presets, mappings and Session links are kept. Each item is the published item plus `provider_id`, `dismissed`, `trigger` (the occurrence's hash, echoed on a trigger-scoped dismissal), and, while dismissed, `dismissal`: `"item"` for a permanent dismissal or `"trigger"` for one that ends when the item's content changes; dismissed items are still returned. Items of a disabled source or provider are hidden, and `refresh` skips a disabled provider. `updated_at` is Unix seconds of the provider's last report. `refresh`, a `sources` change and a `refresh_minutes` change send `suggestions.refresh` to the affected workers.

`refreshing` is true while a refresh the host requested is unanswered, for at most two minutes, and is not stored. Each item has `resolved_project: { name, path }`, or `null`, the registered project a [mapping](#project-mappings) or the unambiguous `project` hint resolves to; group by `path`, never by the provider's `project` text.

`POST /api/sessions` accepts an optional `suggestion: { provider_id, id }`, stored on the session. An item carries `started_session: { id, title, status, archived, created_at, started_via, initial_prompt }` for its primary Session while that Session exists and is not trashed; archiving keeps it. `started_via` is `start` for a Session made by `POST /api/suggestions/start` (the preset's own prompt, agent and project) and `wizard` for one made by `POST /api/sessions` with a `suggestion` ("Start with changes"); a link recorded before the field existed reads as `wizard`. `initial_prompt` is the exact prompt a `start` sent, kept with the link so a preset edited later cannot change it; it is `null` for `wizard`, for a `start` that sent no prompt, and for a link recorded before the field existed. It comes from the [primary link](#suggestions-api) below, so a session that merely carries the `suggestion` but lost the claim does not show. Each item also carries `start: { agent, view, worktree, sandbox, yolo, prompt?, project? }`, what `start` would create with. `yolo` says the Session will auto-approve every tool call, so a client showing what Start creates should show it. `prompt` is the `initial_prompt` it would send (the preset's template expanded as below, else the provider's `draft.prompt`); it is omitted when the expansion is over the limit, where `start` fails. Each source carries its effective `preset` and `customized`. Clients omit `suggestion` to start another session without linking it.

`prepare` resolves settings through the normal repo and profile config. `project` is `{ name, path }` or `null`, resolved in this order: the user's mapping for the item's `mapping_key`, then the item's `project` hint (exactly one registered project by name or exact path), else `null`; an item is never given a scratch project.

A preset is stored per profile and criterion: `{ agent, view: "structured" | "terminal", worktree, sandbox, yolo, prompt }`. Without a stored one (`customized: false`) a kind follows `defaults`: the profile's new-session settings, with the plugin's own prompt (`prompt: null`). `prepare` and `start` take `agent`, `view`, `worktree`, `sandbox` and `yolo` from the preset, and `customized` says whether one is stored. While [`sandbox.required`](guides/sandbox.md#requiring-a-sandbox) is on they report and start with `sandbox: true` whatever the preset says; the stored preset keeps its value. A non-null `prompt` is a template that replaces the provider's `draft.prompt` in `initial_prompt`, nowhere else. `{name}` expands to the item's variable of that name, scanning left to right (`{a{pr_number}}` becomes `{a42}`); unknown names and stray braces stay as typed, and expanded values are never scanned again. An empty or blank prompt gives an empty `initial_prompt`, so a client must then omit it when creating the session, which rejects a blank one. A prompt and its expansion are each limited to 64 KiB; `prepare` and `start` fail with 400 `validation_failed` when the expansion is longer. `PUT` replaces the whole preset and checks that the agent exists. `DELETE` resets the kind and checks neither provider nor criterion, so a preset of a disabled plugin can still be reset, and resetting an absent one succeeds. `GET` and `PUT /presets` list `project_overrides`: the preset fields (`agent`, `view`, `worktree`, `sandbox`, `yolo`) whose default differs in at least one registered Project, because Start resolves defaults per Project (repo config and the Project's worktree and sandbox overrides). `defaults` is the profile's; an editor should mark those fields rather than claim one value.

`POST /api/suggestions/start` creates the Session from the item's kind preset and Project, in the profile the daemon serves. CityHall mode refuses the route. `project` first links the item's repo (its `mapping_key`) to that registered Project: it becomes the primary, the repo's other mapped Projects stay behind it, up to the 16-Project mapping cap (any no longer registered are dropped), and the link stays if the start then fails. Repository hooks are a security gate: when the Project's hooks or MCP servers are not yet approved, nothing is created and the answer is 409 `hooks_need_trust` with `{ commands: { on_create, on_launch, on_destroy }, needs_mcp_trust, mcp_summaries, review_fingerprint }`; `mcp_summaries` are the redacted one-line summaries of the repo's MCP servers. Repeat the call with `approve_hooks: true` and that `review_fingerprint` to approve and start in one step; a configuration that changed since the review is refused with 409 `trust_changed`, and `approve_hooks` without a fingerprint is 400 `validation_failed`. The answer is 201 once the Session exists, like `POST /api/sessions`. A failure answers 422 `start_failed` with `{ reason, hint, retryable }`, and 400 `no_project` (`hint: "link_project"`) when the repo is not linked to a Project. `POST /api/suggestions/start-batch` runs that start for each listed item, a few at once, answering each in request order and never approving a hooks review, so one item's refusal (a hooks review, no Project, a failure) never stops the rest; CityHall mode refuses it too.

An item has one primary Session. The first create that carries `suggestion` (`start`, or `POST /api/sessions` from "Start with changes") claims it under the new Session's id, allocated before the create; a second gets 409 `already_started` with `{ session_id }`, the winner's id, which may still be provisioning. `session_id` is omitted when the caller cannot see that Session (CityHall does not see terminal Sessions or one still being created). A claim holds while its start is in flight, however long the create runs. One left by a crash is settled by the next start if its Session was persisted, and taken over if not. A failed create, even one whose client disconnected, frees the claim, so Try again works. Trashing the Session frees it; archiving keeps it. A create without `suggestion` ("Start another") takes no link.

Errors: 404 `unknown_provider` (no active plugin provides suggestions under that id), 409 `stale_suggestion` (the item is no longer published, its source is disabled, or its source closed it; `prepare` and `start` answer all three the same way), 400 `validation_failed` (`criterion` not declared by the provider, an unknown preset agent, or a prompt or its expansion over 64 KiB), 403 `read_only`.

The TUI shows suggestions in Home's preview pane and starts them with `start`, or with `prepare` and the new-session dialog for "Start with changes"; it shows each item's `preview` and `start.prompt` as plain text and sends the snapshot's `profile` as `expected_profile` on each suggestions request it posts. Keys and layout are in the [guide's TUI section](guides/suggested-sessions.md#tui).

### Project mappings

An item may carry an opaque `mapping_key` (a repository, a team). Core stores, per profile, an ordered list of registered project paths for each `(provider_id, mapping_key)`; the first is the primary project and the rest come back as `extra_projects`. A mapping whose primary path no longer names exactly one registered project is ignored and the hint applies instead; stale extras are dropped, and an extra is never promoted. `GET` returns the stored paths as they are, including mappings of providers that are no longer active, and `DELETE` removes them; both stay allowed so stale rows can be repaired (`DELETE` is refused in CityHall mode).

`GET /api/suggestions/projects` lists the registered projects of the suggestions profile, the ones a mapping may name. `origin` is the `owner/repo` of the project's git `origin` remote, case as written, or `null` when the project is not a repository, has no `origin`, or the URL is not a hosted `owner/repo`. The host is not checked. Clients use it to propose mappings; it changes nothing.

`PUT` replaces the list. `projects` holds 1 to 16 distinct registered projects, each named by its path, and is stored as the registered paths. Errors: 404 `unknown_provider`, 400 `validation_failed` (empty or oversized key, bad list, a path that is not exactly one registered project), 403 `read_only`. Mutations are refused in CityHall mode.

### Suggestions host API (`api_version >= 75`)

A consumer plugin (for example a replacement Suggested Sessions UI) uses these
worker RPCs to read and act on suggestions through the host. It needs only
`runtime.worker` and the two capabilities below; a provider's `[suggestions]`
block is not required. Every method acts on the profile the Daemon serves and
rejects unknown params fields. An optional `expected_profile` is checked against
the served profile, as the HTTP routes do: a mismatch is refused with
`profile_mismatch`.

| Method | Capability | Params | Result |
|---|---|---|---|
| `suggestions.get` | `suggestions.read` | `{}` | The `GET /api/suggestions` snapshot plus `links: [{ provider_id, item_id, session_id, started_via, started_prompt }]` (CityHall hides links of terminal Sessions) and `mappings: [{ provider_id, mapping_key, projects }]` |
| `suggestions.projects` | `suggestions.read` | `{}` | `{ projects: [{ name, path, origin }] }`, the registered projects and their git origin slug for mappings |
| `suggestions.prepare` | `suggestions.read` | `{ provider_id, id }` | The wizard prefill, as `POST /api/suggestions/prepare` |
| `suggestions.refresh` | `suggestions.write` | `{ provider_id? }` | `{ ok, notified }`; asks all enabled providers, or one, to refresh |
| `suggestions.checks.run` | `suggestions.write` | `{}` | `{ ok, notified }` |
| `suggestions.fix` | `suggestions.write` | `{ provider_id }` | `{ ok, notified }`; runs the provider's stored fix |
| `suggestions.dismiss` | `suggestions.write` | `{ provider_id, id, scope?, trigger? }` | `{ ok }`; `scope` is `item` (default) or `trigger` |
| `suggestions.restore` | `suggestions.write` | `{ provider_id, id }` | `{ ok }` |
| `suggestions.source.set` | `suggestions.write` | `{ provider_id, criterion, enabled }` | `{ provider_id, criterion, enabled }`; notifies the provider to refresh |
| `suggestions.prefs.set` | `suggestions.write` | Any of `{ homepage, sidebar, refresh_minutes, show_source_ref, provider_order, provider_enabled }` | `{ ok }`; notifies providers when `refresh_minutes` changes |
| `suggestions.preset.set` | `suggestions.write` (+ `session.prompt` for a non-null `preset.prompt`) | `{ provider_id, criterion, preset }` | `{ provider_id, criterion, customized: true, preset, defaults, project_overrides }` |
| `suggestions.preset.reset` | `suggestions.write` | `{ provider_id, criterion }` | `{}` |
| `suggestions.mapping.set` | `suggestions.write` | `{ provider_id, mapping_key, projects }` | `{ provider_id, mapping_key, projects }` |
| `suggestions.mapping.delete` | `suggestions.write` | `{ provider_id, mapping_key }` | `{ ok, deleted }` |
| `suggestions.start` | `suggestions.write` (+ `session.unattended` for a YOLO start, + `session.prompt` when the start sends a non-empty initial prompt, preset or draft) | `{ provider_id, id, project?: { path } }` | `{ session_id, title }`; creates the Session as `POST /api/suggestions/start` does |

Values, defaults and validation match the [Suggestions API](#suggestions-api)
routes. The host owns creation, profile checks and the hooks trust gate: a
plugin cannot pre-approve repository hooks or confirm trust. Only the user
approves hooks, in AoE: a worker call that sends `approve_hooks` or
`review_fingerprint` is refused with `-32001` and `data.kind =
"hooks_user_approval"`, and starting on an untrusted repository answers
`hooks_need_trust` until the user approves the review. A start that runs the
agent in YOLO mode (the preset sets `yolo`, or the agent always runs in YOLO
mode) also needs `session.unattended`; without it the call is refused with
`-32002` and `data.kind = "unattended_grant_required"`. A preset that supplies
its own `prompt` needs `session.prompt`; without it the call is refused with
`-32002` and `data.kind = "prompt_grant_required"` (and `preset.set` refuses to
store such a preset).

Write methods are refused with JSON-RPC `-32001` and `data.kind` `read_only` in
read-only mode and `cityhall_mode` in CityHall mode. `suggestions.get`,
`suggestions.projects` and `suggestions.prepare` stay readable in both.

Handler errors carry a JSON-RPC code that follows the HTTP error kind, and
`data.kind` with the same stable name the HTTP route uses, plus its extra
fields. Parameter errors (`-32602`) and internal errors (`-32603`) may have no
`data`. For example, `hooks_need_trust` is `-32005` with `data.kind =
"hooks_need_trust"`, `commands`, `needs_mcp_trust`, `mcp_summaries` and
`review_fingerprint`; have the user approve the repository hooks in AoE, then
retry the start. `already_started` is `-32003` with `data.session_id` when the
caller may see it; `no_project` is `-32602` with `data.hint = "link_project"`;
`start_failed` is `-32005` with `data.reason`, `data.hint` and
`data.retryable`; `stale_suggestion` and `profile_mismatch` are `-32003`;
`validation_failed` and `unknown_provider` are `-32602`; a missing
`suggestions.read` or `suggestions.write` grant is `-32001` with
`data.kind = "capability_missing"`.

## UI slots

Declares the host-rendered slots the worker pushes state into via the `ui.state.set` host RPC, and the plugin's pages.

```toml
[[ui]]
slot = "pane"
id = "my_pane"
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `slot` | string | yes | One of the slot names below. Unknown slots are rejected. |
| `id` | string | no | Addressing id for `(slot, id)` state pushes. Required to be non-empty when a command `action` targets it. |
| `title` | string | page only | Page name shown in the dashboard. Required on a `page`. |
| `icon` | string | no | Page only. A [lucide](https://lucide.dev/icons/) kebab-case icon name. |
| `entry` | string | page only | Plugin-relative path to the page's `.html` file. Required on a `page`. See [Pages](#pages). |
| `files` | string | no | Page only; requires `api_version >= 63`. Plugin-relative folder whose scripts, styles, images and fonts the page may load. See [Page files](#page-files). |
| `web_images` | bool | no | Page only; requires `api_version >= 64`. The page may load `https:` images while its plugin is featured. See [Web images](#web-images). |
| `deep_link` | bool | no | Page only; requires `api_version >= 20`. Opts the page in to receive the `?link=` value of its dashboard URL. See [Deep links](#deep-links). |
| `search` | string | no | Page only; requires `api_version >= 75`, `deep_link = true` and the `search.provide` capability. The [`provider_calls`](#provider-calls-api_version--30) name that answers a search in the command palette. See [Search in the command palette](#search-in-the-command-palette). |
| `placement` | string | no | Page only. `"header"` (default) or `"sidebar"`, which requires `api_version >= 41`. Where the page is listed, and how the open page is framed. See [Pages](#pages). |
| `split_view` | bool | no | Page only; requires `api_version >= 43`. On a wide screen, `openSession` shows the session in a pane below the page or beside it, as the viewer chooses, until the viewer closes it. See [Page bridge](#page-bridge). |
| `visible_when` | string | no | Page only; requires `api_version >= 50`. The key of one of this plugin's `bool` settings. While it is off, the dashboard leaves the page out of its lists. See [Pages](#pages). |
| `terminal` | array of strings | no | Page only; requires `api_version >= 61` and the `process.spawn` capability. The program and arguments of the page's terminal view. See [Terminal view](#terminal-view). |
| `lazy` | bool | no | Pane only; requires `api_version >= 29`. The pane's content is rendered by the worker when the pane is opened instead of being pushed. See [Lazy panes](#lazy-panes). |

| Slot | Scope | Renders |
|---|---|---|
| `status-bar` | global | A segment in the dashboard status bar; on the web, a TopBar badge that moves into a "+N" popover when the header is too narrow. |
| `header-start` | global | A chip beside the logo in the dashboard top bar, hidden below the `md` breakpoint and on the compact sidebar rail (requires `api_version >= 17`). |
| `card` | global | A card on the dashboard overview. |
| `sort-key` | global | A named sort option over a `row-column` value. |
| `filter-facet` | global | A named filter over a `row-column` value, shown as a section of the sidebar's [Filter menu](guides/web/dashboard.md). |
| `row-badge` | per-session | A badge on the session row. |
| `row-column` | per-session | A text column on the session row. |
| `detail-badge` | per-session | A badge in the session detail view. |
| `pane` | per-session | A dockable tool-window pane (requires `api_version >= 3`). See [Pane payload](#pane-payload). |
| `home-pane` | global | A host-wide docked pane on the dashboard overview, above Suggested sessions and plugin cards, and in the structured-view pane overlay, carrying the same block vocabulary as `pane` but session-less (requires `api_version >= 13`). Several plugins' home panes stack in snapshot order. |
| `composer-status` | per-session | A read-only badge in the ACP composer footer beside the context hint, web only (requires `api_version >= 25`). |
| `composer-action` | per-session | A button beside the ACP composer controls (requires `api_version >= 8`). |
| `page` | global | A full dashboard view rendered from a plugin HTML file (requires `api_version >= 16`). Optional pushed state is opaque to the host. See [Pages](#pages). |
| `notification` | n/a | A transient notification pushed via `ui.notify`; gated by the `notifications` capability, not a slot declaration. |

### Terminal view

`terminal = [".aoe-build/bin/board", "--all"]` on a page names a program that shows the page in a terminal. The first entry is a path inside the plugin's folder, symlinks resolved; the rest are passed as they are. Every entry is printable ASCII, at most 512 characters. Installing or updating shows the command before approval, and an update that changes the manifest asks again.

The program runs on the host as the user, without a sandbox, in its own tmux session, starting in the user's home folder. `POST /api/plugins/{id}/pages/{page_id}/terminal` starts it, or returns the one already running: there is one per page, and it is not an aoe session. With `"restart": true` in the body it ends a running one first. It keeps running when nobody looks at it and through a plugin update, so a program that holds unsent text decides itself when to start its new version. A view started while an update lands can run the new program with the old arguments once, so a new version must still accept them. It is stopped when the plugin is turned off, loses its approval or is removed, or when an update drops the page's `terminal`.

The terminal app lists such a page in a row of its own above the sessions, marked ⊞, with the page's `title` and, as in the dashboard, the `aoe.count` it pushed. `visible_when` hides the row too. Enter or a click opens the view in the preview and sends it the keys, Tab attaches to it full-screen, and the row's menu also opens the page in the browser or restarts the program. Selecting the row starts nothing. A plugin that needs approval keeps a dim row, and the row says "stopped" once the program ended or the worker used up its restarts.

#### Links to a terminal view

When the user opens a [search result](#search-in-the-command-palette) in the terminal view of a page with `deep_link = true`, the host opens the view and then sends the worker the request `plugin.page.terminal_link` (from `api_version` 75 on) with `{ "page_id", "link" }`. An open that fails sends nothing. Answer `{}` within 2 seconds; the start of a worker counts too. Answer `{}` also for a link you don't know, and let the program show its start page. Without an answer, or with an error, the view stays open and the user is asked to choose the result again if it doesn't show. Later versions can read fields of the answer and add params, so ignore params you don't know.

The program does not get the link itself. It asks the worker for it, for example with a [provider call](#provider-calls-api_version--30) of the plugin's own, through `aoe plugin call`. Let it ask when it starts and again while it runs: it can start before the link is there, and does not start again for the next one. In the worker, keep the newest link until a program has it, and at most for a minute, so that a later open without a link doesn't show it.

### Pages

```toml
[[ui]]
slot = "page"
id = "board"
title = "Board"
icon = "kanban"
entry = "dist/board.html"
```

A page `id` uses only letters, digits, `-` and `_`, and is unique among the plugin's pages. `entry` follows the [screenshot path rules](#screenshots) with an `.html` extension and must resolve inside the plugin directory. A plugin may declare several pages.

The entry must be one self-contained file, unless the page declares a [`files` folder](#page-files): inline every script and style, and embed images, video and audio as `data:` or `blob:` URLs. The host serves the entry at `GET /api/plugins/{id}/pages/{page_id}` for an active plugin. The browser may keep a copy, but asks the host on every opening and loads the file again when it or its policy has changed; with a one-time `ticket` in the address it keeps none. Its policy sandboxes the document (`sandbox allow-scripts allow-downloads`, plus the [link tokens](#web-links) with `browser_open`), so it gets an opaque origin even when the URL is opened directly, runs the inline script and style and `data:`/`blob:` images, video and audio, and blocks every other resource load, connection and form submission, except the [web images](#web-images) of a featured plugin. On a click, the page may show a video or any other element full screen; older hosts refuse it, so check `document.fullscreenEnabled`. A script tag whose src is `/plugin-page-bridge.js`, quoted or not, is replaced with the script when the page is served, so the opaque document does not fetch the host. Load it to forward touches, host shortcuts, and focus. Schema 44 adds those hints. Do not raise `api_version` only to load the script. Set it to 44 when the plugin requires a host that accepts them. As a second layer, the URL refuses any query string but the host's own one-time `ticket` and any request whose `Sec-Fetch-Dest` is present and not `iframe`, and only the dashboard may frame it. Browsers send `Sec-Fetch-Dest` only over HTTPS or to localhost, so a dashboard reached over plain HTTP by LAN IP relies on the sandbox alone.

The dashboard opens a page at `/plugins/{id}/{page_id}`, from its TopBar button (with the `status-bar` badges, collapsed into a "+N" popover when the header is too narrow), its row above Settings at the bottom of the sidebar when `placement = "sidebar"` (in the TopBar instead while the sidebar is hidden), its row in the session drawer on a phone, or the command palette, in an iframe with the same sandbox and nothing else. A sidebar page opens inside the session layout with the sidebar and no Back button, and a header page takes the full width with Back. While an on-screen keyboard is open, the iframe ends where the keyboard starts, unless a session is open below the page. The page cannot read dashboard storage or cookies, call the API, submit forms or navigate the dashboard; the bridge is its only sanctioned data path. A page navigating its own frame with data in the URL is not blocked in every browser, an accepted residual channel ([ADR 0005](adr/0005-plugin-pages-for-the-session-board.md)). A page opens windows only with `browser_open`, see [Web links](#web-links). On a click it can write to the clipboard with `navigator.clipboard.writeText`, over HTTPS or on localhost; older hosts refuse that in Chrome, and plain HTTP has no such API, so keep `document.execCommand("copy")` as a fallback. aoe gives it no leave to read the clipboard. It can save a file by clicking an `<a download>` on a `blob:` URL. Do not use a `data:` URL for it: Firefox then saves nothing, and Safari also closes the page as reloaded. `allow-downloads` does not require a user gesture, so a page can also start a download from script; the browser's own download protections apply and vary by browser, and Safari can block a download started after an `await`. Start downloads from a click handler. `api_version` 18 allows downloads, but before v1.32.0 Firefox and Safari still save nothing and Safari closes the page as reloaded; a plugin that needs them there sets `aoe_version = ">=1.32.0"`. A page that reloads itself loses its connection to the dashboard and can lose its authentication too; after an update it can ask for its new version with [`reload`](#page-updates) instead.

With `visible_when` set, the page is listed only while that setting is on: otherwise it is missing from the sidebar, the TopBar, the phone drawer and the command palette, and a direct link still opens it. A change shows on the dashboard's next poll, with no reload or restart. The host reads the global value, the same for every profile; a setting never changed uses its declared `default`, or off without one. A `per_project` override is ignored, since pages are not tied to a project. `GET /api/plugins/ui-state` still lists the page, with `hidden: true`.

```toml
[[settings]]
key = "show_board"
label = "Board"
type = "bool"
default = true

[[ui]]
slot = "page"
id = "board"
title = "Board"
entry = "dist/board.html"
visible_when = "show_board"
```

A worker may push state for a page with `ui.state.set` (`slot = "page"`, `id` = the page id, no `session_id`). The payload is any JSON object up to 64 KiB, stored unvalidated; `ui.state.remove` clears it. It appears in `GET /api/plugins/ui-state` as a global entry, `{ "plugin_id", "slot": "page", "id", "payload" }`, which the page reads through `plugins.uiState`.

The top-level key `aoe` of that payload is reserved for AoE, the only part of it that AoE reads. `"aoe": { "count": 7, "label": "7 need you" }` shows a count on the page's sidebar row, its row in a phone's session drawer and its TopBar button, also while the page is closed. `count` is a whole number; 0 shows nothing, and over 99 shows "99+". Count only what waits for the user: the row is drawn in the waiting colour while the count is above 0, and a phone's **☰** adds it to the sessions that need you. List in `sessions` the ids of the sessions your page speaks for (`"sessions": ["a1b2"]`), also with a `count` of 0: **☰** leaves them out, so that they do not count beside your page. The counts of several pages are added up as they are. `label`, up to 80 characters, joins the page's title in the tooltip and accessible name ("Desks, 7 need you"); the number when left out. A malformed `aoe` is ignored.

#### Page files

With `files` (`api_version >= 63`), a page can load parts of itself when it needs them, and the browser keeps them:

```toml
api_version = 63

[[ui]]
slot = "page"
id = "board"
title = "Board"
entry = "dist/board.html"
files = "dist/board"
```

In the entry, write the folder as `/plugin-page-files/`; aoe puts the real address in its place. Between the files use relative addresses, also in `import()` and `url()`:

```html
<link rel="stylesheet" href="/plugin-page-files/board.css">
<script type="module" src="/plugin-page-files/board.js"></script>
```

- Served are `.js`, `.mjs`, `.css`, `.svg`, `.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`, `.avif`, `.woff` and `.woff2`, at most 2,000 files and 64 MiB, in a folder of at most 10,000 entries with all subfolders and other files. Links and `.git` folders are skipped. An install or update whose folder breaks these limits, is missing or is a link fails. Load everything else through the [bridge](#page-bridge).
- The address has a key, since the page's document cannot sign in. Whoever has it can read these files, so put no secrets in the folder. It works until the plugin changes, is turned off or uninstalled, or the Daemon restarts.
- A page that stays open after that can no longer load its other parts. When an `import()` fails, ask for a [`reload`](#page-updates).
- aoe lists the folder once, when a page first needs it, or for a page with [web images](#web-images) when it loads its plugins. A file that changes or appears later is not served until aoe loads its plugins again.
- The files do not load when the dashboard is opened at an IPv6 address, or through a proxy that replaces the `Host` header.

#### Web links

A page whose plugin declares `browser_open` also gets `allow-popups allow-popups-to-escape-sandbox`, in the frame and in its policy. A plain link then opens a normal tab from the user's own click:

```html
<a href="https://example.org/docs" target="_blank" rel="noopener noreferrer">docs</a>
```

Do this when `context` has `webLinks: true`. An older host omits the field and blocks the link: there, call [`openUrl`](#page-bridge) for a web address, which needs schema 45, and [`openSession`](#page-bridge) for a session. Prefer the link: Safari forgets the click on its way over the bridge, so `openUrl` shows a toast there instead of opening the tab. Keep `rel="noopener"`, or the opened site can reach the page. aoe checks a link's address only in `openUrl`: a plain link can also start another app on a click, with an address like `vscode:`, so let only `http:` and `https:` through when the address is not your own. A link to `/session/<id>` opens that session's page in a new tab the same way.

#### Web images

A page with `web_images = true` (`api_version >= 64`) may load images from any `https:` address while its plugin is featured: the installed files are a release that this aoe pins. The automatic pin PR for a release that asks waits for a review in aoe's repository. A pinned release that does not ask gets none. Neither does a page whose entry or `files` folder is in the build output `.aoe-build` or a `.git` folder, in any case, which the pin does not cover. `context` then has `webImages: true`. A page file changed in place loses this until aoe loads its plugins again. Without it, also for a development install, such an image is refused, so show a link or its text instead.

The image's server learns the viewer's IP address and when they looked; it gets no `Referer`. So an image in someone else's text tells its author when it was viewed: whether to load those unasked is the plugin's decision. Never put session data in an address.

#### Page bridge

The page opens the bridge by posting `ready` to `parent` with target origin `"*"`, since its origin is opaque, transferring one end of a `MessageChannel` and passing `params: { "nonce" }` set to its URL fragment without the `#`. The dashboard frames each opening with a fresh nonce there, so a document the page navigates to cannot open the bridge in its place. Every later reply and push travels over that channel, and so does every request but the `speech.*` calls, so nothing reaches a document that replaces the page. The dashboard accepts one `ready` per frame and ignores any other message on the window, except the `speech.*` calls that its page script below sends there, with a nonce from the channel. Every message carries `aoeBridge: 1`, the bridge version.

A request is `{ "aoeBridge": 1, "id", "method", "params"? }`, where `id` is a number or a string of at most 128 characters and `params` an object. The reply echoes the `id` with either `result` or `error: { "code", "message" }`. The dashboard drops, without replying, any message that is not an object, has another version, or has a malformed `id`, `method` or `params`. An `input.*` message may leave out its `id`: the dashboard applies it and sends no reply. The bridge script sends its hints this way, so they never mix with the page's own requests.

| Method | Params | Requires | Result |
|---|---|---|---|
| `ready` | `{ "nonce" }` | none | `null`, then the `context` and `theme` pushes |
| `sessions.list` | none | `session.read` | The sessions, in the rows a worker's [`sessions.list`](#session-listing) returns |
| `plugins.uiState` | none | `session.read` | The `GET /api/plugins/ui-state` body, including other plugins' entries; their pages come without `hidden`. The dashboard shows the same answer, so a page that reads after an action also updates its `aoe.count` |
| `action` | `{ "method", "params"?, "sessionId"? }` | not read-only or CityHall | `{ "baselineRevision" }`; the call goes to this plugin's own worker, as a [pane action](#pane-actions) does |
| `request` | `{ "name", "params"? }` | not read-only or CityHall | The worker's reply. Calls `name`, one of this plugin's [`provider_calls`](#provider-calls-api_version--30), with `params`, an object, under the time and size limits declared there. Use it for what is too large for a page's pushed state, such as pictures. A page can have 4 requests running; a fifth is refused with `busy`, so send it again after a reply. Closing the page does not stop a running call. An older host answers `unknown_method` |
| `openSession` | `{ "id", "newTab"? }` | none | `null`; the dashboard navigates to the session, or, on a page that declares `split_view` and in a wide enough window, shows it in the split pane with its side panels, opening the pane or replacing its session. With `newTab: true` (a boolean; anything else is `invalid_params`) it opens the session's normal page, `/session/<id>`, in a new browser tab instead, split view or not, and leaves the page where it is. The browser may block the new tab unless the call follows a user click in the page, so send it from the click handler; a plugin can't tell if it was blocked. Safari always blocks it, so use a [web link](#web-links) where `context` has `webLinks: true`. An older host ignores `newTab` |
| `openUrl` | `{ "url" }` | `browser_open` | `{ "opened" }`. Opens an absolute `http`/`https` `url` in a new browser tab, as the URL parser reads it (`https:example.org` opens `https://example.org/`); anything else, a relative path or a URL on the dashboard's own origin included (use `openSession` for dashboard routes), is `invalid_params`. The dashboard opens the tab itself, so the page never gets a window handle. Allowed read-only and in CityHall mode. Send it from the page's click handler: when the browser blocks the tab, the dashboard shows a click-to-open toast for the same URL instead and the result is `{ "opened": false }`. Needs a host with schema 45 or newer, whatever the manifest's `api_version`; an older host answers `unknown_method`, which a page can feature-detect |
| `session.archive` | `{ "id" }` | `session.read` and `session.write`, not read-only or CityHall | `null`; archives the session and stops its pane |
| `session.trash` | `{ "id" }` | `session.read` and `session.write`, not read-only or CityHall | `null`; moves the session to the trash and stops its pane |
| `session.contextMenu` | `{ "id", "x", "y", "items"? }` | `session.read` | The picked item's `id`, or `null`. Opens the sidebar's session menu at frame coordinates `x`, `y`, clamped to the frame; every action in it is the user's own and follows the dashboard's modes, and it ignores clicks for 300 ms after opening so a page cannot time one onto an item. `items`, at most 20 `{ "id", "label" }`, are appended to the menu under the page's title. Resolves when the menu closes |
| `header.tabs` | `{ "tabs", "selected" }` | none | `null`; draws the page's tabs in the dashboard header in place of its title. See [Header tabs](#header-tabs). An older host answers `unknown_method` |
| `reload` | none | none | `null`. Loads the page's new version, see [Page updates](#page-updates). Allowed read-only. An older host answers `unknown_method` |
| `speech.start` | `{ "hints"?, "send"? }` | `speech.input`, not read-only or CityHall | `{ "id" }`. Records for this page, see [Dictation](#dictation). `hints` are up to 100 words to expect, each up to 200 characters; the first 50 characters of each count, and about 1,000 in all. `busy` while the page, or a text field of the dashboard, already records, or while the form for a Speech server is open. `send: true` adds the arrow that stops and sends |
| `speech.place` | `{ "id", "strip" }` | `speech.input`, not read-only or CityHall | `null`. Says where the row goes: `strip` is `{ "x", "y", "width", "height" }` in the frame's pixels, or `null` |
| `speech.stop`, `speech.cancel` | `{ "id" }` | `speech.input`, not read-only or CityHall | `null`. Ends the recording and asks for its final text, or ends it without one |
| `input.touch` | `{ "phase", "x", "y", "time", "roomLeft", "roomRight", "selection" }` | none | `null`. A hint. `phase` is `start`, `move`, `end`, or `cancel`. `x` and `y` are finite CSS pixels in the iframe. The host clamps them to the frame. `time` is the touch event's `timeStamp`, so a late message does not change the speed of a swipe. Only a sidebar page runs them through the drawer tracker. `roomLeft` and `roomRight` mean a horizontal scroller under the touch can still move that way. `selection` is true when the page has a range selection. A `cancel` sample aborts the sidebar drag. The bridge sends one for a `touchcancel`, a second finger, or the frame closing |
| `input.key` | `{ "key", "code", "meta", "ctrl", "alt", "shift", "repeat", "typing" }` | none | `null`. A hint for a chord the host already treats as a shortcut. The host ignores it unless this frame is focused, then matches it again and runs its own action. `typing` is true when the page target is an input, textarea, select, contenteditable, or inside `[data-no-bare-shortcuts]` |
| `input.focus` | `{ "keyboard" }` | none | `null`. `keyboard` is true when the focused element would raise a soft keyboard |

Error codes: `unknown_method`, `invalid_params` (also an `id` that `sessions.list` does not return), `capability_denied` (the plugin does not declare the required capability), `read_only`, `cityhall_mode`, `busy` (too many `request` calls running), and `failed` (the dashboard's request failed; for `request`, `message` gives the reason, such as a timeout or a name the manifest does not list). An `action` result only acknowledges delivery; its effect arrives in `plugins.uiState` once the worker updates its state.

The dashboard pushes `{ "aoeBridge": 1, "event", "data" }` messages, with no `id`:

- `context`, after `ready`, and again whenever `readOnly`, `cityhall`, `pageUpdated` or `speech` changes while the page is open (for example once the dashboard learns the server is writable): `{ "readOnly", "cityhall", "pageUpdated", "pluginId", "pageId", "bridgeVersion", "link", "webLinks", "webImages", "inputBridge", "headerTabs", "inlineMedia", "workerRequests", "speech" }`. `pageUpdated` is `true` once another version of the page's file is installed, see [Page updates](#page-updates); older hosts omit it. `link` is the page's [deep link](#deep-links) value, or `null`; hosts without deep links omit it. `webLinks` is `true` when the page's own [web links](#web-links) open, `webImages` when it may load [web images](#web-images), `inputBridge` `true` when the host accepts the input hints above, `headerTabs` when it accepts `header.tabs`, `inlineMedia` when the page may play `data:` and `blob:` video and audio, `workerRequests` when it accepts `request`, which a read-only or CityHall dashboard still refuses, and `speech` when the page can [dictate](#dictation) now; older hosts omit them.
- `theme`, after `ready` and on every theme change: `{ "appearance": "dark" | "light", "cssVars": { "--name": "value" } }`, the dashboard's resolved CSS variables.
- `selection`, after `ready` and whenever either field changes: `{ "sessionId", "splitView" }`. `sessionId` is the session in the split pane, or `null`. `splitView` is `true` while `openSession` would show the session in the pane, and `false` when it navigates instead: the window is too narrow, or the page does not declare `split_view`. With a `null` `sessionId` the page has its full size, which is how it starts and what the viewer gets back by closing the pane, so open a session when the viewer asks for one, not on hearing `true`. It does not say whether the pane is below or beside. An older host omits `splitView`; there the pane also stays open without a session, and `openSession` fills it only while the viewer has the header's Split view toggle on.
- `link`, whenever the deep link changes while the page is open, and each time the user opens the same one again: `{ "link" }`, the value or `null`.
- `blur`, when a drawer gesture should drop the page keyboard: `{}`. The bridge script blurs the active element.
- `tab`, when the user picks one of the page's [header tabs](#header-tabs), the selected one included: `{ "id" }`.
- `tabMoved`, when the user drags a `movable` header tab to the place of another one: `{ "id", "to" }`, both tabs' ids. It goes where that one was, and the movable tabs between them make room; the others keep their places.
- `speech`, at each change of the page's recording: see [Dictation](#dictation).

Put `<script src="/plugin-page-bridge.js"></script>` before the page's own scripts. An unquoted `src=/plugin-page-bridge.js` is the same tag. The host replaces it with the script. The script captures the `ready` port. If the page opened the channel first, call `window.aoePageBridge.attach(port)` with the end that stays in the page, no later than in the task that sends `ready`: a later `attach` misses its reply, and the page's taps then do not reach the dashboard's microphone on an iPhone. A touch that starts on `[data-aoe-gesture=off]`, or a touch passed to `window.aoeGesture.claim(event)` from a listener on the target, is not forwarded. A claim whose `pointerType` is `mouse` does not drop the next touch. A touch `pointerdown` does. A host before API 44 has neither object, so a page that declares a lower `api_version` calls them as `window.aoePageBridge?.attach(port)` and `window.aoeGesture?.claim(event)`. The script forwards a chord only after the page's own keydown listeners. A bare key the page has already handled (`preventDefault`), Escape included, stays with the page. A chord the browser would act on is cancelled during the event. It does not forward a chord while a text field is focused unless the host already handles that chord there. Escape is not forwarded from inside an element with `data-owns-escape="open"`, or one with `data-owns-escape` and `aria-expanded="true"`; a bare `data-owns-escape` still forwards it. A sidebar page's touches open the phone session drawer. A `touchcancel`, or a second finger, aborts that drag, and so does closing the frame. A header page keeps them.

##### Dictation

A page whose plugin declares `speech.input` (`api_version >= 74`) can let the user dictate. The dashboard records and sends the sound to the user's Speech server; the page gets the text and never the sound. Offer it while `context` has `speech: true`. Call `speech.start` right when the user presses your button: iPhones start a recording only from a tap, and the dashboard asks nothing more. Include the page script above: it hands your tap to the dashboard, and without it an iPhone asks for the microphone again much sooner. Without a Speech server, `speech.start` opens the dashboard's form for one and the recording ends as `cancelled`; if the dashboard finds out only at the end, the recording ends as `failed`.

The dashboard draws the recording itself, as in its own message boxes: Cancel, the waveform, the time and Stop, and what went wrong with Try again. Give it a place in your field:

- Keep an empty strip there while the recording runs or has failed, at least 240 by 28 pixels; 32 high, or 44 on a touch screen, fits the buttons.
- Send its place with `speech.place` once you have the `id`, and again when it moves: on scroll, resize and layout changes, for example compared once per animation frame.
- Send `null` while the strip is covered or scrolled away. The row then goes to the bottom of the page, as it does without a strip or with one that does not fit, so a recording always shows.

Pass `send: true` when the field can be sent by itself. An arrow then stops and sends with one press: `done` comes with `send: true`, and the page sends the field's new text. Without `send` in `done`, only write it.

After `speech.start`, `speech` pushes `{ "id", "state", "text", "settled", "send"? }`:

- `state` goes from `opening` over `recording` and `finishing` to `done`, `cancelled` or `failed`. The user can end it in the row, and it also ends by itself, after five minutes for one, so follow the pushes, not your own calls.
- `text` is everything heard so far and replaces the text of the push before. Only its first `settled` characters are unlikely to change; the dashboard's own fields draw the rest lighter. It is empty with `cancelled`, so take the draft out of your field there. `failed` keeps the draft. `done` is the outcome: take its `text` as it is. After `failed` that is the final text of a Try again, or still the draft when the user closed the message or may no longer dictate.
- After `failed`, Try again in the row starts over at `finishing`, or at `opening` when the microphone gave no sound. Send `speech.cancel` once the user edits, sends or leaves the text: that takes the row away, with no further push. The next `speech.start` does too.

The row comes after your page in the Tab order. For keyboard users, answer Escape in the field with `speech.cancel` while a recording runs. The focus goes back to your page when the row goes.

When the user maximizes the session in split view, the page is hidden, and in full screen it covers the row: a recording then stops as with `speech.stop`, so its words still arrive, and `speech.start` is refused with `failed` until that ends.

Closing or reloading the page ends the recording. So does taking the permission away, by disabling the plugin or with an update that drops `speech.input`; an open page gets it back only after its `reload`. The user approves `speech.input` once, for all of the plugin's pages, and the approval says what it allows. The browser gives out the microphone only over https or on localhost.

##### Page updates

An open page keeps running its old code when its plugin is updated. The exception is an update that drops `browser_open` or [web images](#web-images): the dashboard then opens the page anew at once. One that adds either, or `speech.input`, is announced like any other, also when the page's file is unchanged, and the page's [web links](#web-links), images or [dictation](#dictation) work after its `reload`. Within a few seconds the dashboard pushes `context` with `pageUpdated: true`. The page then picks a moment, for example when no text is unsent, saves what it needs through its worker, and sends `reload`:

```ts
let updated = false;
const loadUpdate = () => {
  if (updated && !hasUnsentText()) call("reload").catch(() => {});
};
handlers.context = (ctx) => {
  updated = ctx.pageUpdated;
  loadUpdate();
};
// The dashboard does not push again when the text is sent: call `loadUpdate()` then too.
```

The dashboard opens the new version in a new frame, with the same deep link, and keeps a session in the split pane open. The page's channel closes with the old frame, so the reply may not arrive. `reload` is refused with `failed` while `pageUpdated` is `false`, and when the server can't be reached; the page then stays as it is and can ask again. A change to the page's file in place, without `aoe plugin update`, counts only once the daemon loads its plugins again.

##### Header tabs

A page that sees `headerTabs: true` in `context` can have the dashboard draw its tabs in the header, on a wide screen and on a phone. It draws its own tabs when the field is missing. `header.tabs` takes `selected`, a tab's `id` or `null`, and `tabs`, at most 50 of:

| Key | Type | Required | Notes |
|---|---|---|---|
| `id` | string | yes | 1 to 128 characters, unique in the list. |
| `title` | string | yes | 1 to 80 characters. |
| `icon` | string | no | A lucide name, as a page's `icon`. A tab without one always shows its title. |
| `count` | integer | no | From 0. 0 shows nothing, over 99 shows "99+". |
| `mark` | table | no | `{ "icon", "tone" }`, a small icon after the count. `tone` is `"muted"` or `"warning"`. |
| `label` | string | no | Up to 200 characters. Tooltip and accessible name, in place of the title, so say there what the count and the mark mean. |
| `iconOnly` | bool | no | Drawn without its title where it has an icon. On a phone it is in the "+N" menu unless selected. |
| `movable` | bool | no | The user can drag it to the place of another movable tab, on a touch screen after a press and hold. Older hosts ignore it, so offer another way too. |

Each request replaces the whole list, and `tabs: []` brings the title back. An `invalid_params` answer leaves the header as it was. A pick marks the tab selected at once and pushes `tab`; the page's next `header.tabs` has the last word. A drag likewise moves the tab at once and pushes `tabMoved`; a tab dropped far to the right can itself end up behind "+N". Tabs that do not fit drop their titles, then move behind "+N"; the selected one always shows. A single tab that is not `iconOnly` is drawn as a heading. The tabs go when the channel closes, so a reopened page sends them again.

When the frame loads a second document, because the page reloaded or navigated itself, the dashboard removes the frame and offers to reopen it. A minimal client:

```ts
let next = 0;
const pending = new Map<number, (reply: { result?: unknown; error?: { code: string; message: string } }) => void>();
const handlers: Record<string, (data: any) => void> = {};
const { port1, port2 } = new MessageChannel();

port1.onmessage = ({ data: m }) => {
  if (m.event) return handlers[m.event]?.(m.data);
  pending.get(m.id)?.(m);
  pending.delete(m.id);
};

function request<T>(msg: object, send: (msg: object) => void): Promise<T> {
  const id = ++next;
  const reply = new Promise<T>((resolve, reject) =>
    pending.set(id, (m) => (m.error ? reject(m.error) : resolve(m.result as T))),
  );
  send({ aoeBridge: 1, id, ...msg });
  return reply;
}

const call = <T>(method: string, params?: object) => request<T>({ method, params }, (m) => port1.postMessage(m));

handlers.theme = ({ cssVars }) => {
  for (const [k, v] of Object.entries(cssVars)) document.documentElement.style.setProperty(k, String(v));
};
handlers.context = (ctx) => console.log("bridge context", ctx);
request({ method: "ready", params: { nonce: location.hash.slice(1) } }, (m) => parent.postMessage(m, "*", [port2]))
  .then(() => call<{ id: string }[]>("sessions.list"))
  .then((sessions) => console.log(sessions));
```

#### Deep links

A page with `deep_link = true` can be opened on one item: `/plugins/{id}/{page_id}?link={value}`. The dashboard, not the page URL, takes the value: the frame URL still takes no query string from a link, and the value reaches the page only as `context.link` after `ready` and as later `link` pushes. `value` is 1 to 128 characters of `A-Z a-z 0-9 - _ . ~`, so it never needs escaping; anything else, or a page without `deep_link`, yields `null`.

The value is opaque to the host and chosen by the plugin, for example an item id. Treat it as untrusted input: look the item up yourself, and show the plain page for an unknown value. It never grants anything, and the dashboard's login is unchanged: a user who is not signed in sees the sign-in screen at the same URL, then the page.

With `api_version >= 20`, `ui.notify` takes an optional `link: { "page", "value" }` naming one of the plugin's own pages with `deep_link = true`; the host builds the URL above, so clicking the toast in the web dashboard opens the page on that item. With a `tone` of `danger` or `warn` the web dashboard shows the message in its error bar instead, with an **Open** button. The TUI shows it without a link. A page that is undeclared or lacks `deep_link`, or a malformed value, is rejected with `invalid_params`. For a message sent outside aoe, use the absolute URL on the dashboard's own origin.

### Search in the command palette

With `api_version >= 75` a page can answer what the user types in the command palette, in the web dashboard and the terminal app. Name the provider call on the page:

```toml
capabilities = ["runtime.worker", "search.provide"]

[[provider_calls]]
name = "notes.find"

[[ui]]
slot = "page"
id = "notes"
title = "Notes"
entry = "page/index.html"
deep_link = true
search = "notes.find"
```

From two characters on, and 200 ms after the last key, the host calls `provider.notes.find` with `{ "page_id", "query", "limit" }`. `query` is trimmed and 2 to 200 characters long, `limit` is 1 to 50. Ignore params you don't know: later versions can add some. The host waits at most 2 seconds and reads at most 128 KiB, or less where the call declares less; it drops a longer answer as a whole. A question must change nothing, and neither side should log its text. Nothing is asked while `visible_when` hides the page, in a dashboard window that shows one session only, in CityHall mode, or with `--read-only`, which runs no plugin workers.

A second question can come before the first is answered. When the user types on, the host drops the answer to the older text and doesn't tell the worker. A question can also come from another window, so a newer one alone doesn't make the older one useless.

The worker answers `{ "results", "total"? }`, best result first:

| Field of a result | Rule |
| --- | --- |
| `title` | Required, 200 characters. |
| `link` | Required. The page's `?link=` value, see [Deep links](#deep-links). |
| `detail` | The second line, 300 characters. Put the matching place near its start. |
| `meta` | Short facts at the end of the second line, 80 characters. |
| `status` | `{ "text", "tone"?, "icon"? }`: 24 characters, one of `neutral`, `info`, `success`, `warn`, `danger`, and a lucide icon name. Without a known icon the tone gets a sign of its own. |
| `at` | An RFC 3339 time. The palette shows the age after the status. |

An empty `results` list means that nothing fits. Without a list, or with an error, a late answer or one that is too long, the user sees that the page gave no answer. The host ignores fields it doesn't know. All text is plain. The host cuts what is too long, leaves out a result without a title or a valid link, and marks the typed words itself, whatever their case and accents.

`total` is how many there are in all. The palette shows the first three results and, on request, the others of the same answer, so never more than `limit`; it doesn't ask for more, but says how many there are. The heading of the results has the page's title and the plugin's id. Commands and sessions that fit well stand above them and looser matches below; several plugins stand in the order of their ids. Don't rely on the order, it can change.

When the worker starts again, as after an update, the palette opens none of its results any more and asks the new one for the same text.

Choosing a result opens the page with its `link`. In the terminal app, a page with a [terminal view](#terminal-view) opens there and [gets the link from its worker](#links-to-a-terminal-view). A page without a terminal view opens in the browser.

### Phone notifications

`ui.notify` takes an optional `push: { "tag" }` that also sends the message to the devices where the user turned notifications on:

```json
{
  "title": "Ship the release?",
  "body": "Two checks are red.",
  "link": { "page": "desk", "value": "card-123" },
  "push": { "tag": "card-123" }
}
```

- A tap opens the `link`. Without one it opens the `session_id`'s session, or else the dashboard.
- `tag` says what the notification is about, 1 to 128 characters of `A-Z a-z 0-9 - _ . ~`. A newer notification with the same tag replaces the older one. The host adds the plugin id, so a tag never meets another plugin's or a session's.
- On the device the title starts with the plugin's `name`, as in `Desks: Ship the release?`, so don't repeat it. Phones show one line of the title, so keep both short: the name is cut to 20 characters, the whole title to 100 and `body` to 240. The message in aoe keeps its own title and full text.
- A plugin may ask for 10 in 10 minutes. Over that the device gets nothing, and the message still shows in aoe.
- With `"toast": false`, only the devices get the message: no toast in the dashboard or the TUI. It is sent while the user has aoe in front of them too, as a system notification. It needs a `push`, and over the cap the message is lost.
- Session pushes follow the active-device rule in [Push notifications](push-notifications.md): they go to the foreground dashboard device when it has a subscription, and to every subscribed device otherwise. Page and dashboard pushes go to every subscribed device.

The reply is `{ "seq", "push" }`, without `seq` for `"toast": false`, with `push` being `"queued"` or `"rate_limited"`. `"queued"` does not promise delivery: nothing is sent while the user has aoe in front of them (unless `toast` is `false`), when they turned notifications off or [silenced the plugin](push-notifications.md#plugins), in CityHall mode, or when `session_id` names a hidden session (even with `toast` `false`). Hide holds back only the push, so a toast still shows. The plugin is not told which. A malformed `push` is `invalid_params`.

A host before API 51 ignores `push` and only shows the message, so a plugin that can live with that does not have to raise its `api_version`. The same goes for `toast`, which a host before API 56 ignores.

`ui.notify.clear` retracts a notification that an earlier `ui.notify` with the same `push.tag` showed on the user's devices, once the underlying item was handled. It takes a required `push: { "tag" }` (the same tag, 1 to 128 characters of `A-Z a-z 0-9 - _ . ~`) and an optional `session_id`; without `session_id` the clear targets every subscribed device, otherwise it still reaches all subscribers. The reply is `{ "push" }` with `"queued"` or `"rate_limited"`, sharing the same 10-in-10-minutes quota as `ui.notify` but counted on its own. It needs the `notifications` capability, is gated by CityHall mode, and is not sent to Expo or to Apple endpoints, whose push service revokes subscriptions after silent deliveries. A host before API 75 does not implement `ui.notify.clear`.

### Opening a URL

A worker with `browser_open` can call `ui.open_url` with `{ "url", "title"?, "session_id"? }`. The web dashboard shows a click-to-open toast titled `title` (default "Open link"), because a browser blocks a tab opened from an async push; clicking the toast opens `url`. The TUI's structured view opens it in the system browser at once, with no click. `url` is an `http`/`https` URL or a path on the dashboard's own origin; anything else is `invalid_params`. The reply is `{ "seq" }`. A page opens a link on the first click with the bridge method [`openUrl`](#page-bridge) instead.

### Badge payload

`status-bar`, `header-start`, `row-badge`, `detail-badge` and `composer-status` take either one badge, `{ text?, icon?, tone?, href?, tooltip? }` (`status-bar`, `header-start`, `detail-badge` and `composer-status` require `text` or `items`), or an `items` list of such badges that replaces the top-level fields. `items: []` clears the badge. Row badges also accept `presentation?` on the badge and its items, as described below.

`status-bar`, `header-start`, `detail-badge` and `composer-status` also take an integer `order`, default 0, lowest first; ties keep plugin id then entry id order. In the terminal UI they render as text and tone in the status line, `header-start` first; icons, tooltips and links are web only. `composer-status` has no terminal rendering.

`row-badge` items on terminal session rows render items with `text` or `tooltip`, using `tooltip` when `text` is absent. With no `items` list, the top-level `row-badge` uses `tooltip` as a fallback label for missing `text`. `row-column` takes `{ text, tone?, tooltip?, href?, sort_value?, filter_values? }`. In the web dashboard an `href` makes the text a link. A host that predates `href` on `row-column` refuses the whole push with `invalid_params`; send it again without `href` there. In the TUI, an active plugin with the `browser_open` capability offers links carried by its `row-badge` and `row-column` entries from the session row menu and command palette as **Open <label> in <provider>** (or **Open in <provider>** without a label). The status strip is right-aligned. In the local session list, it appears before the activity age when enabled, and its bounded lane considers one item per plugin before considering a second item from any plugin. Items may be truncated or omitted when space runs out.

For a row badge or its individual items, set `presentation` to `"glyph"` when the TUI `text` is a glyph. The default is `"text"`; both values are accepted explicitly. A glyph uses one separator cell and text uses two. Tooltip fallback always uses text spacing. The `icon` field is web-only and does not determine terminal spacing. In remote home, the gap between the status strip and project path remains two cells.

In the web dashboard, give items a shared `group` to collapse them into one chip that shows one item at a time. Clicking or tapping it advances to the next item and wraps around, for example a usage badge cycling `5h`, `7d` and `opus` values:

```json
{ "items": [
  { "text": "5h 40%", "group": "usage" },
  { "text": "7d 12%", "group": "usage" },
  { "text": "stale", "tone": "warn" }
] }
```

Items without a `group` stay separate chips, and each distinct `group` cycles independently. The position is kept per browser tab and is never sent to the worker. A cycling chip ignores `href`; a group with a single item renders as a normal chip. The TUI cannot click and shows the first item with text.

Grouped `row-badge` items remain separate in the TUI and do not cycle.

### Pane payload

A `pane` entry renders a dockable tool-window, pushed with `ui.state.set`:

```json
{
  "title": "GitHub",
  "default_location": "right",
  "icon": "git-branch",
  "blocks": [{ "kind": "heading", "text": "GitHub" }],
  "footer": { "text": "refreshed 12:07", "value": "blocked", "tone": "danger", "icon": "refresh-cw" }
}
```

| Key | Type | Notes |
|---|---|---|
| `title` | string | Shown on the dock tab. |
| `body` | string | The simple form: plain text, used only when `blocks` is absent. |
| `blocks` | array | The block list (below). Takes precedence over `body`. |
| `default_location` | string | `right` or `bottom`. The dock it first opens in; the user can move it after. |
| `icon` | string | Lucide name for the pane-menu and dock-tab icon. A manifest `icon_asset` outranks it. |
| `footer` | table | A status line pinned below the scrolling block list: `text` left, tone-colored `value` right, plus an optional `icon`. Requires `api_version >= 12`. |
| `href` | string | `home-pane` only: makes the title a link, under the same rules as a row's `href` below. The TUI shows the title without it. A host that predates the key refuses the whole push with `invalid_params`; send it again without `href` there. |

The payload is capped at 64 KiB. Everything but `blocks` is validated strictly; `blocks` is opaque JSON, and **each surface renders the kinds it knows and drops the rest.** That forward-compatibility contract cuts both ways: a new kind needs no host change, but an older host renders nothing for it, so a pane that depends on a newer kind should say so with `api_version` and `aoe_version`.

#### Block kinds

| `kind` | Required | Optional |
|---|---|---|
| `heading` | `text` | |
| `note` | `text` | `tone` |
| `markdown` | `text` | `tone` (requires `api_version >= 15`) |
| `divider` | | |
| `row` | one of `label` / `value` / `prefix` / `icon` / `avatar` | `sublabel`, `tone`, `value_tone`, `color`, `href`, `tooltip`, `mono`, `selected`, `badges`, `method`, `params` |
| `section` | | `title`, `children`, `value`, `value_tone`, `badges`, `icon`, `tone`, `boxed`, `scroll`, `collapsible`, `collapsed` |
| `callout` | one of `title` / `detail` | `icon`, `tone`, `color`, `actions` |
| `bar` | `segments` | `caption` |
| `sparkline` | `values` | `max`, `tone`, `bands`, `caption` (requires `api_version >= 13`) |
| `columns` | `children` | |
| `action` | `label`, plus one of `method` / `href` / `disabled` | `icon`, `tone`, `tooltip`, `variant` |
| `comment` | one of `author` / `body` | `path`, `line`, `resolved`, `href` |

`tone` is one of `neutral` / `info` / `success` / `warn` / `danger`. `color` is a validated `#rgb` / `#rrggbb` literal for a hue no tone names (a merged PR's purple); anything else is ignored.

An `href` renders as a link only when it is an `http(s)` URL or a path starting with a single `/` and containing no backslash, tab or line break. A link to a dashboard route navigates in place; any other link opens in a new tab, including a path that normalizes to `//host` such as `/..//evil.com`, which opens on the dashboard's own origin.

**`row`** lays out at most two lines: `prefix` (mono, tone-tinted) and `label` lead the first with `value` pinned right; `sublabel` leads the second with `badges` (`{ text?, icon?, tone?, tooltip? }`) pinned right. `value_tone` colors the trailing token independently of the row, and `mono` monospaces the row's text. A `method` makes the row body a button firing that worker method, and an `href` alongside it becomes a separate trailing link-out; with `href` alone the whole row is the link. `selected` marks the row as the pane's current subject.

**`section`** groups `children`, with a right-pinned `value` summary or `badges` in its header. `boxed` draws a bordered card, `scroll` caps the body height so a long list scrolls inside the section, and `collapsible` folds it via a native `<details>` (`collapsed` sets the initial state).

**`callout`** is a tone-bordered verdict card: glyph, `title`, `detail` paragraph, and full-width `actions`. Use it for the one thing the pane is telling the user, and a `section` for a list.

**`bar`** stacks `segments` (`{ value, tone?, color?, label? }`) proportionally; segments without a positive `value` are dropped and a bar left with nothing renders nothing. **`sparkline`** plots `values` (oldest first) as a history line, with `max` fixing the top of the scale so a series does not auto-scale each refresh and `bands` (`{ at, tone }` thresholds) recoloring each sample by the highest band it reaches. Both take a `caption` beneath.

**`markdown`** renders `text` as GitHub-flavoured markdown: headings, emphasis, inline and fenced code, lists including task lists, blockquotes, links and tables. `text` must be a string, or the host rejects the push; it has no cap of its own beyond the pane payload cap. Plugin text is untrusted, so the web dashboard sanitises it: raw HTML, HTML comments and `<details>` tags are dropped (markdown inside them still renders when set off by blank lines, as on GitHub; without them the whole HTML block is dropped), an image shows its alt text and never loads its URL, and a link follows the `href` policy above (a link that fails it shows as plain text). The TUI cannot render rich markdown and shows `text` as plain lines with the markers kept.

**`columns`** lays its `children` out in equal fractions, and a single child spans the full width, so eliding one card collapses the row cleanly.

**`action`** forwards `method` to the worker (see [Pane actions](#pane-actions)); with `href` and no `method` it is a link-out button. `disabled` renders it inert and non-navigating, and `variant: "primary"` gives the brand-filled treatment.

#### Lazy panes

Every pushed `pane` entry rides in each `GET /api/plugins/ui-state` poll, whether or not anyone has the pane open. A pane with `lazy = true` (`api_version >= 29`) avoids that: the worker pushes only a small stub per session with `ui.state.set`, such as `{ "title": "PR Watch" }`, and the dashboard asks for the content when the pane is opened.

The host sends the worker the request `ui.pane.render` with `{ "id", "session_id" }` and waits up to 5 seconds for the reply, which is a pane payload held to the same rules and 64 KiB cap as a pushed one. It is served as `GET /api/plugins/{id}/panes/{pane_id}?session_id=` and is never stored in the snapshot.

The dashboard fetches when the pane opens and again whenever the plugin's UI revision for that session moves, so a worker refreshes an open pane by pushing its stub again. A render already in flight is not cancelled by a moved revision: its result is shown and one more render follows. Of the stub only `title`, `icon` and `default_location` carry over, and the rendered payload is laid over them; the stub's `blocks`, `body` and `footer` never mix with the rendered content, whichever form either side uses.

A pane that has not been rendered yet shows an error, and a failed render is retried a few times with growing delays. A failed refresh of a pane that did render keeps the last content on screen and is retried the same way, without showing an error. After the daemon may have been replaced (a failed poll that recovers, or a revision that goes backwards), the last content is dropped and the pane renders again. The TUI reads the snapshot only and shows just the stub.

#### Pane actions

Clicking an `action` block, or a `row` carrying a `method`, POSTs to `/api/plugins/{id}/action` with `{ method, params, session_id }`. `params` is the block's own `params` object, forwarded as given apart from the host-owned `session_id` and `origin`. The host also removes `composer` unless the plugin declares the composer-read capability. One method can serve every row in a list:

```json
{ "kind": "row", "label": "warn when daemon is stale", "prefix": "#3231",
  "method": "github.select_pr", "params": { "pr": "o/r#3231" } }
```

Across refreshes the web dashboard recognises a control by its `method` and `params` (by its `href` when it has no `method`). Name the item in `params` and leave out values that change on every push, such as a timestamp; otherwise the control loses the keyboard focus at each refresh.

The host merges in the authoritative `session_id` (a plugin cannot spoof it) and delivers the call as a **fire-and-forget JSON-RPC notification**: no reply, no return value. The worker does its work and re-pushes its UI state, and the clicked control spins until the plugin's UI revision moves, with a 15s timeout. Actions are read-write-mode only and are not passphrase gated, so treat every method as reachable by anyone who can use the dashboard.

The host also sets `params.origin`, overwriting any client value. It is session provenance, not proof of human intent:

- `dashboard`: the request carried a signed-in browser login. Programmatic callers holding that session can send it too.
- `socket`: a process on the daemon's Unix socket (same user, such as a coding agent).
- `token`: any other caller (access token, or `--auth none`).

A plugin that needs a person to approve something must not rely on `origin` alone; it needs its own trusted confirmation step. `params` must be a JSON object, `null` or omitted; anything else gets `400`.

The TUI renders panes read-only: it draws the text of every kind (dropping icons, hrefs, and tooltips, and stacking `columns`) but cannot fire an action, so `action` blocks appear as inert `[action] <label>` labels.

#### Link targets

An `href` is either an absolute `http(s)://` URL, or a same-origin path
resolved against the host's own dashboard origin:

- **In the web dashboard** a relative path navigates inside the open SPA, so
  the browser stays on the same origin and no page reload is needed.
- **In the TUI** there is no browser origin, so a relative path needs a
  reachable dashboard to open: a local `aoe serve` web daemon (its published
  URL, including its bootstrap token, is used), or an explicit
  `AOE_DASHBOARD_URL` when the TUI is attached to a remote daemon
  (`AOE_DAEMON_URL`). A core-only daemon has no TCP listener and no dashboard,
  so a relative link is refused with a message rather than opened against a
  guessed host. Absolute `http(s)` hrefs work everywhere and need no
  dashboard.

Dashboard bootstrap query parameters are preserved across the navigation, so
a tokenized `serve.url` still authenticates a relative link.

### Composer action payload

A `composer-action` entry renders a host-owned button in the dashboard's ACP composer, pushed with `ui.state.set`. `label` and `method` are required; `icon`, `tooltip`, `tone`, and `disabled` are optional.

```json
{ "label": "Dictate", "method": "dictation.start", "icon": "mic" }
```

On click the dashboard POSTs `method` to `/api/plugins/{id}/action` with the active `session_id`. With `composer.read` the forwarded params also carry `{ "composer": { "text", "selection_start", "selection_end" } }`, a click-scoped snapshot of the draft; without it the server strips that snapshot before forwarding.

To mutate the draft, include a `draft_operation` in the pushed payload, which requires `composer.write`:

```json
{
  "label": "Dictate",
  "method": "dictation.start",
  "draft_operation": { "kind": "insert-text", "id": "transcript-1", "text": "Hello." }
}
```

`kind` is `insert-text`, `replace-selection`, or `set-text`. `id` must be stable and non-empty: the dashboard applies each operation id once, so a persistent UI-state entry cannot replay the edit on every poll.

## Status

Reserved. The manifest accepts `[[status]]` (with `api_version >= 4`) but no host surface reads it yet; use a `status-bar` [UI slot](#ui-slots) for visible status.

```toml
[[status]]
id = "pr_state"
label = "PR state"
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `id` | string | yes | Stable segment id. |
| `label` | string | no | Human-readable text. |

## Themes

```toml
[[themes]]
name = "My Theme"
path = "themes/my-theme.toml"
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `name` | string | yes | Theme name in the picker. Must not collide with a builtin. |
| `path` | string | yes | Theme TOML path, relative to the plugin directory. |

## Screenshots

Up to 8 marketplace screenshots, shown in the plugin detail view. Requires `api_version >= 5`.

```toml
[[screenshots]]
path = "assets/screenshots/overview.png"
alt = "The plugin's pane showing live status."
caption = "Live status in the pane."
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `path` | string | yes | Repository-relative image path. No URL scheme, no leading separator, no `..`; must be PNG, JPEG, GIF, or WebP. |
| `alt` | string | yes | Accessible description; non-empty. |
| `caption` | string | no | Caption shown beneath the image. |

## Runtime

The worker the host spawns and supervises, in one of two kinds. Omit it for a static, metadata-only plugin.

Both runtime kinds require `runtime.worker` in the manifest's top-level `capabilities`. Missing declarations are rejected before installation or build execution, even with `--yes`. Installed manifests missing the declaration are skipped with a load diagnostic after the daemon is upgraded and restarted. Correct the declaration and approve the changed manifest; an old grant does not authorize new manifest bytes.

### Command

The host runs the build steps at install or update, then launches `command`.

```toml
capabilities = ["runtime.worker"]

[runtime]
kind = "command"
command = [".aoe-build/venv/bin/my-plugin-worker"]

[[runtime.build]]
command = ["python3", "-m", "venv", ".aoe-build/venv"]
platforms = ["linux", "macos"]
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `command` | array of string | yes | argv. Plugin-relative by default (must contain a path separator, never absolute) so the daemon's `PATH` never decides whether the worker launches. With `system = true` it must instead be a bare program name resolved on `PATH`. |
| `system` | bool | no | Resolve `command[0]` on the host `PATH` (for genuine system tools only). Defaults to `false`. |
| `build` | array | no | Ordered build steps, run once at install or update inside the plugin directory, in the user's interactive shell. |

Build into `.aoe-build/` (the host's build-output directory); the host excludes it from the plugin tree hash, so a venv, `node_modules`, or `target/` there does not break integrity verification.

A grant covers the bytes of every file that `command` names by a path relative to the plugin's folder, arguments included, as they were after the build. For a link that leaves the plugin's folder, such as a venv's Python, it covers where the link points, not the bytes there. Do not let the worker write to a file its own command names: the plugin would need approval again.

#### Build step

| Key | Type | Required | Notes |
|---|---|---|---|
| `command` | array of string | yes | argv, same resolution policy as the launch `command`. |
| `platforms` | array of string | no | Restrict to OS names: `linux`, `macos`, `windows`. Empty runs on all. |

### Release binary

The host downloads a release asset instead of building from source.

```toml
capabilities = ["runtime.worker"]

[runtime]
kind = "release-binary"
asset = "my-plugin-${target}.tar.gz"
bin = "my-plugin-worker"
```

| Key | Type | Required | Notes |
|---|---|---|---|
| `asset` | string | yes | Asset-name template; `${os}`, `${arch}`, `${target}` are substituted before matching the release. |
| `bin` | string | no | Executable path inside the extracted archive. Omit to run the downloaded asset directly (a raw, non-archive binary). |

### Worker logs

The worker's stdout carries JSON-RPC only; write diagnostics to stderr. The host captures stderr in `<app_dir>/plugin-workers/<plugin-id>_<worker-uuid>.log`, one file per start, and `aoe plugin logs <id>` prints the newest path. Only the five newest logs per plugin are kept. See [Worker logs](plugins.md#worker-logs).
