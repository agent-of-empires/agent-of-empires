# Structured View Troubleshooting

A field guide to the structured view's failure modes. For the day-to-day interface see [Interface](interface.md); for the security model and what survives a restart, see [Structured View Internals](../development/internals/structured-view.md).

## Prerequisites

### `aoe acp doctor` says Node is missing

Install Node.js 22 or newer (`brew install node`, `apt install nodejs`, `nvm install 22`) and re-run `aoe acp doctor`. For a non-standard location, set `AOE_ACP_NODE=/path/to/node` or `acp.node_path` in `config.toml`.

### An adapter is missing or too old

For the adapters aoe pins (Claude, Codex and Pi), a Session start installs aoe's own copy when it is missing or predates this `aoe` build. If that fails, the session stops with "Couldn't set up `<adapter>`" and the reason: no network, a proxy npm can't reach, or the `claude` or `codex` CLI missing from `PATH`. Fix the cause and **Retry**, or run `aoe acp doctor --fix --adapter @aoe:<adapter>`. With `acp.auto_install_adapters` off, the session asks for that command instead. The start banner names the fix for each case: that command, a missing entry in `AOE_ACP_ADAPTERS_DIR`, or an `AOE_ACP_NODE` too old to run the adapter. With `AOE_ACP_ADAPTERS_DIR` set, neither a start nor `doctor --fix` installs aoe's own adapters: put the adapter back in that directory, or unset the variable. A plugin's declared adapter still installs. A version or protocol card saved before this build offers only **Check again**, which installs aoe's copy; it first names `aoe acp doctor --fix --adapter @aoe:<adapter>` when automatic installs are off, or the prebuilt copy to replace when `AOE_ACP_ADAPTERS_DIR` is set.

aoe refuses to start a session whose adapter is below the version floor: one in a sandbox image, or one `session.agent_acp_cmd` points at. The dashboard shows this as a compact card at the end of the transcript. It names the Agent and the installed and required versions, and shows two actions: the fix this dashboard can make, or **Use Terminal view** where the fix happens elsewhere, then **Copy update command** when there is a command to run by hand. **Details** holds the other actions and numbered steps that follow what this dashboard can do:

