# Agent of Empires

A session manager for AI coding agents. It runs many agents in parallel, each in its own persistent Session, optionally on its own branch or inside a sandbox, and lets the user watch and steer them from the TUI, the web dashboard, or the CLI.

## Language

### Sessions

**Session**:
One managed agent run together with its saved state: title, project, status, runtime, flags. The unit the user creates, attaches to, trashes and restores.
_Avoid_: Instance, agent session

**tmux session**:
The tmux server session that hosts a pane for a Session. One Session owns several: the agent pane, any Paired terminal, and any Tool session. Always write the "tmux" qualifier.
_Avoid_: session (unqualified), sub-session

**Agent conversation**:
The agent's own conversation on its side, identified by the agent's session id. Survives independently of the Session that wraps it.
_Avoid_: agent session, Claude session

**Title**:
A Session's display name. Chosen randomly from AoE2 civilization names unless the user or Smart rename sets it.
_Avoid_: name

**Smart rename**:
Replacing a Session's Title with one derived from the agent's work. Can be turned off per Project.
_Avoid_: auto-naming, agent-driven naming

**Status**:
The Session's observed activity state. Values: Running, Waiting, Idle, Error, Starting, Stopped, Unknown, Creating, Deleting.
_Avoid_: working (for Running), state

**Status detection**:
Working out a Session's Status, at one of three support levels: basic, pane parsing, or Agent hook.
_Avoid_: pane reconciliation

**Fork**:
A new Session seeded from a parent Session's Agent conversation.

**Scratch session**:
A Session with no Project. It runs in a temporary directory AoE owns.

**Group**:
A named container in the session sidebar, addressed by a slash-separated path. Can be collapsed or archived. Archived, Trash and Scratch are synthetic Groups.
_Avoid_: folder, section

**Archive**:
Soft-hiding a Session or Group. It stays restorable and shows under the Archived Group.

**Trash**:
Soft-deleting a Session. It stays restorable until purged.
_Avoid_: delete, remove, trashed shelf

**Purge**:
Permanently destroying a trashed Session and its resources.
_Avoid_: delete, hard delete

**Snooze**:
Hiding a Session until a chosen time. Expired snoozes lift on their own.

**Ignored**:
A Session managed by another Session, hidden from attention without being Archived or Trashed. It stays live, stays in the list, and accepts direct user input, which clears the marker. Non-user sends (MCP `send_to`, plugin messages and turns) are rejected with an `ignored` error until it is unignored or reclaimed. Archive, Pin, or Snooze cancels Ignore, and Archive takes precedence over it; Ignoring clears a Pin but changes no other state. Reclaiming ownership clears the manager link and Ignore together.
_Avoid_: archived, snoozed, deleted

**Managed session**:
A Session whose `parent_session_id` names the Session that created or drives it. The manager is metadata, not a bucket: the row still appears in the list even while Ignored, which only removes it from attention.

**Dismissed**:
A Session that is trashed, snoozed, archived or ignored. The "do not bother me" states as one set.

**Pin**:
A user mark that lifts a Session's workspace to the top of its header in every Client, under every sort: every Session sharing the worktree rises with it, in the order it had among them. Lifted workspaces keep the sort's order among themselves, and a header holding one does not move. Pinning cancels Archive, Ignore, Snooze and the Session's own Hidden mark, and each of them clears it. A hidden Group leaves its members' Pins alone, and pinning a member does not take it out of Hidden.
_Avoid_: favorite, star

**Hidden**:
A place in the list, not a state: a Session hidden on its own or by a hidden Group above it is listed in the folded Hidden section, below every Group and above the Archived ones. It keeps running and takes every send, and using it does not unhide it, but it goes quiet: no sound and no push, and no Client counts it for needs-you, the Hidden section included, except a window that shows that Session alone; its row keeps its marker, a plugin's in-app toast still shows, and status hooks still run. A Group's hide follows the whole Group to another Profile, not a single Session moved there. Archive and Trash outrank it while set and keep the mark. Snooze keeps it too: a snoozed Session stays in Hidden, unless the Client lists snoozed Sessions in a section of their own.
_Avoid_: dismissed, ignored

**Unread**:
A Session with output the user has not looked at since it last changed.

