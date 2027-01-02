# Native Session Resume

Managed resume requires a resolved native execution context, including automatic start and restart with a recorded conversation ID. If that context cannot be attested, AoE refuses the launch with recovery guidance instead of delegating the ID to unconstrained native lookup. Ordinary pane replacement checks this before retiring the outgoing pane, preserving its recorded identity and transcripts on refusal. This protection does not roll back an earlier explicitly requested container discard or container reconstruction for a tool change. Qualified conversations also validate their agent, store, working directory, and filesystem. A pin or fork that migration left unqualified uses configuration-derived context, subject to [Supported managed contexts](#supported-managed-contexts); a status label or raw ID does not qualify it.

Runtime conversation changes such as `/clear`, `/new`, fork, continue, or a fresh pane generation rotate the recorded identity when the native agent publishes the change. The old identity and any artifact predating the launch boundary cannot be recaptured after an AoE process restart.

Physical launch and pane adoption decisions probe the exact tmux name live.
A cached tmux session snapshot cannot suppress recreation of a missing pane.
If more than one agent pane could belong to the session, AoE refuses to launch another. Inspect the existing panes before retrying.

## Automatic capture matrix

| Agent | Host terminal | Sandboxed terminal | Authoritative source |
|-------|---------------|--------------------|----------------------|
| Claude Code | Yes | Yes | Pane-scoped native hook |
| Codex | Yes | Yes | Pane-scoped native hook (host), isolated managed store (sandbox). On a macOS host the capture is unbound: no launch binding and no final flush at teardown; see [Codex](#supported-managed-contexts). |
| Cursor Agent | Yes | Yes | `beforeSubmitPrompt` hook `conversation_id` |
| Pi | Yes | Yes | Pane-scoped AoE extension |
| OMP | Plugin | Plugin | Pane-scoped hook sidecar; the plugin's extension publishes the conversation id there |
| OpenCode | Opt-in | No | AoE-preassigned native id |
| Hermes | Yes | Yes | `pre_llm_call` hook of the CLI or TUI foreground agent (host; subagents and background tasks are never adopted), isolated managed store (sandbox) |
| Gemini CLI, Kimi CLI | No | Yes | Isolated managed store |
| Prime Agent | No | Yes | Native daemon root observation and isolated managed store |
| Vibe, Droid, Copilot CLI, Qwen Code, Kiro CLI, Antigravity | No | No | None verified |

`Plugin` means the agent's own plugin supplies the identity: core captures nothing for OMP, so an absent, disabled, or unapproved integration leaves no automatic conversation id. `No` means automatic discovery is unsupported there, not that resume is: a user-provided exact id stays authoritative for any agent with a verified resume contract, and agents with no such contract reject automatic resume entirely. OpenCode host capture also needs `session.opencode_preassign_session_id = true`. OpenCode's plugin extension is a separate install inside OpenCode; the pinned plugin-opencode 0.2.1 declares no launch or capture and does not take over the built-in OpenCode. AoE never scans a shared store or infers an identity from recency. [Importing](#importing-an-existing-conversation) is different: you pick the conversation, and its recency only drives a warning.

Hermes host identity hooks validate the complete JSON payload while retaining only the foreground identity, not the conversation history. Payloads up to 64 MiB are accepted. Larger or malformed payloads do not update the stored identity; the previous identity remains unchanged. This transport limit bounds input processing and temporary token storage, not exact process memory usage.

Sandbox config and conversation stores are staged per AoE instance, including custom `agent_config_dir` roots, and a cross-process lease guards each managed store, so two sessions in the same directory cannot claim each other's conversation.

`agent_detect_as` controls status detection and ACP adapter inheritance, not terminal execution identity. Direct built-in commands identify their native agent independently. Opaque wrappers need the explicit contract below for managed resume, fork, and capture from shared stores.

## Execution identity and wrappers

A conflicting built-in tool and command, such as tool `claude` with command `codex`, is rejected for managed resume and fork. An opaque wrapper requires both `session.agent_execution_as` and `session.agent_config_dir` in trusted global or profile configuration. This asserts that the wrapper invokes that native agent, forwards native arguments unchanged, and uses only the declared store and working-directory/filesystem context. Repository overrides are refused because a repository must not grant itself access to another native conversation store.

A bare, non-path wrapper mapped by `agent_detect_as` can still start fresh and capture its pane-scoped published ID without the execution contract. AoE does not preassign a native ID from a status alias alone, including after an explicit fresh choice or disabled `auto_resume_on_restart`. Resuming a published ID still requires the contract. A native selector supplied by the user remains user-owned only when the row has no AoE-managed conversation state; AoE does not inject another selector. A conversation cleared with `set-session-id <session> ""` isn't AoE-managed state: the command runs as written, and the clear still applies. With AoE-managed state, the launch is refused, and so is a [switch to Terminal view](../structured-view.md#choosing-the-view-per-session). A known conversation can still be tried after an external working-directory or store move on Default when native execution resolves and its target checks pass; its old binding remains authoritative until a qualified observation updates it.

Shell pipelines, remote launchers, redirections, expansion, and unrecognized context-changing arguments are not supported managed invocations. The program, routing environment, and native namespace arguments are fixed from one validated launch snapshot and restored after the login shell.
Literal leading `NAME=value` assignments and a shell-quoted executable are supported for direct commands. The assignments are included when resolving the executable and its native store.

## Supported managed contexts

- **Claude:** on a host launch, the store its conversation recorded, a declared `agent_config_dir`, the resolved `CLAUDE_CONFIG_DIR`, or the default Claude store; a sandboxed session takes a per-session child of the entry instead. A recorded conversation store outranks a conflicting configuration-directory setting; see [Swapping the engine on a restart](#swapping-the-engine-on-a-restart). Managed arguments allow namespace-neutral `--mcp-config` with one or more files or JSON strings, and zero-arity `--strict-mcp-config`, per the [Claude CLI reference](https://code.claude.com/docs/en/cli-reference). Extra native session selectors and unsupported configuration-routing options remain refused.
- **Codex:** a local host-readable `CODEX_HOME`, file-backed API-key authentication, and local SQLite/thread storage. Cloud, keyring, profile, project-routing, managed-policy, and host macOS contexts are not currently proven. On a host whose only gap is macOS managed preferences or its credentials (ChatGPT login, keyring, no `auth.json`), a Default restart still runs `codex resume <uuid>` when every rollout of that exact ID found under the store's `sessions/YYYY/MM/DD` directories is a root thread (not a subagent) that records the session's working directory. A sandbox with those credentials gets the same check against its private store and container workdir; legacy shared stores and wrappers refuse. A store with more than 1,048,576 entries under `sessions/` cannot be checked and refuses. A `config_toml_base64` or `requirements_toml_base64` value in the `com.openai.codex` preference domain, forced or not, can route the store, so it refuses, as do a profile, project routing, a remote thread store, and, on a host, `session.agent_config_dir`.
- **OpenCode:** an explicit `OPENCODE_DB`, or the common database when `OPENCODE_DISABLE_CHANNEL_DB` is already enabled. Sandboxed explicit resume requires a host-readable database mount; the target working directory is still validated inside the container. Target routing is read only from the session table selected by the prepared executable's verified release/build identity. An inactive table cannot supply a missing target or override its working directory or workspace. A workspace-routed target or different stored working directory is refused. Managed current-generation launches and resumes use `--standalone` so an existing background service cannot redirect them to another database.
- **Pi and OMP:** the verified transcript and exact store. Recovery uses `--store` with the transcript file. A Pi row that has an id but no recorded transcript path looks for `<timestamp>_<id>.jsonl` in the store, then resumes it with `--session <path>`. OMP also verifies its stored working directory and pins the resolved profile. A positional OMP word is a startup turn, not a store selector, so `--extra-args '"start on the parser bug"'` still attests the launch. A relaunch of the conversation that already received that turn drops it rather than sending it again; an id supplied with `aoe session set-session-id` and a `--fork-from` child have not received it, so their first launch keeps the turn. A restart sends a turn only when its edit supplies a new one: adding or rewording a positional word in the session's arguments or stored command does, and so does an edit that leaves a word unchanged but makes it positional (here `omp --model` with arguments `haiku` becomes `omp --model sonnet` with the same arguments). Turns are read in launch order (command, then arguments): the leading turns both launches share are dropped, and every turn after them is sent (`omp 'a'` restarted as `omp 'a' 'b'` sends only `'b'`, and `'a'` restarted as `'b' 'a'` sends both). Removing the last turn sends none, but removing an earlier one sends the turns after it again (`'a' 'b'` restarted as `'b'` sends `'b'`). A field the edit leaves with the same turns still drops them, and the other field is then compared with its own previous turns alone (`omp` with arguments `'continue'` restarted as `omp 'continue'` sends `'continue'` once). Clearing the Command field compares the agent's default command the same way, so `omp --model` with arguments `haiku`, cleared to `omp`, sends `haiku`. An edit that leaves the turn alone and changes only flags (`--model haiku 'fix it'` to `--model sonnet 'fix it'`) still drops it. A command that wraps the agent (`env FOO=1 omp 'a'`) is run as written, so a relaunch sends the turns written in it again.
- **Gemini, Cursor, Kimi, and Copilot:** their native config/share/home store inputs. AoE does not combine unrelated environment roots.
- **Prime:** the resolved agent root and session directory, including a verified `--cwd`. A declared wrapper can resume an explicitly bound conversation but does not gain capture or fork capability.
- **Hermes:** an explicitly declared configuration root and local `state.db`. Stored lineage and working directory must match the launch context.
- **Vibe:** an explicitly declared configuration root and default session store. Remote and alternate-store selectors are refused.

Target validation supports official OpenCode `1.16.0`, `1.16.2`, `1.17.0` through `1.17.20`, and `1.18.0` through `1.18.35` with `session`; official `2.0.0` through `2.0.26` and the verified [`2.0.24+31bdd8e` build](https://github.com/anomalyco/opencode/blob/31bdd8e8f7134c3a9c4f0e167ae9a62715276234/packages/core/src/session/sql.ts#L22-L35) use `session_v2`. Unlisted versions, previews and local builds refuse managed resume and fork, including Default restarts, until their schema is verified. This relies on the trusted executable's truthful `--version` identity, not cryptographic verification of its source. CLI generation and table presence alone do not identify the active schema. Fresh launches without a target do not perform this row validation.

OpenCode legacy-generation builds approve permissions through `OPENCODE_PERMISSION` and fork with a root `--fork`; current-generation builds use `--auto` and `POST /api/session/{id}/fork`. Root `--fork` is the legacy generation marker. A launch without an attested store or an AoE-owned conversation keeps the login shell's environment, including credentials, SSH sockets, proxies and version-manager paths. Its resolved executable stays pinned. For YOLO, AoE probes that executable after login under the same working directory and effective environment it will execute, including explicit profile and before-session overrides, so a shim's downstream engine receives the matching approval mechanism.

Store-bound launches, managed resume/fork and successful preassignment restore the selected environment after login startup so the native store, generation and API-created ID agree. Configure credentials through profile `environment` entries or enable [`session.inherit_host_environment`](configuration.md#what-host-sessions-inherit-automatically); login-only exports are not imported. `TERM`, `TMUX` and `TMUX_PANE` come from the new pane. If help cannot establish a generation, managed operations are refused and no approval mechanism is guessed. Legacy preassignment remains disabled; sandbox preparation probes inside the actual selected container, not on the host or from an image-tag assumption.

Captured managed host environment values travel through a protected descriptor, not process arguments.
The transport preserves non-UTF-8 keys and values, arbitrary environment names and multiline values without replacing the pane's standard input.
The helper executes the pinned program directly and receives literal argv values. Only valid initial `KEY=value` assignments override the environment; `=` in an executable path or a later argument is preserved. A missing or empty program is refused before execution.
Successful host generation and first-launch naming answers are reprobed without retaining their launch environments.
A failed help probe cools down only the identical program, working directory and complete environment for 30 seconds; a different context, including a new launch-source ID, probes immediately.
On Linux, if a running AoE's executable was replaced in place, the managed launch resolves the installed replacement.
AoE and its installed helper must implement the same payload contract; restart AoE if an upgrade changes that contract.

Disabling `agent_hooks` removes status writers only; identity hooks declared for native resume stay installed.

**Prime Agent 0.10.x** uses the native daemon API, not a JavaScript extension. Managed launches accept native model, provider, thinking, autonomous, and resource options while refusing selectors that replace AoE’s session or daemon namespace. Interactive sandbox capture requires one attached depth-zero root and corroborates its UUID, working directory, and transcript header; RLM children, sibling roots, and a recent file alone are not evidence. A confirmed empty root starts fresh rather than resuming an older conversation. Print capture accepts only a single eligible root transcript in the bound store. Keep `--session-dir` inside the writable managed agent store, with bounded regular settings files; symlinked settings are refused. Automatic identity capture remains sandbox-only; host terminal sessions receive native activity detection.

## Common managed resume and fork refusals

Automatic resume also refuses when native execution cannot be resolved in these contexts. The table describes explicit pin and fork operations, not interface status labels. `set-session-id` uses the recorded active execution when available; otherwise it resolves the current launch configuration. For agents identified by their store alone, restoring the original configuration can resolve the refusal.

When native execution resolution fails for a recorded managed conversation under `Default`, including Prime Agent, the API returns HTTP `409` with `aoe-error-code: managed_resume_refused` and a fixed recovery reason. Missing wrapper contracts identify the trusted settings to restore; their declarations must match the actual native agent and original store. The [API receipt contract](../api.md#native-mutation-completion) describes the finite cause metadata.

Transcript-specific refusals distinguish the agents' requirements:

- **OMP:** resume requires a binding to the exact transcript file; the native ID alone is insufficient.
- **Pi:** a matching binding must supply the required transcript path, or permitted discovery must find it. Nonexplicit preallocated bindings are exempt from this check.

Neither refusal deletes the conversation or proves that its transcript is missing
or its configuration changed. For host sessions, use
[exact-file recovery](#pinning-or-resetting-a-conversation), not a recent conversation.
Manual transcript rebinding is unsupported for sandboxed Pi/OMP terminal sessions.
They can explicitly choose fresh as described in that section, replacing the AoE
conversation association on a subsequent launch without deleting the original transcript.

Local diagnostics include the native refusal chain and any scope-retirement error; public recovery messages exclude both. If scope retirement remains unproven, inspect its diagnostic before retrying. A refused launch does not prove that every process in the outgoing scope has stopped.

If AoE stops after dispatching a native launch but before saving its pane
receipt, startup leaves that launch unverified. It cannot adopt a pane by
name or prove that the original execution stopped from an empty socket.
Inspect the existing pane before retrying. If you intend to replace its
execution, use an explicit Restart, or Stop and then Start. If AoE refuses
because ownership is unproven, verify the original execution independently
before taking further action.

| Context | `set-session-id` | Fork | Remedy |
|---------|------------------|------|--------|
| Unsandboxed Codex on a macOS host | Refused | Refused | Default restarts resume a [verified rollout](#supported-managed-contexts); otherwise clear the ID, restart, and run `/resume <id>` in Codex. A managed container with a local OpenAI API key supports resume and `set-session-id`, but not a fork |
| Codex with a ChatGPT login, keyring, or no `auth.json` | Refused | Refused | Default restarts on a host or in a private sandbox store resume a [verified rollout](#supported-managed-contexts); a local OpenAI API key supports all three, except a fork into or out of a sandbox |
| OpenCode with no provable durable database | Refused | Refused | Point `OPENCODE_DB` at a durable database (`opencode debug paths` prints the current one); otherwise `OPENCODE_DISABLE_CHANNEL_DB` must be exactly `1` or `true`, and `:memory:` never qualifies, per [OpenCode](#supported-managed-contexts) |
| OpenCode with an unlisted release/build identity | May be recorded; resume refused | Refused | Use a listed identity; Default restarts also refuse without guessing the active schema |
| Current-generation OpenCode wrapper-mediated store fork | n/a | Refused | Launch `opencode` directly |
| Terminal view fork into a sandbox, for any agent except Claude and Prime Agent | n/a | Refused | AoE can't copy the conversation into the new sandbox yet. Turn the sandbox off to fork a host session. Of the sandboxed sessions, only a Claude one in Terminal view can be forked into a host session, from the TUI or the API |
| Terminal view fork of a host Claude session into a sandbox | n/a | Refused | AoE can't copy a host conversation into a sandbox. Turn the sandbox off and fork again |
| Legacy-generation OpenCode with `session.opencode_preassign_session_id` | n/a | n/a | Preassignment stays disabled: generation alone cannot establish whether the build exposes the `/api` session-create endpoint |
| Prime Agent fork on a host terminal | n/a | Refused | Run Prime in a sandbox: it mints the child id, and only the sandbox captures it. The fork launches `prime-agent --fork <parent-id>` after AoE copies the parent's persisted transcript into the child's own sandbox store; a parent whose transcript cannot be found there refuses the fork |
| Any agent in an Apple Container sandbox | Refused | Refused | Set `sandbox.container_runtime` to Docker or Podman, per [Configuration](sandbox.md#configuration) |
| An opaque wrapper missing `session.agent_execution_as` or `session.agent_config_dir` | Refused | Refused | Declare the wrapper contract, per [Execution identity and wrappers](#execution-identity-and-wrappers) |

## Importing a Claude Code conversation

`aoe session import` requires the local Unix socket. It scans the Daemon host's
Claude Code store and honors a `CLAUDE_CONFIG_DIR` override from the CLI
environment. Use `--all` to skip path filtering. If `--launch` reports an
unconfirmed start, inspect the named Session on that Daemon before retrying.

## Pinning or resetting a conversation

Pin a terminal session to a specific native conversation:

```sh
aoe session set-session-id <session-name-or-id> <native-session-id>
```

An explicit `--store` requires the Daemon's local Unix socket. Pi/OMP transcript rebinding is host-only.
For other agents that support sandboxed pinning, keep the container running so AoE
can resolve its environment and canonical paths.

If a plugin launches the agent without declaring `resume`, AoE refuses to pin a conversation to a terminal session, or to one with a pending switch to Terminal view, because the plugin's terminal launch can't open it.

This records an assertion about the intended native target, separately from any observed conversation. The pin is sticky. If the execution context changes, restore it or explicitly rebind the intended conversation before retrying. Legacy IDs and IDs from old unqualified publishers remain unknown after migration; current configuration does not relabel them.

When a launch requests resume, AoE preserves an unknown stored ID and attempts it only when native execution resolves. A qualified capture can establish its binding. If the native resume probe fails, AoE preserves the ID and binding, records a durable failure marker, and returns `resume_failed` without starting fresh in that call. Pane exit does not prove that native history was missing or never loaded. A provider error while the agent is still running is not a failed resume probe. The probe watches a host resume for about 2 seconds. A sandboxed resume of an agent whose detection can read idle from the screen, by a manifest rule other than its hook or title, is watched for up to 10 seconds, until the screen reads idle, because the agent starts inside the container after `docker exec` does. Other sandboxed agents get the host's probe.

`launch_indeterminate` means AoE could not confirm that the agent is ready. This can happen when tmux cannot confirm which pane belongs to the launch or the pane still shows a shell at the readiness deadline. AoE preserves the existing runtime and conversation and does not send input or start fresh. Inspect the pane and restore tmux access before retrying. An explicit Stop remains available for an owned session.

When local Restart needs to retry finalization, it prints `Restart finalization is pending. Retrying…`
once on stderr and can spend about a minute waiting between attempts. It still reports
an indeterminate launch and does not send input. If verification keeps failing,
inspect the existing pane.
To replace its execution, use an explicit Restart, or Stop and then Start.
If ownership remains unproven, verify the original execution independently before taking further action.

A sandboxed resume that still has no idle-screen evidence at its deadline remains indeterminate even if the pane is alive. If the agent window is split or linked to another session, revival cannot safely replace it. Use Stop, then Start if you intend to stop the session and its panes.

Same-ID observations, including a Terminal handoff launch receipt and pane adoption,
do not clear the durable failure marker. AoE clears it after the resume probe confirms
the exact owned launch, after a qualified `set-session-id` assertion, or when it
captures a different ID.

With a retained failure marker, `Default` start or restart, automatic recovery, and send-driven revival refuse with `managed_resume_refused` and cause `previous_probe_failed`. AoE does not invoke the native agent again, choose fresh, or send the blocked input elsewhere. Attach only observes or attaches to an existing runtime; it does not replace it.

To retry the original conversation, restore its original configuration and store, then run `aoe session set-session-id <session> <native-id>`. Use `--store` with the exact store or transcript where required. This qualified assertion clears the failure marker. Sandboxed Pi and OMP do not support rebinding a transcript this way; Start does not bypass the marker for them.

With `auto_resume_on_restart = false`, a manual start or restart can start fresh under `Default`. Automatic recovery can refuse with `automatic_resume_disabled` instead of starting fresh, and send-driven revival does not substitute fresh for the failed target. To choose a separate one-shot fresh launch, use the empty-ID command below.

`aoe session start` uses the daemon's recovery decision and reuses a ready Terminal pane without relaunching it. AoE probes a native resume and checks some fresh launches pinned to an ID. An ordinary fresh launch does not run the resume probe.

For host Terminal launches, the Daemon resolves allowed environment passthrough values, including variables referenced by profile entries. Exporting a variable only in the calling shell does not supply it to an already-running Daemon. Configure the variable where the Daemon runs, then restart it through its launcher or service manager.

If AoE cannot prove that a switch to Terminal launched its own pane, it leaves the switch pending and preserves the existing pane and conversation.

To recover an unproven terminal handoff, close its exact pane explicitly in tmux
first. Then use
`aoe session set-session-id <session> <native-id> --store /absolute/native/store`,
or `aoe session set-session-id <session> ""` to select fresh. The command refuses a
live pane, an unproven corpse, an incomplete tmux inventory or an original
structured worker whose retirement is unproven. After confirmed absence, it
records a new target generation without attesting the old birth. Retry the
terminal-view switch to launch that target once and finish projection cleanup.
Selecting a target neither recovers nor deletes the original native history.

Renaming or moving a pane does not close it. If the original agent or detached work might still be running, settle that exact execution before selecting a new target. AoE refuses when it cannot verify that retrying is safe.

Older pending switches may have neither a pane receipt nor a pre-launch
inventory. AoE cannot retry those switches in place, even if the configured
tmux socket is now empty. Keep the original session and its history. Identify
and stop the original execution, including detached work, using independent
evidence. Only then open a separate session and select the original native
conversation from its verified store. If you cannot verify shutdown, leave the
switch pending and do not resume the conversation elsewhere.

An explicit pin or fork that migration left unqualified resumes against the store current configuration resolves. Agents that resolve their store or transcript before that check still refuse, for the reasons listed in [Supported managed contexts](#supported-managed-contexts). An armed pin is the exception to the rule above: no capture qualifies the binding it names.

An agent that publishes its own conversation spends the pin at launch; its recorded binding remains unqualified until a capture qualifies it. After a failed probe, a spent pin needs a new qualified assertion. An agent without such a publisher keeps its persistent `Use` pin armed. A manual start or restart can retry that exact target without another assertion only when the pin is qualified and still matches the resolved execution context. Automatic recovery and send-driven revival do not retry failed pins.

A fork is not a persistent retry pin. AoE spends the fork intent at dispatch, but can retain a pending parent association while waiting to capture an agent-minted child or verify a Claude child transcript. A retained failed probe still blocks default and automatic retry. `set-session-id` is the only way to assert a store without launching:

For an agent that declares a transcript layout (Claude Code among the bundled agents), `--store` selects its configuration directory:

```sh
aoe session set-session-id <session> <native-id> --store /absolute/native/store
```

For Pi and OMP (host sessions only), use the exact existing transcript file, not
its directory. The file's header must name the requested ID:

```sh
aoe session set-session-id <session> <native-id> --store /absolute/path/to/transcript.jsonl
```

The file must belong to the configured store. If store routing changed, restore
the original store configuration before rebinding.

Then start or restart the session. Other agents resolve their store from
configuration and reject explicit `--store` routing.

To start fresh once, including for sandboxed terminal sessions:

```sh
aoe session set-session-id <session-name-or-id> ""
```

This records fresh intent without launching or replaying a blocked message. Start or restart separately to replace the current AoE conversation association. AoE reports success only after it durably records the new association or clears the old one for an agent that publishes its ID later. This does not delete or recover the original transcript.

Automatic capture then takes over where supported. The abandoned conversation stays excluded only in its recorded agent, store, and filesystem namespace. Legacy exclusions without a known namespace remain ID-wide.

Structured-view conversations remain managed by ACP. For a terminal handoff that keeps the conversation (Claude Code among the bundled agents), AoE records the native execution resolved for the current ACP ID. A handoff whose store cannot be resolved, or which the structured worker does not share, is refused before worker teardown with recovery guidance. Other structured resume-target changes are rejected.

## Diagnosing and recovering an existing session

`Error` means an operation needs attention, not that the Agent crashed. A provider
or authentication error can leave the original Native process and conversation
usable. Historical error evidence and the current runtime observation are
separate: an ACP channel observed ready does not prove OS-process liveness, and a
lost channel does not prove process exit. A missing or not-yet-observed pane is
Unknown, not a confirmed runtime exit. Unknown identity grants no retry or Same
shortcut.

Inspect the shared diagnostic before acting:

```sh
aoe session show <session>
aoe session show <session> --json
```

CLI output, Home's preview and F5 recovery dialog, and the web recovery banner
expose the available diagnostic, blocked operation, runtime observation,
uncertainty and server-authorized actions. Stale or disconnected observations
cannot authorize a recovery. `last_error` and the recovery projection are not
durable session fields; retained Native events may reconstruct a diagnostic, but
it is not guaranteed to survive a daemon restart.

The web startup timer retains its ordinary epoch-fenced restart flow only while
no canonical recovery selection exists. A recovery diagnostic suppresses that
legacy Restart action; use only the current server-authorized recovery choices.

| Action | Effect |
| --- | --- |
| Attach / observe | Observe the existing runtime and transcript without replacing the Agent. |
| Compose retry | Start a blank composition for the existing qualified Agent, only when the server affirmatively allows it. This is not replay of the previous prompt. |
| Restart Same | Revalidate the exact qualified conversation selection and restart it, without sending previous input or a wake message. |
| Stop | Explicitly stop the currently owned runtime through the ordinary Stop admission. This does not delete its native history. |
| Fresh / launch without restore flags | Abandon pending AoE input and attachments, stop the admitted outgoing runtime, and launch without AoE restore flags. Do not replay blocked or possibly accepted input. Keep native and transcript history. |

Web terminal Attach opens a passive view of the exact observed pane, including
retained output on an Error session. It cannot type, resize, claim ownership or
start an Agent. If that pane or its selection changes, observation stops rather
than following a replacement. Refresh the session before attaching again.

Repair provider settings or authentication in the Agent before composing new
input. If the Agent reports its own retry or backoff, that remains Agent work:
AoE shows its progress rather than starting a concurrent recovery. Missing
retryability evidence does not authorize Compose retry. An uncertain earlier
prompt must not be automatically resent.

An explicit Compose retry admits at most one request at a time. A successful
response clears only the submitted composition; text or attachments edited
while that response is pending remain available. Structured Same and Fresh
recovery never send terminal dimensions or other launch-setting overrides.

For an admitted recovery, select Same or Fresh explicitly in F5 or the web
banner. The F5 dialog starts with neither action selected. CLI equivalents are:

```sh
aoe session restart <session> --same
aoe session restart <session> --fresh
```

These options require a current daemon observation, cannot be combined with
each other or `--all`, and do not override launch settings. Same refuses an
unqualified or changed target instead of choosing Fresh. A refusal preserves the
conversation association; it is not permission to resend the blocked input.

For an undeclared wrapper, restore truthful trusted global/profile
`session.agent_execution_as` and `session.agent_config_dir` settings matching the
original agent and store, then use the qualified assertion described in
[Pinning or resetting a conversation](#pinning-or-resetting-a-conversation).
Keep the recorded ID while repairing it. Explicit Fresh omits AoE restore flags,
but an opaque wrapper may independently restore its own history: this does not
promise a new native conversation.


## Forking a session

A fork starts a new, independent session from an existing session's conversation, so you can take the same history in a different direction. Only the fork is new: the original session and its transcript are untouched.

- **TUI**: the command palette's **Fork session (resume context, diverge)**, or **Fork session** on a session row's right-click menu. The dialog inherits the source working directory, group, and title. A rejected launch preserves the pending fork instead of silently starting fresh.
- **Web**: **Fork session** on the sidebar context menu of a structured session that can fork.
- **CLI**: `aoe add --fork-from <session-id-or-title>`.

TUI and CLI forks inherit the parent tool, working directory, and conversation binding; the TUI fork dialog also inherits the parent's group, whereas a CLI fork takes its group from `--group`, or from the session `--parent` names when given, which wins over `--group` (and Web **Fork session** creates a structured session with an empty group); CLI forks (`aoe add --fork-from`) also inherit the parent's sandbox setting, image, `extra_env`, and `before_start_hook_env` (`--hook-env`) instead of `[sandbox] enabled_by_default`, whereas the TUI fork dialog seeds sandboxing from configuration and project defaults. The exceptions are a Structured view fork, which runs where its source does (see below) and asks first when the source is on the host and the default is a sandbox, and a Terminal view fork of a sandboxed Claude session, which opens with the sandbox on (see below). A fork that opens in its parent's multi-repo workspace also takes the workspace's repos: its diff lists each repo. Deleting one of the two sessions leaves the workspace's worktrees, branches and folder in place; deleting the other then cleans them up under the usual [cleanup options](worktrees.md#cleanup). A qualified binding has already established the native agent and store through a qualified publication, import, or explicit recovery assertion. A raw or preallocated ID is insufficient; status detection and matching tool labels grant no authority. A raw ID that migration left unqualified is not a reason to refuse: a fork of it launches against the store current configuration resolves, under the same agent the parent row resolves to, because nothing recorded the store or the tool its parent used. A child asked for under another agent is refused before dispatch, whatever it is asked for by name. A child of an agent that declares a transcript layout (Claude Code among the bundled agents) whose tool resolves to a different store than the parent's (for example a custom agent with its own `agent_config_dir`) gets the parent's transcript copied into that store, and its binding records that store; the fork is refused if the transcript cannot be copied. A conflicting native command or user-supplied resume/fork selector is refused before dispatch whatever the binding, and for a qualified binding so is a different tool, without clearing the pending fork. `--fork-from` cannot be combined with `--worktree` / `--new-branch`, `--sandbox` / `--sandbox-image`, or `--no-sandbox`.

The child gets its own AoE ID and native conversation. The parent row and transcript remain unchanged.

A Claude terminal fork stopped before its first prompt forks from the parent again on the next start, using the parent as it is then. A fork on another account, or a host fork of a sandboxed session, uses the copy made when it was forked or moved there, which a later host fork of the same sandboxed session brings up to date. A sandboxed fork uses the one made when it first started. The start is refused if the parent conversation is gone, if the project folder or configuration no longer matches the parent, or if AoE can't read Claude's `projects` folder well enough to tell whether the fork has its own conversation. With `auto_resume_on_restart = false`, starting or restarting it gives an empty conversation instead.

A Structured view fork of a sandboxed session, from the TUI, the dashboard or the API, runs in its own sandbox with the source's image, extra env and hook env. Before the agent first starts, AoE copies the source's conversation, up to its last complete line, into the fork's store. When only a sandbox can read that file, a short-lived container with no network reads it, with Docker or Podman. A failed copy fails the start with the reason. Long tool results that Claude saved to separate files are not copied. A Structured view fork can't move a conversation between the host and a sandbox.

AoE must have verified the selected parent's conversation store and transcript
folder from inside that parent's sandbox. A saved conversation ID, current
configuration, or reconnecting to a running worker does not supply that proof.
If AoE cannot verify the selected parent's store, it refuses the fork without
changing the parent conversation or copying from a guessed store.

For an older parent that lacks this proof, keep its existing conversation
selected and leave its original sandbox and store in place. Run
`aoe acp restart <parent-session-id>` to restart the Structured worker (or start
it if stopped) without resetting the conversation. The worker loads the saved
conversation with ACP `session/load`. Once that load succeeds and AoE records
the verified store and transcript folder, retry **Fork session** on the parent.
If the load fails or the store still cannot be verified, leave the original
conversation in place and check its sandbox and store routing. Do not use
**Clear** or **Start fresh** as a way to make the existing conversation forkable.

A Terminal view fork of a sandboxed Claude session can run in its own sandbox too, from the TUI, the API with `"sandbox": true`, or `aoe add --fork-from`. It takes the source's image, extra env and hook env, and gets the conversation the same way, before Claude starts. It has to stay in the source session's folder, without a worktree or a scratch folder. It is refused while the source's sandbox hasn't moved to its own folder or its conversation is waiting to be reset, and when the conversation isn't stored on this machine. If the copy fails, the TUI and the API create no session, and `aoe add` keeps the fork so you can start it again. Turn the sandbox off in the TUI, or leave `sandbox` out of the API request, to fork into a host session instead. That also uses a short-lived container when only a sandbox can read the file.

In Terminal view, the only other agent that can fork into a sandbox is Prime Agent. See [Common managed resume and fork refusals](#common-managed-resume-and-fork-refusals).

After a Claude terminal fork copies a transcript to a different physical store, the child's prepared launch determines credential routing. The parent's default-store export provenance does not carry over.

Current-generation OpenCode store forks validate the returned child in the prepared active store after the short-lived server is stopped, before adoption. Local control requests bypass ambient proxies; provider traffic keeps the selected environment. Shutdown preserves the process group's grace period even if a shim exits first, then escalates and bounds direct-child reaping.
Launch success requires confirmation that the adopted child is durably published. A failed confirmation refuses the launch. If adoption was already saved, retry opens that child instead of forking again.
A returned parent, missing child, or unsupported route preserves the pending fork.
Automatic recovery still depends on the agent's capture capability and supported execution context; dispatching a native fork adds no new child-ID discovery path.

Forking needs an agent that can branch a conversation: claude, codex, opencode, pi, prime-agent, and omp in the supported managed contexts. Resume-only agents (gemini, vibe, copilot, cursor, hermes, kimi) and agents without resume in AoE (droid, kiro, qwen, antigravity) hide or refuse the action. A plugin can add or replace an agent's terminal fork with [`launch.fork`](../plugin-api.md).

A Structured view fork is separate from the terminal fork. It needs an ACP adapter that supports `session/fork`: the bundled Claude one, or a plugin's that sets `acp.structured_fork = true` (a takeover that omits it keeps the bundled answer). A user `agent_acp_cmd` that replaces a plugin's adapter removes the action, unless that tool also sets `agent_config_dir` and an `agent_execution_as` naming a built-in agent whose adapter forks (Claude). In a sandbox, only the bundled Claude adapter or such a user command forks: a plugin's own adapter or adapter arguments, and an agent that only a plugin provides without that command, fork on the host only. The sandbox is set up from the session's tool name, so an ACP id that differs from it needs `agent_execution_as` on the tool too.

Pi terminal forks require the same working directory and an attested host `pi` on `PATH` that supports both `--fork` and `--session-id`. AoE assigns the child id before launch. A sandboxed Pi, an unattestable wrapper, or a Pi without either flag refuses the fork rather than creating an untracked conversation. The child copies the parent's saved transcript, starting from the last persisted message. Stopping the child saves its launch-scoped transcript before clearing publication evidence; later starts resume that exact child rather than forking the parent again. Forking into a new worktree is not supported for Pi.

OMP terminal forks launch `omp --fork <parent-id>` with `--session-dir` pinned to the directory of the parent's bound transcript, so the ID resolves to that one file and the child is written beside it. The parent needs a bound host transcript recorded for the child's working directory. OMP forks run only on the host: a sandboxed OMP session, including one whose store is mounted from the host, is refused before the fork is created and does not offer **Fork session**. OMP mints the child ID, and AoE captures it from the pane once OMP publishes it. Later starts resume that child rather than forking the parent again.

## Swapping the engine on a restart

The ordinary restart dialog can change the tool a session runs. The explicit recovery dialog does not change launch settings. Session IDs live in per-agent namespaces, so swapping to a different agent parks the outgoing agent's conversation under its own tool name and starts a new one; swapping back restores what was parked.

Two tool names can also point at the same agent on different accounts, through `[session.agent_config_dir]`. That swap changes the agent's config root, so the conversation is still on disk but under the account you swapped away from. AoE carries it across: it copies the transcript into the incoming account's config root so the agent resumes where it left off, and the row keeps its conversation id, model, and effort setting, since none of those changed agent.

The carry applies only when the new tool resolves to the same built-in agent, the session has a conversation to carry, the agent declares a transcript layout (Claude Code among the bundled agents), and the incoming launch can resume it: a [takeover](../plugin-api.md) that declares no `launch.resume` resumes only in the structured view. A conversation bound to a launch that recorded no store also parks until a launch records one. Anything else takes the parking swap above.

When a restart fails because it couldn't copy the conversation, the session stays on the account it was on. Pick the new account again to retry.

The CLI reaches this swap with `aoe session restart <session> --tool <tool>`, and a terminal session's **Switch agent** row menu item in the web dashboard does the same. For a structured session, `aoe acp switch-account <session> <tool>` does the same but refuses instead of parking when the carry does not apply. An account swap that requires the conversation is also refused, leaving the account unchanged, when the conversation cannot be copied. A conversation that AoE has not yet confirmed is treated differently: if it was never written, there is nothing to copy and the swap goes ahead, and if its copy fails on a swap that does not require it, the session still moves to the new account and starts fresh there unless that account already holds a copy. A structured session parked on a rate limit continues with the interrupted prompt; see [Switching accounts manually](../structured-view/troubleshooting.md#switching-accounts-manually).

The outgoing account keeps its own copy, so swapping accounts back and forth stays continuous: the account you swap away from is the one that was just running, so on the way back its transcript replaces the older copy the earlier swap left behind. A copy the incoming account wrote more recently than the outgoing one is left alone.

Editing one tool's `agent_config_dir` entry in place is not that swap. A Claude conversation on the host whose binding recorded a store resumes there, and that store outranks the entry, so repointing or removing it leaves the session on the account it recorded and only new sessions follow the entry. A structured session resuming the same conversation pins that store without logging, and a sandboxed Claude session keeps the store its container was created with, because nothing recreates a container for an agent-config mount change; AoE still stages a fresh store at the new entry's per-session path on the next start, and the session reads that store only once the container is recreated for some other reason ([Per-session agent stores](sandbox.md#per-session-agent-stores)).

A host launch whose conversation recorded a store records a `session.store` warning when that store differs from the store a new session would take, naming the store the launch used as `launch_store`, the store a new session would take as `new_session_store`, and where that one comes from as `new_session_store_source`: `agent_config_dir`, `environment`, or `default`. Both are the resolved host locations the route already selects, so an entry spelled differently but naming the same directory as the recorded store produces no line at all. It is the only line on that target carrying `new_session_store=`, so match on that field: the same target also carries unrelated configuration warnings about entries that will be ignored. For both `aoe session restart <session>` and `aoe session restart --all`, look in the log on the Daemon host. The configured log level applies; `error` filters the warning out. See [Environment variables](configuration.md#environment-variables).

Rebinding the record with `aoe session set-session-id --store` copies nothing, so it only resumes if the target account already holds the conversation; swapping tool names as above is what has AoE copy the transcript.

## Picking up an upgraded agent CLI

Upgrading the agent binary from inside a session does not replace the process in the pane. Restart the session instead of creating a new one: press `e` (`E` with strict hotkeys) or `F5`, or run `aoe session restart <session>` (`--all` to restart every eligible session in the profile; from an agent session, the caller is skipped so the command can finish). A restart runs only `on_launch`, whose failures are warnings, and resumes the conversation while `session.auto_resume_on_restart` is on (the default). A new session runs `on_create`, whose failure [aborts creation](repo-config.md#hooks).

## Importing an existing conversation

Conversations started outside AoE can be pulled into a structured-view session from the web wizard's **Import session** tab. The tab appears when at least one built-in agent has both its CLI and its ACP adapter installed, since the import resumes through that adapter. Pick the agent, then a conversation: AoE sorts the returned conversations by activity, showing their title, working directory, and last activity. It preselects Claude when available and remembers your last pick.

Picking one creates a structured-view session in that conversation's recorded working directory and loads it with ACP `session/load`, so the prior transcript is there and you can keep going. It always uses the recorded directory and never creates a worktree or a sandbox, because the conversation only resolves on the host where it started. The original is read in place, not copied.

The list hides conversations not worth importing: ones AoE already owns, scratch sessions, and anything inside an AoE worktree directory. It returns at most 200 conversations. Resource limits can make the returned list partial even below 200; unread pages may contain newer conversations. An empty partial result does not establish that no importable conversations exist. Sessions whose directory no longer exists are hidden until you tick "show missing directories", and then shown disabled. A conversation active in the last 10 minutes, or with no recorded activity, asks for confirmation first: if it is still open in another terminal, two processes would append to the same transcript.

### Claude

Claude conversations come from the Claude Code store on disk (under `$CLAUDE_CONFIG_DIR` or `~/.claude/projects`). The tab reads `CLAUDE_CONFIG_DIR` from AoE's own process environment and consults neither `agent_config_dir` nor a recorded store, so a conversation held in the store the entry points at is not listed. Imports bind the selected store for both terminal and structured resumes; later profile routing and hook output do not replace it.

### Other agents

Every other built-in agent is asked through ACP `session/list`. AoE starts the adapter each time the picker opens and again to check the pick on create, both under the profile selected in the wizard. The adapter gets that profile's host `[environment]` and `before_session` output, and stops after listing. It never creates or loads a session in that process. For an agent whose plugin adds a proxy, only the adapter is started to list; the imported session runs through the proxy. Import is refused when your settings or the project's start that agent another way (`agent_acp_cmd`, `agent_detect_as` or a command override), because that command may keep its conversations elsewhere, and when the adapter's name or version is outside what the plugin supports. An agent that does not advertise both `session/list` and `session/load` shows "This agent can't list sessions". `agent_config_dir` is not consulted.

The list spawn runs its hooks in a temporary directory with `AOE_SESSION_ID=__list__<agent>`, while the later load runs them in the project with the real session id. Route the agent's store with values that do not depend on that context, such as static `[environment]` entries. A hook that picks the store from the project path or session id can list from one store and load from another. For pi, set a custom store with `PI_CODING_AGENT_DIR` and a wrapper with `PI_ACP_PI_COMMAND` in `[environment]`.