- **An npm adapter, with installs allowed:** **Update & restart** runs the agent's `npm install -g` on the host as the daemon user and respawns, queueing every other session blocked on that adapter for a respawn too. In a sandboxed session the same button installs inside the session's container instead. That fixes this session only; for an adapter that comes with the sandbox image, refresh the image so new sessions don't hit it. No sandbox image has the connector a plugin pins, and nothing installs it for you: a new container, or a plugin update that changes the pin, runs the image's copy until you install it again. The dashboard offers that when the image's copy is missing or too old for the plugin. If the install fails, the card shows npm's exit code, or why there is none, with **Try again**, the command to run by hand, and npm's output under **Details**.
- **A plugin's connector AoE refuses:** the card and the start banner give the reason and offer no install. When the plugin's files are not the ones you approved, run `aoe plugin update <id>` where the Daemon runs, or, for an id outside `aoe.*` and `agent-of-empires.*`, approve them in the TUI's plugin manager, then **Check again** or **Retry**. When the plugin pins a connector AoE can't install, only its author can fix it. The raw cause is in the Daemon's log.
- **A saved connector error after restarting the Daemon:** when AoE cannot identify which connector failed, it offers no install command. Choose **Check again** to start the agent and identify the connector to repair. A new start can confirm the target even if the connector is missing and cannot start. The dashboard offers repair commands only when the Daemon can confirm them.
- **Installs not allowed yet:** step 1 is to turn on `acp.allow_agent_install`, and the button stays disabled until it's on. The setting is **off by default**, because a global install runs the package's lifecycle scripts as the daemon user. It is `local_only`, so the dashboard can't turn it on: enable it from the TUI settings (Advanced) or the config file. The card notices the change when you come back to the tab.
- **A sandbox container that isn't running:** for an npm adapter, **Start the container** first; the update comes back once it runs. For an adapter you install by hand, step 1 is **Check again**, which starts the container so the command can run inside it.
- **Not installable from here:** the command to run by hand, with **Copy**, or a pointer to the plugin's documentation when AoE knows no command. Then **Check again**, which respawns the worker and re-runs the version check.
- **A sandboxed session, in any of these states:** **Recreate container** restarts the session on a new container from the current local image, after the same confirmation as **More > Recreate container** in its context menu. Anything outside the working directory and the mounted folders is lost. See [Sandbox](../guides/sandbox.md#available-images).
- **Read-only and CityHall dashboards** show the command only. Restart the agent from the TUI.

### A sandboxed session's container is gone

When a sandboxed session's container is removed while its agent runs, the agent can't restart in it, so the session stops with a card at the end of the transcript saying the container is gone, and it waits there. Queued messages stay queued, restarting `aoe serve` doesn't start it, and a plugin's scheduled message is refused, until you start the session or choose **Recreate container**. If the same container exists again, a queued message starts the session, and so does the next message or an `aoe serve` restart; with nothing queued, it doesn't start by itself. A container removed while no agent runs isn't noticed: the next start builds a new one without asking. **Recreate container** builds a new one from the current local image, after the same confirmation as **More > Recreate container**, and the session starts again. **New Session in** _Project_ opens the new session dialog for the same Project and Agent instead, with Group empty. Sending from the dashboard is blocked until then, and a message sent from the TUI or CLI is queued, because a send would start the session on a new container without that warning. Read-only and CityHall dashboards ask you to have the owner recreate it. Recreate isn't offered for an archived or trashed session, or one that's being created or deleted, so the card says to unarchive it from the sidebar, restore it from Trash, or wait first.

### "Failed to start structured view agent" while the adapter is installed

aoe runs Claude, Codex and Pi only from its own copy, and a plugin-declared adapter only from the plugin's own copy, so for those run `aoe acp doctor`, which names what is missing: the agent CLI, Node, or the copy itself. The start banner names the same cause and offers Retry, never a global npm install. For any other adapter, `aoe serve` captures the launching shell's `PATH` at startup. If the adapter lives under a node-version-manager directory (nvm, fnm, mise, asdf) and the node version on the daemon's `PATH` does not match, the spawn fails with `No such file or directory`. Restart `aoe serve` from a shell where `which <adapter>` resolves, or symlink the binary into `/usr/local/bin` or `~/.local/bin`.

### Native binary launch failure

A banner reading `Claude Code native binary at ... exists but failed to launch` means the adapter found its bundled native sub-binary but the kernel rejected `execve`. Reinstalling the adapter does not help. The causes:

1. **Architecture mismatch.** The filename ends in a target triple (`...-linux-arm64/claude`); if the host or container reports a different `uname -m`, the loader refuses it. Most often an arm64 host pulling an amd64 image without `--platform`.
2. **Missing dynamic loader or old glibc** in a slim base image. `ldd <binary>` inside the container reports the gap.
3. **A `node_modules` bind-mounted across architectures.**

Use **Open agent log** on the banner, or `aoe acp logs --session <id>`, for the verbatim adapter error, and compare `file <binary>` with `uname -m` inside the container. Fix it by re-pulling the image with `--platform linux/<host-arch>` or installing the adapter inside the container rather than bind-mounting it.

## During a session

### "Project path no longer exists"

The session's working directory was renamed, moved, or deleted out from under `aoe serve`. Three ways back:

1. **Restart `aoe serve`.** For a managed worktree moved with `git worktree move`, the daemon repairs `project_path` from `git worktree list` at startup. That does not cover a plain `mv` (see the [worktrees guide](../guides/worktrees.md#when-the-directory-moves-outside-aoe)), does not happen while the daemon keeps running, and is skipped on a read-only daemon.
2. **Restore the directory** at the path the banner names, then click **Retry**. Transcript continuity is preserved.
3. **Stop the daemon and edit `project_path`** for the session in `sessions.json` (and `worktree_info.branch` if the branch was renamed), then start it again. History and `acp_session_id` are preserved.

### Agent stopped responding to cancel

If the agent ignores `session/cancel` mid-tool, aoe restarts the worker and resumes the transcript, showing a banner until the respawn lands. Follow-up prompts the daemon refused while the original turn was in flight appear as amber "Rejected" pills with a Retry button.

### Tool card stuck "running" after a stop

Stopping mid-tool settles that card into a muted **stopped** state: the timer freezes and the badge leaves "running". That is deliberate, since "stopped" is neither done nor failed and the tool's real outcome was never reported.

### "Force end turn" button under the spinner

If the agent finished but the spinner keeps rattling, a **Force end turn** button appears beneath it; clicking it clears the spinner and cancels the agent. It only appears for a silent model with no tool running, and the view auto-recovers on its own if you do nothing. It stays hidden while a tool is in flight, while a question or approval card awaits you, and during a `/compact` (where the spinner reads "Compaction in progress" instead), because compaction runs for a minute or more with no output and force-ending it would discard the summarization.

### A `/compact` ran while the session was idle

`claude-agent-acp` 0.101.0+ compacts a session on its own 54 minutes after the last request, when that request used the 1h prompt cache, the context holds at least 200k tokens, and nothing is running. The transcript shows it as a normal compaction that ends without a prompt from you. To turn it off, set `idleCompaction: false` in Claude settings (`autoCompactEnabled: false` also stops it).

### "Restarting worker" after a turn looked done

Some adapters finish a turn, stream the final message and end-of-turn usage, but never send the protocol's turn-complete acknowledgement. When the usage arrived and no background or scheduled task was running, the daemon ends the turn cleanly. A genuine stall still restarts the worker and shows the banner; the transcript is preserved either way.

### The view feels stuck with no events

- Read `aoe acp logs --session <id>`, or **Open agent log** on the red startup-error banner.
- Check the connection chrome at the top of the view for reconnect status.
- A new session whose agent hasn't started after 30 seconds offers **Restart** on its startup line, which replaces the start in progress. A message you sent while it was starting is delivered once after Restart. If the replacement fails to start, that message is stopped; send it again once the agent is ready.
- A repeatedly-failing worker is parked with a red "session parked" banner: retry from the dashboard or run `aoe acp restart <session>`.
  `aoe acp restart` rejects a blank `AOE_DAEMON_URL` instead of selecting the local
  Daemon. Unset the variable to use the local Daemon.
- A banner that says AoE can't open a folder is a permission problem, not a connector one. A sandbox container runs as root and can leave folders only root can open. If the banner shows a `chown` command, run it where the Daemon runs. If not, give the Daemon's user access to the folder it names without changing its owner, because the Agent may need to keep it: use `chmod u+rwx` when the Daemon's user already owns it, or an ACL (`setfacl` on Linux, `chmod +a` on macOS) when another user does. Then retry.

The view auto-reconnects with exponential backoff if the WebSocket drops and resumes the transcript where it left off. A **Reconnecting…** line shows only once a drop outlasts two seconds, and not while the dashboard's Daemon unreachable banner already says so; once the attempts are exhausted, a **Connection lost** card at the end of the transcript offers **Reconnect**, and returning the tab to the foreground reconnects immediately. The card doesn't show while the Daemon itself is unreachable, since its banner says so; while an out-of-date adapter or a gone container has its card, **Reconnect** shows in the line above the transcript instead.

### Approval card vanished without resolving

Approvals expire after `approval_timeout_secs` (default 300). The agent receives a structured cancellation and typically asks again. Raise the timeout if your approvals legitimately take longer.

## Rate limits and agent hand-off

When the active backend hits an account-level limit (rate, usage, five-hour, weekly, or billing), aoe parks the session rather than respawning into the same limit. A banner above the composer shows the reset time, or the agent's own wording when it reported no clock, and whether auto-resume is on. **Try again** respawns the same agent now, for when you've added usage; once the reset has passed with auto-resume off, it reads **Resume now**. **Switch Agent** appears when another installed agent is allowed to take over. It opens a picker over those agents only, switches on confirm, and pre-fills the composer with a recap of the prior conversation (including the prompt that triggered the limit). Review and send it yourself; nothing is auto-sent.

### Auto-resume after reset

To stay on the same backend instead, opt in. The banner's **Turn on** link opens this setting for the session's profile:

```toml
[acp]
rate_limit_auto_resume = true
```

Resume fires once the reset plus a 15-second cushion passes, and the reset time survives an `aoe serve` restart. The reset is the one the agent reported or, failing that, the one the limit message names. With neither, the first retry is an hour after the park and each further attempt waits twice as long (1h, 2h, 4h, 8h, 16h), so a quota exhausted for days is retried on a matching schedule. The park survives a resume that fails to start.

Each resume re-sends the interrupted prompt, so it gives up after five re-sends that all come back rate-limited, spanning 31 hours. The banner then reads "Auto-resume stopped" and the session stays put. Recovering from the park resets the count, as do a completed turn and an agent switch; manual **Try again** and **Resume now** retries never count against it.

### Switching agents manually

The same hand-off is available any time, which is how you return to the original agent after a rate-limit switch.

- **Web**: right-click the session and pick "Switch agent". The picker lists built-in agents only.
- **CLI**: `aoe acp switch-agent <session> <target>` (`aoe acp agents` lists the target keys; `--model <name>` overrides the model it starts with). A custom agent with an `agent_acp_cmd` is a valid target even though neither surface lists it.

The transcript divider reads `Switched structured view agent from <from> to <to> (manual)`, distinct from the `(rate_limited)` one the recovery flow emits.

### Switching accounts manually

An account is a tool name with its own `[session.agent_config_dir]` entry (see [Swapping the engine on a restart](../guides/session-resume.md#swapping-the-engine-on-a-restart)). `aoe acp switch-account <session> <tool>` restarts the worker as that account and keeps the conversation: the transcript is copied into the new account's store and the worker resumes it. The same swap is `aoe session restart <session> --tool <tool>`.

In the web dashboard, **Switch account** sits in the usage-limit banner next to **Try again** and in the session's sidebar menu. It opens a picker over the configured tool names that can take the conversation over (names only; `agent_config_dir` paths stay in the aoe config and are not editable from the web), explains the transcript copy and the uncached first turn, and restarts on confirm. A refusal is shown as the server worded it, and nothing changes. The dialog shows the current tool and the label and plan the agent reported, never the email.

- A session parked on a rate limit continues with the interrupted prompt as its next turn, once, and the park's auto-resume budget is disarmed like a manual **Try again**. A session that is not parked gets no new turn.
- `switch-account` refuses and changes nothing where the swap would start a fresh conversation: the tool runs a different agent, the agent declares no transcript layout (Claude Code is the bundled agent that does), the session has no recorded conversation or bound it to a launch that recorded no store, a terminal session would move to a launch that cannot resume (a plugin takeover with no `launch.resume`), or a sandboxed session still has its store move pending. `restart --tool` keeps the parking swap in those cases.
- The first turn on the new account re-reads the whole context uncached, because the prompt cache belongs to the account.

### Automatic account failover

With a second account of the same agent, a rate-limited session can continue on it instead of waiting for the reset. Give each account its own `[session.agent_config_dir]` entry and map each custom name to the built-in agent with `[session.agent_detect_as]` (see [One CLI, two accounts](../guides/configuration.md#one-cli-two-accounts)); a name without both is ignored. Then opt in per profile, and list the accounts to use in order:

```toml
[acp]
rate_limit_failover = true
rate_limit_failover_accounts = ["claude-a", "claude-b"]
```

When a host session parks on a rate limit, the first listed account other than its own that is not known to be limited takes over. The session swaps exactly as in [Switching accounts manually](#switching-accounts-manually): the conversation is carried over, and the interrupted prompt is re-sent once as the next turn. The timed auto-resume does not also fire for that park.

- The swap starts within a couple of seconds of the park. Until it lands, the session list carries `rate_limit_failover_to` with the account it is moving to, so a client can show the switch instead of the choice. The field is absent when failover is off, already tried, or no account has headroom. A session parked while the whole pool was limited fails over on a later pass once an account frees up, as long as its timed resume has not fired.
- Limits are remembered per account, by its config directory, and shared by every session. A limit on one session's account keeps the other sessions from failing over into it, and an entry lapses at the reported reset, or earlier once any session finishes a turn that reached the model on that account (except a window of one model, such as a weekly Opus limit). Each quota window the agent names (five-hour, seven-day) keeps its own deadline, and an account has headroom again only once every window has reset. An account that turns out to be rate limited when the session moves to it gets that limit recorded against itself, and the session stays on its own park and tries the next account. With the failover on, a park with no reset from the agent or its message follows the one-hour, doubling schedule of auto-resume, unless its account already has a reported deadline in force for the same window, which then applies instead; an estimate never shortens a reported deadline.
- An account that fails to log in (a worker failing with `Authentication required`) is skipped for an hour.
- Names that run another agent than the session, or have no `[session.agent_config_dir]` entry that resolves, are ignored with a warning: a pool account never falls back to the environment or the default directory.
- The normal banner stays, and nothing changes, for sandboxed sessions, agents that declare no transcript layout (Claude Code is the bundled agent that does), a session with no recorded conversation, and when no listed account has headroom. A pool that is entirely limited leaves the session parked, and the banner and the Switch account dialog say that no other failover account is free and which one is known to free up first, if any (`rate_limit_pool_exhausted` in the session list); with `rate_limit_auto_resume` on (default off) it waits for the reset under the usual auto-resume budget and ends in "Auto-resume stopped".
- At most two failover restarts run at once; others retry on the next pass.
- A swap that fails for a reason that may pass (a worker still stopping, a failed start) is attempted up to three times in all, with a growing delay between attempts, and the account change is undone so the session stays on its own account. After that, or after a refusal by design, the session stays parked, and the usual auto-resume schedule applies if `rate_limit_auto_resume` is on.
- The session stays on the new account until it is started or restarted; see the preference order below for moving back.
- The setting is local-only: the web dashboard does not show or write it.

#### Using the pool as a preference order

With `rate_limit_prefer_first_account = true` next to `rate_limit_failover = true`, the list order decides where sessions run. Put the smallest plan first and the largest last, so the largest stays the fallback. Every account needs its own `[session.agent_config_dir]` entry, the built-in `claude` too, or the pool ignores it:

```toml
[acp]
rate_limit_failover = true
rate_limit_prefer_first_account = true
rate_limit_failover_accounts = ["claude", "claude-small", "claude-large"]

[session.agent_detect_as]
claude-small = "claude"
claude-large = "claude"

[session.agent_config_dir]
claude = "~/.claude"
claude-small = "~/.claude-small"
claude-large = "~/.claude-large"
```

- A new structured host session, a start or restart of one on a pool account, and a prompt that wakes one, runs on the first listed account that is not known to be limited or logged out. A session that failed over to a later account moves back up on its next start, restart or wake once an earlier account has reset. Sessions a plugin creates start and stay on the agent it names, and so do sessions created with their own launch command while both settings are on. When every account is limited, or the move cannot carry the conversation, the session stays where it is.
- Naming one account of the pool when you create, restart or switch the account of a session pins the session to it: the order no longer moves it. Choosing the agent the pool stands for, its first built-in agent such as `claude` or its first account when it lists no built-in one, frees the session again and lets the order pick.
- Forks and imports created while both settings are on are pinned to the account their conversation was recorded on. Older ones are not pinned: one that never started stays put until its first start has seeded its conversation, and from then on it moves on its next start, restart or wake like any other session.

You are responsible for complying with the agent provider's terms for the accounts you configure.

## `/clear` collapsed earlier turns

`/clear` wipes the model's context on the adapter side but preserves the visible transcript: the view appends a "Conversation cleared" divider, resets the plan, mode, approvals, and usage, then folds everything above the divider behind a `Show N earlier turns` banner. The slash palette and mode picker stay populated.

For claude and codex a clear starts a genuinely new agent conversation rather than clearing in place, so it survives a worker restart: after an idle-out or daemon restart the next prompt resumes the post-clear conversation. The trade-off is that a clear is refused while background sub-agents or tool calls are still draining, since switching conversations mid-drain would file their output under the new one. Wait and send it again. A clear can also fail outright if the new conversation cannot start (an MCP server that will not re-initialize), leaving the existing conversation untouched.

A `/clear` queued mid-turn (or an agent's alias, such as `/new`) fires as its own send when the turn ends, so `foo`, `/clear`, `bar` lands as three prompts; the queued strip shows an amber `fires separately` divider between rows landing in different sub-batches. The session cost in the composer footer counts from the most recent `/clear` or `/compact`, not the session's lifetime.

## Diff viewer is blank

If the Changes panel shows a file's header but no diff body, with no error and a clean console, a page-restyling browser extension is almost certainly overriding the styling: the diff renders into a shadow DOM and "dark mode for every site" extensions reach into it and make the rows invisible. This is most common on Firefox. Confirm in Troubleshoot Mode, then disable the extension for the dashboard or allowlist the dashboard's origin.

## Editing settings asks for the passphrase again

Day-to-day flows (prompts, cancels, approvals, mode switches, worker restarts, terminal attach) never re-prompt; editing persisted config does. See [step-up elevation](../guides/web-dashboard.md#security).

## Sharing debug logs

`AOE_LOG_LEVEL=debug` writes agent stderr verbatim to `debug.log` in the app data dir. Common API-key shapes (`sk-...`, `ghp_...`, `AKIA...`, `Bearer <token>`) are scrubbed before they hit disk, but the scrub is best-effort: a hand-rolled secret with no recognizable shape passes through. Skim the file before attaching it to a bug report.