**Unused**:
A Session that for 3 days nobody opened and whose Agent did nothing. The Daemon decides it, and the dashboard and the TUI show it. A Session never counts while its workspace holds a Pin, while it is hidden, dismissed or needs the user, while it or one of its side terminals is open, while its Agent works or is stopped at a usage limit, while a message waits in it, or while it manages a Session in the list. Unarchive, Restore and the end of a Snooze start its days over.
_Avoid_: idle (a Status), inactive, stale

### Where sessions run

**Project**:
A registered directory in the project registry, usually a Repository, with its own defaults such as base branch and Smart rename. Scoped Global or to one Profile.
_Avoid_: saved project, repo (for the registry entry), folder

**Working directory**:
The directory a Session actually runs in. Usually a Project, a Worktree or a Workspace, but need not be registered.
_Avoid_: project path, project (for the unregistered case)

**Repository**:
A git repository on disk. The unit that Worktrees, diffs and Base branch act on.
_Avoid_: project (for the git object), directory

**Worktree**:
A git worktree and branch AoE creates or attaches for one Session. AoE-managed Worktrees are cleaned up with the Session.
_Avoid_: branch (when the worktree is meant)

**Workspace**:
A multi-repo Session's directory, holding one Worktree per Repository on a shared branch name.
_Avoid_: profile, multi-repo session, `/workspace` (the Sandbox mount)

**Base branch**:
The ref a Session's diff is compared against. Per-session override, then creation base, then Profile default, then the Repository's default branch. The Project default applies only when the Worktree branch is created and is then recorded as the creation base.
_Avoid_: PR target, diff base

**Sandbox**:
Running a Session's agent inside a per-session container with the Working directory mounted.
_Avoid_: container (for the feature), isolation

**Container runtime**:
The container engine a Sandbox uses: Docker, Podman or Apple Container.
_Avoid_: Docker (as the generic word)

**Profile**:
A named, isolated set of Sessions, Projects and setting overrides. One Profile is the default.
_Avoid_: workspace, separate workspace

**MCP access level**:
How far a Session's own `aoe` tools reach over `/mcp`: `tree` (itself, the Sessions it started and its siblings), `profile` (every live Session in its Profile) or `full`. Set by the `mcp.access` setting at global, Profile, Project and Session level, `inherit` deferring upward.
_Avoid_: permission level, scope (for the setting), role

**Access request**:
What a Session asks its user for with `request_access` (a wider MCP access level) `request_link` (a link to another Session of its Profile) `request_adopt` (to take a Session of its Profile as a child) or `find_session` (to learn the id and title of Sessions by title). The asking tool call waits for the answer. It waits in memory, one per Session, until the user grants or denies it in the Session's transcript. A **link** the user grants is stored on both Sessions and lets each reach the other at `tree`, without making either the other's parent and without approval authority.
_Avoid_: permission prompt, escalation (for a link)

**Plugin prompt**:
What a plugin's MCP tool asks the user of the calling Session to allow, from inside one tool call (`mcp.call.confirm`). It shows in that Session's transcript, separate from an Access request, and the tool call waits for the answer; the plugin applies an allowed one, the Daemon applies nothing.
_Avoid_: approval (that names an agent's tool approval), access request

**Substrate**:
The kind of place a Session runs: local, worktree, workspace, sandbox or scratch.
_Avoid_: substrate for tmux vs acp (that axis is Terminal view vs Structured view)

### MCP servers

**MCP toggle**:
A per-key on or off switch for an AoE-owned MCP server: one from the global or Profile `mcp.json`, one a plugin serves, or the built-in `aoe` server. Toggles are stored sparsely at four layers, and the first layer that has an entry for a key decides: Session, then Project, then Profile, then global, else on. A same-name server from the agent's own config or a repository `.mcp.json` is not AoE-owned and is not switched. A layer that cannot be read leaves undecided servers off.
_Avoid_: disable list, MCP enabled (that is the `mcp.enabled` setting, which turns the daemon's `/mcp` endpoint on)

**Unknown server**:
A stored MCP toggle whose key matches no current server. It is kept, never pruned, and offers a remove action.

### Agents

**Agent**:
A supported AI coding CLI such as Claude Code, Codex or OpenCode, with its registry metadata: binary, detection, launch flags, hooks.
_Avoid_: tool (that word means an ACP tool call), agent CLI

**Custom agent**:
An Agent not built in, defined only through settings. Detect-as maps it onto a built-in Agent whose detection and ACP adapter it inherits.

**ACP**:
Agent Client Protocol. The JSON-RPC protocol AoE speaks to an Agent in Structured view. AoE is the client, the ACP adapter is the server.

**ACP adapter**:
The ACP-speaking program for an Agent: native, a bundled shim, or one a plugin supplies through its `acp` declaration. The Web dashboard and the messages it shows call it the **connector**; commands, flags and settings keep `adapter`.
_Avoid_: ACP server, agent (for the adapter process)

**Proxy**:
A plugin-shipped per-session process between the Worker and an ACP adapter that translates the adapter's own `_meta` into Primitives. A plugin declares it in the `acp` table of an agent integration. It announces itself with a hello on `initialize`.

**Primitive**:
A generic, versioned `_meta.aoe` annotation core consumes in place of any agent-specific `_meta`.

**Lease**:
An expiring hold in a Primitive that keeps a Session working with no further frames; it drains on its own if the Proxy dies.
_Avoid_: lock

**Agent capability**:
A feature an Agent advertises over ACP: models, modes, thinking levels.
_Avoid_: capability (unqualified; that is the plugin permission)

**Yolo mode**:
Launching an Agent with its permission prompts auto-approved.
_Avoid_: auto-approve, unattended (that is a plugin approval class)

**Agent hook**:
A command AoE installs into an Agent's own hook settings so the Agent reports its Status to AoE.
_Avoid_: status hook (different concept), sidecar hook

**Status hook**:
A user-configured shell command AoE runs when a Session changes Status.
_Avoid_: agent hook (different concept), hook (unqualified)

**Repo hook**:
A lifecycle command declared in a Repository's own AoE config, run on Session create or launch, gated by hook trust.
_Avoid_: hook (unqualified), git hook

### Turns and views

**Runtime**:
How a Session's agent process is held: a tmux pane, or a detached ACP runner. One per Session, owned by the Daemon.
_Avoid_: container runtime (that is the Sandbox's engine), backend, mode

**Surface**:
What a Client draws for a Session, its Structured view or its Terminal view. Today a Client reaches one directly. The target is that the Daemon serves the surfaces a Session offers, reports what each can do, and a Client attaches to one (ADR 0009).
_Avoid_: Client (that is the program), frontend

**Structured view**:
A Session rendered from cards rather than terminal output: plan, tool-call cards, diffs, approvals. A Worker runtime serves one from its own ACP log; a pane runtime serves one where its agent integration feeds the transcript (ADR 0009). A Session does not need a Worker to be drawn this way.
_Avoid_: web dashboard (that is a Client), ACP-native, structured session

**Terminal view**:
A Session rendered as its raw tmux pane. Today it exists only over a pane runtime.
_Avoid_: terminal (unqualified)

**Paired terminal**:
A shell tmux session attached to a Session, on the host or inside its Sandbox.
_Avoid_: terminal (unqualified), cterm, host terminal

**Home terminal**:
Shell tmux sessions that belong to no Session: they run on the Daemon's host, outside any Sandbox, and start in the home folder. The dashboard labels it "This computer", the TUI "Terminal".
_Avoid_: host terminal, global terminal, orchestrator

**Tool session**:
A persistent tmux session running a user-configured dev tool such as lazygit in a Session's Working directory.

**Turn**:
One prompt and response cycle of an Agent in Structured view. Can be in flight, steerable, or agent-initiated.

**Turn token**:
The seq of a Turn's `TurnStarted` event, shown as `turn_seq`. A Client passes it as `if_turn_seq` so a cancel or stop applies only if that Turn is still live. A steered Prompt joins the Turn and keeps its token.

**Prompt**:
User text sent to a Session.
_Avoid_: message (the composer label), one-shot prompt (a CLI flag)

**Queue**:
Prompts held for a Session until its current Turn ends.
_Avoid_: parked, follow-up

**Steer**:
Delivering a Prompt into the running Turn instead of queuing it.

**Approval**:
A pending permission request from the Agent for one tool call, settled once.
_Avoid_: permission request, approval card

**Elicitation**:
A request from the Agent for the user, either structured input (form mode) or to open a link (URL mode). An explicit `open` resolution records consent to open the link, not completion of what the link does; a generic accept is rejected. In the Web dashboard, opening an eligible remote sign-in link leaves the Elicitation pending until the chosen action completes: the return address is delivered, or the user explicitly continues without pasting, declines, or cancels. Not an Approval.

**Wakeup**:
A scheduled re-invocation of an Agent, started by the Agent itself rather than by a user Prompt.
_Avoid_: monitor

**Attach**:
Entering a Session's tmux pane from the TUI or CLI. Unrelated to attaching a Worktree to an existing branch.

**Live-send**:
An attach mode that keeps the TUI on the home view and forwards keystrokes to whichever pane is on screen: agent, Paired terminal or Tool session.

### Processes

**Daemon**:
The `aoe serve` process. Hosts the API, optional Web serving, the Supervisor, the Reconciler, Plugin workers and push notifications. Target (#2734): always-on, required, owns all Session runtime state. Today the local TUI gets canonical Session runtime rows from the Daemon; the CLI still has direct Session-store and tmux operations.
_Avoid_: server, agent daemon

**Client**:
A program that pilots a Daemon: the TUI, the CLI or the Web dashboard. Target (#2734): reaches the Daemon only through its API, holding no Session runtime state. Today the Web dashboard and both local and remote TUI use the Daemon for canonical Session state; the CLI cutover is incomplete.
_Avoid_: surface (that is what a Client draws), frontend

**Phone app**:
The app in `mobile/`: a list of Daemons and, for each, its Web dashboard in a web view. The dashboard is the Client; the app adds what a page can't do on a phone, and never sees a passphrase.
_Avoid_: mobile client, native client

**Client-only build**:
An `aoe` build without the Daemon. It cannot start one, so it only pilots a Daemon that is already running. Target (#4504): what Windows ships.

**Pane lifecycle**:
Creating, respawning and killing the tmux sessions that host a Session's panes, and syncing their environment. Target (#3840): owned by the Daemon.
_Avoid_: tmux ownership

**Pane I/O**:
Reading and writing an existing pane without changing its lifecycle: Attach, Live-send, capture and the live preview stream. The TUI does it locally; the Daemon does it for the Web dashboard terminal.

**Remote Daemon**:
A Daemon on another machine that a Client reaches over the network. Plain Daemon means the one on the user's own machine.
_Avoid_: remote server, host

**Web serving**:
Target (#2734): a Daemon toggle for hosting the Web dashboard, not a separate process. Today the Daemon can run without Web serving; an explicit `aoe serve` request enables it.
_Avoid_: web server

**Supervisor**:
The part of the Daemon that owns the pool of Workers and tracks each one's phase.

**Worker**:
The detached per-Session process that owns the ACP adapter for a Structured view Session and outlives the Daemon.
_Avoid_: runner (the binary name only), structured-view worker

**Reconciler**:
The Daemon loop that brings saved Session state and the Supervisor's Worker pool into agreement: resume, idle stop, recovery.

**Idle reap**:
Stopping a Terminal view Session that has sat Idle past a threshold. Distinct from the Reconciler's idle stop for Workers.
_Avoid_: dormant

**Web dashboard**:
The browser Client the Daemon serves, protected by a rotating access token and an optional passphrase.
_Avoid_: PWA, web UI, structured view (that is a view, not a Client)

**Tunnel**:
A remote path to the Web dashboard through Cloudflare or Tailscale.

**Device**:
A signed-in browser login to the Web dashboard, listed in Connected Devices and revocable there.
_Avoid_: login session, subscription

**Principal**:
Target (#4394): who a request to the Daemon acts as: the local owner over the Unix socket, a Device, a Token holder presenting the access token, or a Proxy such as CityHall's. A Daemon serves exactly one human; users and accounts belong to CityHall. Today requests authenticate with a bearer token or passphrase login, and `read_only` is checked per request.
_Avoid_: user, owner, account

**Push subscription**:
A browser's Web Push registration, or the phone app's with Expo, bound to its login session and dropped when that login ends. Without a passphrase login it belongs to the access token it was made with. Each registration also carries a random id so a notification button from before an unsubscribe or re-register stops resolving.
_Avoid_: device

### Plugins and events

**Plugin**:
An extension described by a Manifest. May run a Plugin worker and contributes commands, keybinds, settings, UI slots, statuses or themes.
_Avoid_: extension, bundled plugin (that is a Trust level)

**Plugin ID**:
A dotted identifier such as `someuser.review-helper` that namespaces a Plugin's settings, storage and actions.

**Manifest**:
A Plugin's declarative descriptor, versioned by API version.

**Contribution**:
One typed thing a Manifest adds to AoE: command, keybind, setting, UI slot, status, theme.

**Agent declaration**:
A Contribution under `agent_integrations` that gives one tool its launch command, flags and ready markers, capture and reply contract, status hooks, trust record and structured-view profile, each gated by API version. Agent support migrates from the bundled `AgentDef` table to these declarations (ADR 0008).
_Avoid_: agent integration (for the entry), AgentDef

**Agent integration plugin**:
A Plugin that contributes one or more Agent declarations, plus, where the provider needs them, the agent-side extension they install and a Plugin worker for what static fields cannot express. A plugin that declares only launch detail needs neither: a launch makes no worker call, so dynamic launch logic lives in the executable the declaration's `command` names. A plugin that builds that executable with `[[runtime.build]]` still declares a `[runtime]` and the `runtime.worker` capability, because the host builds it at install; neither runs at launch.
_Avoid_: agent plugin, agent support

**Capability**:
A named permission a Plugin requests in its Manifest and is granted at install.
_Avoid_: agent capability (different concept), permission

**Trust level**:
How a Plugin was admitted: builtin or community.

**Validation**:
Where a Plugin came from: builtin, featured, community or local. Labelled "validation" in the CLI, TUI and web.
_Avoid_: trust level (different concept)

**Plugin worker**:
A Plugin's child process, supervised by the Daemon. Always qualified, to separate it from Worker.

**UI slot**:
A named mount point in the UI where a Plugin pushes state.

**Automation policy**:
Rate limits and approval classes (interactive, guarded, unattended) the Daemon applies to plugin-driven Sessions.

**Plugin-originated prompt**:
A Prompt a Plugin injected into a Session, as opposed to one the user typed.

**Event**:
One ACP state change of a Session, persisted in the Event log and replayable.
_Avoid_: key event, session update

**Event log**:
The durable, append-only, per-Topic store of Events and plugin messages.
_Avoid_: event store, ledger

**Topic**:
The partition key of the Event log. For Session Events it is the Session id; for Plugins it is any string they choose.

**Notification**:
A fire-and-forget message from the Daemon to a Plugin worker, such as a Status change. Never stored in the Event log.
_Avoid_: event (for this)

### Settings

**Setting**:
A user-facing value declared once, in one place. Every Client derives its view of it from that declaration.
_Avoid_: config field, option

**Repo config**:
Settings and Repo hooks a Repository carries in its own `.agent-of-empires` directory, layered over Profile and global Settings.
_Avoid_: repo override, project config

### Board

**Board**:
The Web dashboard view that lays Sessions out in Columns. One Board spans every Project; Dismissed Sessions are not on it.
_Avoid_: kanban, lanes view

**Column**:
A lane on the Board, either a Stage column or a Signal column, never both. Order on the Board is left to right and doubles as Signal priority.
_Avoid_: lane, bucket

**Card**:
A Session as shown on the Board. Sits in exactly one Column.
_Avoid_: approval card (different concept)

**Stage**:
The Column a user placed a Session in by hand. Sticky: it holds until the user moves the Card again.
_Avoid_: status, state, phase

**Signal**:
A transient condition on a Session raised by a Rule, such as a pending Approval or a PR with changes requested. While any Signal is active it decides the Card's Column; when it clears the Card returns to its Stage.
_Avoid_: alert, flag, automated status

**Rule**:
A predicate over a Session that, when true, raises a Signal for one Signal column. Rules only read; they never change a Stage.
_Avoid_: automation, trigger, filter
