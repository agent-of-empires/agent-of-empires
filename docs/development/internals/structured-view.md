# Structured View Internals

Contributor reference for the structured view (ACP) subsystem. Users want the [Structured View overview](../../structured-view.md) instead.

aoe is the ACP *client*; each agent (Claude Code, Gemini, Pi, ...) is the *server*. The daemon (`aoe serve`) supervises one detached worker per session and brokers the protocol between that worker and the web and TUI clients.

## Data flow

One Session has one runtime, and the runtime decides who owns the agent process. A **worker runtime** puts the agent on the runner's stdio (Structured view). A **pane runtime** puts it in a tmux pane (Terminal view). Everything below the daemon is exclusive to one of the two.

```
Client surfaces                  Daemon (aoe serve)                  Runtime

  TUI  ──┐                    ┌──────────────────────┐
  Web  ──┼── HTTP + WS ──────►│ supervisor            │
  CLI  ──┘   (REST writes,    │ acp_event_store       │      ┌──────────────────┐
             WS reads)        │ acp_events_tx         │─────►│ aoe __acp-runner │
                             │ acp_ws fold per conn  │ ctl  │  (detached,      │
                             └──────────────────────┘ v5   │   outlives the   │
                                        │ <id>.control.sock  │   daemon)        │
                                        │                    └────────┬─────────┘
                                        │                             │ ACP JSON-RPC
                                        │                             │ over stdio
                                        │                    ┌────────▼─────────┐
                                        │                    │ agent (claude,   │
                                        │                    │ codex, pi)      │
                                        │                    └──────────────────┘
                                        │
  TUI  ── attach/capture ──────────────►│ tmux session <id> ── pane ── agent TUI
  Web  ── terminal WS ─────────────────►│ (pipe-pane for status, send-keys to write)
                                        │
                                        │◄── integration-<plugin>.json ── plugin worker
                                        │    (status; prompt by the TUI) (agent extension
                                        │                                or provider store)
```

The worker path and the pane path are alternatives for the same Session, not layers. A worker runtime has no pane to attach to, and a pane runtime has no control socket to prompt through.

### Read path (worker runtime)

```
agent ── ACP notification ──► runner ── ControlBody::Notify ──► seq ──► acp_events.db
                                                                              │  (persist)
                            control cache fold, then acp_events_tx broadcast ◄┘
                                                                              │
                    ┌─────────────────────────────────────────────────────────┤
                    ▼                                                         ▼
          each WS connection                               acp.event_listener in the daemon
          folds AcpState + TranscriptModel                 (status, unread, session id,
                    │                                      smart rename, idle reap)
                    ▼
   protocol ▸ event frames ▸ reduced_state ▸ transcript_snapshot / transcript_delta ▸ heartbeat
```

One ordered stream per Session, folded per connection and once more inside the daemon. The supervisor allocates `seq` under the session's counter before publishing (`src/acp/supervisor/mod.rs:1182`) and the sink records the event at that `seq` before folding the control cache and broadcasting it (`src/acp/supervisor/sink.rs:531-570`), so a live frame and its replayed copy carry the same `seq`. A record that fails is not published as itself: the sink substitutes an `AgentStartupError` at that `seq`, so the gap is visible rather than silent, and a reconnect still rebuilds from retained rows instead of trusting its cursor. What each projection carries is in [Who owns the state](#who-owns-the-state).

### Write path (worker runtime)

```
client POST /api/sessions/{id}/acp/prompt
        │
        ▼  acp::dispatch::decide(state, worker liveness)
   Sent │ Steered │ Queued { WorkerDown, IntegrationLost, Cancelling, Compacting, ... }
        │                                          │
        ▼                                          ▼
   supervisor ── ControlBody::Prompt ──► runner ── session/prompt ──► agent
        │                                    │
        │◄── PromptStarted { prompt_req_id } ─┤
        │◄── PromptCompleted { outcome } ─────┘       (turn end, error, or aborted)
        ▼
   seq'd event, broadcast, status recompute

approvals and elicitations run the other way on the same channel:
agent ── ServerCall{session/request_permission} ──► daemon ── Event::ApprovalRequested{nonce}
      ◄── ServerResult / ServerError ──────────────  daemon ◄── POST /acp/approvals/{nonce}
agent ── ServerCall{elicitation/create} ──────────► daemon ── Event::ElicitationRequested{nonce}
      ◄── ServerResult / ServerError ──────────────  daemon ◄── POST /acp/elicitations/{nonce}
```

The daemon, not the client and not the runner, decides prompt disposition and owns the queue, because it is the only party that knows worker liveness, turn flags and rate-limit parks.

### Reconnect and replay

```
WS connect (?since=<seq>)  ──► subscribe acp_events_tx  (before the replay)
                           ──► page replay from acp_events.db, folding from seq 0
                               and forwarding only seq > since (512 rows/read)
                           ──► after the drain: reduced_state + transcript_snapshot
                           ──► live loop
```

Subscribing before the replay is what makes the snapshot and the live stream overlap instead of gap; the fold is idempotent against that overlap. A cursor below the retained window is the ordinary case: one `cursor_outside_retained_history` frame, then a rebuilt snapshot. A drain that cannot finish is a different case and closes the socket with `replay incomplete`, so the Client reconnects instead of folding a partial history. This is why two Clients of one Session stay in sync without talking to each other: they share a cursor space, not a socket.

### Why a Session has one runtime

The agent conversation has one writer. On the worker runtime the runner holds the agent's stdin and stdout and owns every JSON-RPC id. On the pane runtime the tmux pane holds the agent process and the agent owns its own interface. Two runtimes on one Session would put two processes on one native conversation, which is the condition the terminal handoff code exists to avoid crossing.

```
                 one native conversation (store on disk)
                          ▲                    ▲
               writes     │                    │     writes
        ┌─────────────────┴───┐        ┌───────┴─────────────┐
        │ runner + agent      │        │ tmux pane + agent   │
        │ (Structured view)   │        │ (Terminal view)     │
        └─────────────────────┘        └─────────────────────┘
                    mutually exclusive per Session
```

### Pane runtime: what a structured surface reads and answers

A plugin's `integration-<plugin>.json` carries status and any pending approval or question. The [pane approval broker](../../../src/server/api/acp/pane.rs) projects approvals on the Session row for every Client, using a `pane-` nonce tied to the reported prompt. The TUI reads the snapshot to draw the dialog but posts its decision to `POST /api/sessions/{id}/acp/approvals/{nonce}`. That endpoint routes worker nonces to the ACP responder, not the pane.

The pane broker writes the plugin's reply file before sending its wake keys. While the report still names the prompt, the row shows `accepted_decision` and `retry`. A retry can only repeat that decision. It writes a new response id and sends the keys again. A plugin without a reply transport publishes no approval. Questions still go through the pane and have no published nonce.

A surface is not a runtime. It carries what the producing runtime exposes through its plugin declaration: a structured surface of a pane runtime can have a transcript, plan and approvals, while a terminal surface of a worker runtime has nothing to attach to, because no process holds a terminal for it. Prompts are the gap: `decide` queues `WorkerDown` only when the worker is neither running, nor idle-dormant, nor rate-limit parked (`src/acp/dispatch.rs:38`), so an idle-dormant worker is woken by the send and a pane runtime, which has none of those, is always queued, and only the worker drain delivers a queue. The pane runtime's composer needs its own delivery path.

## Worker lifecycle

Workers are detached `aoe __acp-runner` processes that outlive the daemon. `aoe serve --stop` drops the connection without terminating them, and a later daemon reattaches over the control socket, so in-flight turns survive a daemon stop, crash, suspend, or build-only update. `aoe acp stop|kill <session>` terminates one deliberately.

Each runner registers at `<app_dir>/acp-workers/<session_id>.json` (pid, socket path, cached ACP session id, `build_version`, `runner_version`) beside its `.control.sock` and `.log`; `aoe ps --acp --dead` lists them. At start the Daemon deletes the logs of sessions no profile holds any more, unless a worker record remains. The runner terminates the ACP protocol: it owns the handshake, the turn, and every JSON-RPC id on the agent's stdin, while the daemon speaks a length-framed control protocol over the control socket. Notifications and turn completion share that one ordered channel, so a turn's terminal event cannot overtake the chunks before it. That wire order is not an application-event completion barrier: asynchronous SDK notification dispatch can lag terminal or handshake bookkeeping.

Invariants worth knowing before touching this code:

- **One owner per generation.** Every spawn, attach and respawn has a local lease epoch tied to its captured runner generation. Shutdown, the reaper, the drain task and the reconciler refuse stale authority. A spawn completing after a stop tears its own runner down instead of installing it. Stop remains pending until physical runner and scope retirement is proven, holding prompts and refusing resumes while the reconciler retries.
- **Runner and control protocol versions track different contracts.** The registry version defines process ownership; the control protocol defines what attachment can prove. A v5 runner is automatically replaced only when its identity and inactivity are proven. Without a live runner, an unclosed legacy turn gets a terminal event before a new runner loads the retained conversation. No old prompt is replayed.
- **Process-group termination.** Runners are group leaders via `setsid`, and every termination path signals the group, so the node wrapper and SDK child die with the runner rather than reparenting to PID 1. Prefer the verbs over `kill -9`, which leaves the runner no chance to clean up.
- **Self-termination watchdog.** A runner polls its own registry record and exits when abandoned: record gone, superseded, or detached from any daemon past a 48h retention window (reset on reattach). This is the backstop for a daemon that dies without killing its runners.
- **Detach buffer.** Only agent notifications and `PromptCompleted` survive a detach, in a queue bounded by frame count and encoded bytes that sheds the oldest first. Delivery is best effort, not durable or exactly once. Reverse calls outstanding at detach are cancelled toward the agent and queued replies are dropped; within the admitted native session `terminal/release` is idempotent cleanup, so it needs no tombstone.
- **Native-session admission.** Only lifecycle results select native identity; notification and callback metadata never do. Unrelated updates are ignored and unrelated session callbacks are rejected before any transcript, permission, filesystem, or terminal effect. While identity is pending, retained notifications are bounded by the runner's detach-queue ceiling, so a reattach admits the whole flushed backlog and an overflow fails the connection rather than publishing a partial replay. Stored history is never rewritten by the guard.
- **Launch authority.** Preparation pins the native profile, title, lifecycle generation and provider under owned namespace, submission and instance exclusion. Startup is reserved before those preparation guards are released; hooks and readiness never run while holding them. Blocking admission owns its namespace guard through native checkpoints, including caller cancellation.
- **Producer-owned cancellation.** Spawn records exact process identity before awaiting readiness; attach captures original identity and scope at admission. Cancellation wakes connection and handshake work. Abort closes the captured control socket and bounds task join; the supervisor retains physical retirement.
- **Replay completion.** The SDK must consume the exact closing marker, and forwarding must confirm that marker. Either may finish first.
- **Borrowed attachment.** Before installation, timeout or waiter drop releases only the attempted connection and reservation. Retry preserves the original runner and turn. Explicit stop claims the captured original before waking its handshake. A captured stop may displace an uninstalled observer, never an installed replacement.
- **Exact scope retirement.** Scoped runners persist their exact transient unit alongside PID and generation; unscoped and unresolved ownership are distinct. Explicit stop waits for only the captured unit to stop and become empty before settling. Rejected or timed-out scope retirement keeps its lease and retry debt, even after the leader exits. A SID wildcard never authorizes ACP retirement or recovered purge cleanup.
- **Callback parity and replay accounting.** Session-scoped filesystem, terminal, and permission callbacks wait for that announcement with either named or positional parameters, while request-scoped elicitation stays independent of session authority. Pending replay charges each original control frame, its four-byte prefix included, against the runner's 4096-frame / 128 MiB budget; typed re-serialization can expand native JSON and is not a substitute.
- **Mid-turn reattach.** `ResumeSession` adopts the runner's committed session identity and never sends ACP `session/new` or `session/load`. A new local prompt supersedes adoption, and only the matching canonical request id may resolve it. After a daemon restart, a 30-second resume-idle watchdog is the fallback; a same-runner recovery (below) does not arm it, because the reattached runner still reports the turn's real completion. Cancel on an adopted turn follows the normal 10-second escalation: if the turn has not ended by then, it stops as `agent_unresponsive` and the drain kills the runner.
- **Control-channel recovery.** When a live runner closes only its control channel, the drain dials the same runner under the same lease instead of replacing it, so the agent and its turn survive. Recovery requires the registry record to still belong to the captured runner identity and be live; Native Prime runners, explicit stops and connections that ended with `agent_unresponsive`, `prompt_orphaned` or `user_forced` keep the existing replacement or stop path. Starting a recovery records one restart in the shared respawn window (3 per 60 seconds) and is refused when the window is full, so a channel that keeps closing ends in the ordinary park. Each recovery makes at most 3 attempts, each bounded by a 3-second resume deadline, with the respawn backoff between them. A confirmed resume publishes its whole replay without the attempt deadline cutting it off, and a refused resume consumes an attempt. When recovery is refused or exhausted, the session publishes the original loss: `Stopped { reason: "runner_control_lost" }` if a turn was in flight, then an `AgentStartupError`.
- **Subagent sessions.** A profile with `supports_subagents` declares the ACP subagents capability, so each subagent is a child session on the same connection. `SessionIngress` admits a child only after a `subagent_update` on an admitted session names it, and answers its permission and elicitation requests but refuses its fs and terminal requests, which assume the root session's workspace. Child traffic takes `handle_child_notification`, never the root's dedup or compaction path; validated child traffic counts as watchdog liveness, and a running child holds the turn until it has been silent for the 30-minute off-protocol floor. The adapter hides the Agent/Task call, so aoe synthesizes the card from the parent-to-child delegation `session_message` (its message id is the card id and the child's `parent_tool_call_id`); the child's reply or hand-back `session_message` completes it, while a background child has none and its card follows the roster state. Only child tool calls and its model reach the transcript, and the tool calls nest under that card via `parent_tool_call_id`. `SubagentUpdated` carries a full merged snapshot, so replay is last-write-wins except `runs`, which the reducer folds (each idle to active transition adds one) so a late client still knows the child ran again, and its state replaces the transcript tailer's heuristics for that agent. Stop sends `session/cancel` with the child id over `POST /api/sessions/{id}/acp/subagents/{child_id}/cancel`, or `ControlBody::CancelSession` through a runner (control protocol 4), and only for a child that announced `capabilities.cancel`. A child's own delegations (grandchildren) are not rendered: their `session_message`s are dropped. A conversation reset is refused while a child runs, since it would drop the child routes. A `session/load` replays each child's announcement and end, then re-sends its state. A child the log already holds keeps its logged row; one it lacks is added once, as idle (a replayed running state becomes cancelled, and nothing can cancel it). Child history stays out of the log. A subagents profile resumes no transcript tailer, and a fork carries no children, because the adapter's `session/fork` copies the transcript without subagent history. `SessionResponse.subagents` lists the newest five working children (id, title, state) for the session list, and `subagents_total` counts them.
- **Background sub-agents across a restart.** The async-Task tailer (see [Stuck-turn watchdogs](#stuck-turn-watchdogs)) is per connection, so a `BackgroundAgentLaunched` can be left with no completion when its worker dies. The next owner reconciles that: `attach` re-tails every unresolved launch that still carries a transcript path, since the runner it adopted is provably alive (a subagents profile re-tails none and detaches them all); `spawn`, the drain task's respawn, and every terminal drain arm detach unconditionally. `output_file` is persisted for that resume and stripped from every client-facing frame.

## Error evidence and failed operations

Runtime evidence and operation failure are independent. A terminal Error banner,
retry exhaustion or tool failure does not establish process exit, lost history or
permission to retry. A live pane is evidence about that pane process, not agent
readiness. A dead pane records exit with an unknown exit code when none was
observed; neither zero nor nonzero exit establishes a crash cause.

Malformed JSON retains the SDK's existing parse-error response behavior. That
response alone does not prove closure; real transport closure remains fatal.

| Producer | Evidence and consumer behavior |
| --- | --- |
| Terminal detector | The winning current rule owns the diagnostic. Terminal text remains heuristic; pane metadata supplies independent liveness. Ongoing retry and newer activity retain their existing Status rules. |
| Ordinary local prompt rejection | Emits `PromptRuntimeError`, returns the rejected input in `PromptRejected`, then emits one `Stopped("prompt_rejected")`. SDK provenance and error code do not establish provider origin. The next explicit request can use the same connection and conversation. |
| Ordinary adopted runner failure | Emits `PromptRuntimeError` and one `Stopped("prompt_failed")` before a new local turn. Aborted completion is not success. |
| ACP transport or control closure | Remains a connection failure, including idle EOF and closure after a request error. It is not relabelled as a provider response or automatically retryable evidence. |
| Rate limit / failed establishment | A quota failure parks the session. A definitive Load rejection retains the selection and may allow retry of that exact binding. An unconfirmed result does not prove which native context is usable. Neither grants permission to start a fresh conversation. |
| State, Status and clients | Failed completion closes the turn and projects Error independently of the running worker. Transcript, usage and pending approvals/elicitations survive. No implicit prompt replay occurs. |

An already-queued explicit follow-up may run after `prompt_failed`; it is not a
redelivery of the failed request. A failed runtime or an unresolved conversation
establishment still blocks that drain. The folded terminal phase owns this
distinction, not optional error metadata. A late cancel cannot replace an
already-published failed terminal.
Retained permission and elicitation callbacks run in the SDK connection's task
scope. An ordinary prompt error does not cancel them; a real connection close
does. Request, resolution and synthetic tool-card events alone do not reopen the
failed main operation or strand an explicit queued follow-up.
Admitted requests and notifications share the identity fence for their effects.
A pending human response therefore does not block native progress, a later
prompt error, or EOF dispatch. Identity begin and commit/replay take exclusive
access; candidate requests wait for commit without holding shared access.
A context reset refused while a callback is pending leaves the conversation and
unanswered cards intact. Answer the card and submit `/clear` again.

A daemon-driven clear issues `session/new`, not an ordinary prompt. A definite
refusal (for example, busy before issue or an attested native rejection) does
not commit a replacement or clear the transcript. A timeout, missing receipt
or unconfirmed projection does not prove refusal: the agent may have started
a conversation. Unconfirmed establishment fences prompt delivery. `SessionCleared`,
`SessionContextReset` and the ready `AcpSessionAssigned` are published only after
the original Fresh result, committed projection, replay boundary and connection
admission agree. `SessionCleared` carries the confirmed display boundary; it is
not deletion of retained history. A caller can still see an unknown outcome if
confirmation arrives after its deadline. A successful Fresh result waits for
the same Original physical exclusion before local adoption, even after the
caller deadline. Contention never reissues New.

The existing terminal claim records the failed outcome of its owned main turn.
Ambiguous later output, thinking or accounting cannot mint a second main-turn
terminal for that failed owner. Native content and tool/background bookkeeping
still flow, and background work keeps its own records. The main failure can
therefore remain Error while background work continues. An explicit next prompt
(including Remote Control input that is not an echo), successful reset or new
runtime ownership releases the fence. This is not permission to retry,
replace a provider, or create a conversation. Rate-limit parking for owned
outcomes is unchanged. Error and Idle alone never authorize effects.

Optional `PromptRuntimeError.evidence` carries source, operation, independently
observed runtime facts, blocking scope, reported code, ingestion time and the
publishing worker epoch. Unknown origin or recoverability stays unknown.
Terminal observations use the separate instance lifecycle-generation namespace.
Publication rejects superseded workers before allocating a sequence, persisting
or folding. Snapshot metadata is a diagnostic hint, never effect authority.
The exact original drain may still publish its tagged tail while its current
lease retains retirement custody, including a late native session ID needed for
Keep handoff. This does not authorize an absent uncaptured publisher, a replaced
lease, or publication after the retained join slot is quiesced. Retirement-only
publication does not mutate an absent worker or replacement configuration.
Adopted completions claim their captured turn before waiting for event capacity.
Their enqueue and the resume-idle fallback recheck that turn under the same short
publication exclusion used by local activation. No synchronous guard crosses an
await. SDK EOF fails pending requests first. Its close callback then waits for a
local prompt or an adopted completion already delivered to its owner to publish
its terminal. Adoption alone does not trigger the wait. Early abandonment still
cancels the local prompt's SDK request.
An adopted completion uses the existing private SDK completion-marker lane.
Its self-contained payload holds only the bounded classified diagnostic and
captured turn, not arbitrary ACP data or another local outcome's waiter.
Publication waits until initial identity commit has applied its buffered replay.
Initialize and Resume replies bypass that SDK pipe through the existing control
handshake channel, so a cached completion before Initialize cannot block the
handshake. Native notifications cannot mint these daemon completion payloads.
Control EOF drops a pending local waiter, but does not supersede an adopted
completion marker already ordered into the SDK pipe. That marker still checks
explicit local supersession and its captured terminal epoch before publishing
the diagnostic and failed terminal ahead of fatal transport handling.

Old events with missing or null evidence replay as unknown. The SDK message is
the primary public diagnostic. Only a direct string `data.details` may add a
labelled human-diagnostic supplement; other fields, nested values and non-string
details stay private. Both texts are scrubbed for known secret patterns and the
combined diagnostic, label and truncation marker are capped at 2048 UTF-8 bytes.
This allowlist is a human-diagnostic convention, not a guarantee that a string is
safe: the scrubber does not detect arbitrary secrets. The supplement grants no
origin, liveness or retry authority. Remaining causes stay in private tracing.
Instance `last_error` and its typed metadata are runtime-only (`serde(skip)`), not
a durable audit trail. No registry migration is required.
Terminal evidence also travels through the existing session projection and
runtime/HTTP response to TUI and web clients. Those optional response fields do
not turn runtime observations into stored registry data or retry authority.
Web request failures use a separate transient interaction error, with an optional
card kind and nonce. That error temporarily takes banner precedence without
overwriting the canonical operation diagnostic. A matching successful resolution
or dismissal clears the transient error and reveals the retained diagnostic,
including legacy errors without metadata. Reattach and optimistic submission do
not retire the diagnostic; an accepted next prompt, explicit dismissal, or
successful intentional clear/switch does. Transient request errors are not
persisted in the browser cache.
Approval and elicitation resolution hooks reject failed HTTP and network
submissions so their cards restore controls for retry of the same nonce.
HTTP failures retain HTTP diagnostics, not a network-error label. Retrying a
destructive approval still requires a fresh complete hold.


## Terminal handoff

Terminal handoff persists intent before retiring the original runner. Recovery retains the intent through proven retirement, the exact Terminal commit, required terminal launch and projection cleanup. Cancellation or a committed write awaiting adoption leaves recoverable debt. Recovery selects the matching intent and original authority; reservation age never permits another driver to steal it. If the matching intent’s generation differs from the Session’s current lifecycle generation, recovery ends the handoff and drops the stale intent. An archived or trashed Session refuses the Terminal launch for good, so a handoff owing that launch ends too. One already at the launch stage ends at a check before it claims anything, so it never claims a launch reservation: a claim bumps the lifecycle generation, and a retry loop must never do that. An earlier-stage handoff on such a Session may claim a launch reservation before its launch is refused with `StartBlocked`, and then ends in the same pass by releasing the reservation it holds. An ending drops the intent, so the projection cleanup that follows a launch is not run for it. When no other lifecycle reservation owns the status, recovery sets the error and, on a best-effort basis, publishes the reason as the Session's `last_error`. That reason is runtime-only: it is lost on restart and is not published if canonical adoption fails after the commit, so not every `Error` row has one. A failure to acquire the handoff driver is logged without recording a failure, so it has no backoff and recovery tries again on the next pass. Any other recovery failure keeps the intent and retries with a backoff that starts after five consecutive failures and caps at five minutes.

A CLI-resumable handoff preserves the final native conversation and its exact execution/store binding, including newer identity from that recorded execution. Missing custody remains pending rather than launching a fresh conversation. Restore the original native store or explicitly bind a verified target with `aoe session set-session-id SESSION ID --store /absolute/store`. Explicitly clearing the ID with `aoe session set-session-id SESSION ""` authorizes a fresh terminal conversation. Target changes require completed original retirement, no active launch and proof that the captured target cannot still execute; they retain handoff identity and invalidate older generation results. The physical census includes renamed sessions and nonzero pane indexes on the captured server. Names, launch markers and a missing receipt alone never prove absence. A receipted dead pane may remain for the ordinary start path to remove. A live, unowned or mismatched pane is retained. Unknown scoped Native ownership also retains debt; an Unscoped observation does not attest arbitrary detached Native processes. See [session resume](../../guides/session-resume.md) for operator prerequisites and recovery limits. Retry disable to adopt an already-live matching pane without another launch.


The ACP load-session capability belongs to structured runtime state: same-view reloads retain it, while terminal handoff and a later enable clear it rather than resurrecting the previous adapter observation.

The shared start core distinguishes admission from a no-op: native start requires its authoritative row even when a live pane already exists. The default-store entry point retains its preexisting-live-pane `Skipped` contract without requiring a persisted row; any actual launch still rereads and validates its row before reserving a generation.

## Session deletion

`session/delete` fires only on permanent removal (a purge or a terminal handoff that discards the conversation). Reversible teardown (`aoe acp stop`, snooze, archive, trash, idle auto-stop) and CLI-resumable terminal handoff deliberately do not fire it, so the transcript stays on disk and the next respawn resumes through `session/load`.

An in-flight reversible stop can gain permanent deletion debt at any await. The lease keeps only its original attested adapter route. Late `session/delete` is best effort on that route before close when possible; an unavailable or retired route is failure, never a successful deletion receipt. Physical retirement cannot fabricate adapter success, and a replacement route is never borrowed.

Trash is the reversible middle state: a delete moves the session there by default (`session.delete_to_trash`), keeping its transcript, worktree, branch, and container until it is restored, purged, or auto-purged after `session.trash_retention_minutes`. Retention is enforced by the daemon (a startup sweep, then one every tenth of the shortest window, between a minute and an hour), so without one, expired trash waits for the next daemon start or a manual purge. When the daemon permanently deletes a structured session it sends a best-effort `session/delete` (2s timeout) so adapters that implement it can release their own state, then proceeds with cancel, SIGTERM, and on-disk cleanup. CLI purges have no running worker, so they delete the local transcript only.

Purge captures the selected row's path, branch and runner references before destroy hooks. Before irreversible row removal, it adds fresh row references and persists ownership in `pending-purge-owners.json`. Failed cleanup retains ownership across requests and daemon restart; success releases only its own token. Missing, malformed or unsupported journals refuse cleanup. Both ordinary and irreversible purges require a captured process group to exit before host cleanup, even if its worker record disappeared. Ordinary purge retains the row and releases its reservation when that check fails. Uncaptured evidence is not proof of runtime absence. A refused irreversible commit settles its durable purge reservation before returning when the row remains on disk, so an immediate retry is not blocked b…

An ambiguous tmux `no current target` failure is not absence proof. While
the captured server is live, teardown requires a bounded inventory on the
same socket that excludes the exact target. Failed or undecodable inventory
retains the error and resources. Native process handles distinguish an
unreaped exited server from a stopped server; matching birth alone proves
identity, not liveness.

Committed purge retains its original cleanup and process authority through retirement. Cleanup requires fresh store health, row absence, the exact live journal owner and proof that captured runtimes exited. A replacement lease, runner or reused row never inherits that authority; failed proof retains the journal and resources.

A cancelled pre-birth constructor may settle only its exact producer epoch and construction UUID after durable completion acknowledgement. Missing records and historical uncaptured evidence do not prove that no child was born. Event-store projection and supervisor cleanup obey the same absence and owner fence, including ID reuse without a replacement worker.

Retained purge owners prevent profile rename and deletion until recovery settles.
The fence includes both resolved sessions and groups bindings, so a retained
owner reached through a supported registry-file alias protects the physical
profile too. An unrelated registry remains mutable.
Admitted catalogue mutations retain their namespace and publication ownership
through canonical adoption even when the HTTP waiter disconnects.
Ordinary native HTTP mutations are owned by the runtime mutation scope too.
Shutdown closes new admissions and drains admitted producers through disk commit
and canonical adoption before lifetime ownership is released. The shared storage
transition precedes publication exclusion; admission and completion must not be
inferred from whether a snapshot read blocks.
Canonical registry durability includes the resolved target parent, even when the
profile's registry is a symlink outside the application directory.
Recovered absent-row purges confirm that same directory barrier before accepting
the retained owner as cleanup authority; another sync failure keeps the owner.

Purge journals retain exact captured scope ownership, so a reaped leader cannot authorize checkout cleanup while escaped cgroup members remain. Legacy unknown scope evidence stays unresolved until complete authoritative inventory proves its unknown component absent; captured units and all process-birth and filesystem authority remain unchanged. Native child birth, scope capture and immediate PID/generation recording share durable launch-admission exclusion. Cancellation and birth publication fencing prevent a dropped constructor waiter from publishing after ownership release. See [Ownership recovery](../../upgrading.md#ownership-recovery) for strict recovery prerequisites and original-journal restoration.

Terminal scope ownership is recorded in each instance row before
physical pane birth, under the existing launch generation and instance lifecycle
exclusion. A known unscoped start is an empty scope list; missing legacy evidence
is unresolved, never implicit classic-process proof. Ordinary terminal purge
freezes that row's exact units and proves their cgroups empty before checkout,
worktree, sandbox or scratch cleanup. Coordinated stop reloads the authoritative
row under its lifecycle exclusion so a cached clone cannot omit a newer unit.

Per-ID mutation exclusion stays shared with every held or queued operation. Reusing an ID must not create a second mutex while prior references remain.

Live owner references include missing descendants and symlink traversal dependencies. Permission errors, symlink loops and non-directory traversal refuse cleanup instead of being treated as absent owners.

### Unfinished Trash recovery

Retry uses the existing Trash lifecycle, not a second cleanup authority.
An expired reservation can be retried, but a fresh owner remains busy.
Unknown or unverified checkout ownership remains protected and visible in Trash;
neither Retry nor read-only inspection authorizes purge or deletes the record.
Record-only removal is outside this change's scope.

TUI confirmation and palette requests retain original targets and runtime epochs.
Tests dequeue the actual captured command before dispatching it through the real
router; expected fixtures are assertions, never substitute operations. Web Restore
receipts use per-row revisions so an older Retry cannot overwrite restored state.

## Who owns the state

The daemon folds the event stream once per WebSocket connection into two projections, so clients do not re-derive them:

- **Control state**: turn flags, pending approvals and elicitations, usage, plan, modes, slash commands, shipped as `reduced_state` on connect, on lag snapshots, and after events that can change a serialized control field (see `projects_control_state` in `src/acp/state.rs`). Other events, such as message chunks, send only `transcript_delta`. The reconnect cursor (`last_seq`, TUI `since`) also advances from `transcript_delta.seq`, so clients must not rely on `reduced_state` to advance a streaming cursor. `unchanged` names the cold fields the socket already holds, which the daemon omits rather than re-serializing. The connect frame covers the whole session even with a `since` cursor, because clients adopt it verbatim; it starts from the stored control checkpoint, not from seq 0.
- **Transcript rows**: a `transcript_snapshot` on connect plus a `transcript_delta` (`Append` / `Patch` / `Remove`, reconciled by row id) per event, with `GET /api/sessions/{id}/acp/replay?view=rows` for history. Presentation (markdown, tool cards, diffs) stays client-side. A row's `at` is when its event was recorded in the log, so a rebuilt row keeps its original time; tool rows keep their payload's start and end times. Rows replayed by an import or a fork are marked `imported`: their `at` is the load time, so clients show no send time. Raw `frames` replies with `view=retained` carry the same times in `recorded_at`, keyed by seq; other raw replies leave it empty.

With a `since` cursor, prefix events advance the projection watermark
without recreating historical rows. Tool lifecycle, latest output and turn
state survive the cursor, so later completions keep their correlation and turn ends close
only still-open tools once. Turn endings discard orphaned output; metadata
alone does not reopen completed or elicited tools. While `acp.replay_events`
is 0, that prefix state is stored every 1,000 events (a rung), and a connect
observes only the events after the newest rung at or below its cursor. A
session without one builds it on that connect, unless the daemon's boot
warm-up, which builds missing rungs and control checkpoints one long session
at a time, got there first.

`aoe acp prune` deletes old events only on request, then shrinks the file. Each
session keeps its last 1,000 events, its last two turns, which the control fold
needs, and the pinned rows, except those of finished approvals, questions and
background work and all but the newest `TurnStarted`. A session AoE never ran a
turn in keeps everything. A
session that loses events also loses its rungs and grouping state, so neither
summarises deleted rows.

A `since` of 0, or one more than 2,000 events behind, starts at the newest rung
instead: `transcript_snapshot.base_seq` is the rung, `has_more_history` is
true, and older rows come from the replay endpoint with
`before=base_seq+1`. Replayed raw frames start after `base_seq` too, but live
frames go out as queued, so one written during the connect can arrive at or
below `base_seq` or repeat a replayed frame; clients dedupe frames by seq. `bounded=0`
(sent by `aoe acp tail`) keeps the cursor instead. After broadcast
lag, both projections rebuild the same way from the last seq the socket
folded, as if it were the cursor, before processing queued frames.

A non-zero `since` outside the retained window makes the daemon send one
`cursor_outside_retained_history` frame (`since`, `lowest_seq`,
`highest_seq`) before `reduced_state`; the snapshot is rebuilt from retained
rows.
When a replay ends incomplete, the frame has `lowest_seq: null` and
`highest_seq` is the last forwarded seq, which can be below the session
head. Clients treat both shapes the same: reset and resync.
The native client resets its cursor and transcript, then applies the rebuilt
snapshot. The web client ignores `highest_seq`: it drops its cursor, reloads
the tail once over HTTP and resumes from the head that reload returns. It holds
the rebuilt snapshot as a fallback used only if the tail reload fails, and
queues live updates until the tail commits.

Trash inspection orders unfinished snapshots by their first content event rather
than tool start order. Replacement snapshots keep that order. Turn endings move
orphan snapshots into read-only history without inventing stopped rows or feeding
that output into subsequent tool invocations.

The native retained reader has no interactive view state. Its authenticated
`GET /api/sessions/{id}/acp/retained-source` reads at most 64 KiB from one
persisted event per response, with byte offsets pinned to the event-store
incarnation and session revision. Non-timeline metadata is withheld; unknown
variants mark the history incomplete. Bounds use indexed endpoint lookups.
Identity probes do not refold unchanged histories.

The shared reducer stores retained payloads and indexes on disk. Markdown,
ANSI, grapheme widths, and wrapping share their semantics with the live renderer.
A cancellable background reader owns temporary files, rich logical lines and
two disk-backed width indexes; the UI receives only the latest visible window.
RAM grows with visible grapheme bytes, not total history. Copy streams from the
disk projection after eviction and rechecks source identity before publication.

Raw event frames still carry lifecycle state, badges, the usage cost baseline,
and rejected prompts. Projection clients can pass `frames=0`. Raw
`PromptHandoffFailed` frames require `handoffs=1` on WebSocket or replay,
including with `frames=0`, because older clients cannot decode them. Timeline
projections label only the stored attempt that failed, even if a retry reuses
the prompt ID. Scheduled retries keep the schedule entry ID and get a separate
attempt sequence. A `notice` row carries startup failure, a dead turn, a refused
mode switch, or auto-resume.

The daemon also owns prompt dispatch: `POST /acp/prompt` runs `acp::dispatch::decide` and returns `sent`, `steered`, or `queued`, and the server-owned queue persists follow-ups until its turn-end drain. Cancelling and compacting turns always queue; a dormant worker is sent the prompt so the request wakes it.

`PATCH /api/sessions/{id}/queue` requires a JSON body such as `{"remove_ids":["prompt-id"]}`.
Send the IDs selected at the time of Clear, including pending messages.
The Daemon rejects the entire request with `422` if the list contains
an empty ID or more than 200 entries, counting duplicates. An empty list
is a no-op. Missing or malformed scopes return a client error.
A `204` confirms that the Daemon removed matching rows and saved cancellation
receipts for selected IDs, including those still in transit from another tab.
Duplicate IDs have no additional effect. Attachment cleanup is best-effort.

A late enqueue cannot restore a cancelled ID even after a restart.
Single DELETE also cancels an enqueue that has not arrived yet and still
returns `404`. Both operations preserve existing delivery outcomes.
See [prompt retries](../../api.md#retrying-a-structured-view-prompt) for replay responses.

A failed write with a completed rollback returns `500` with
`AoE-Error-Code: queue_clear_not_saved`. A `503` with
`AoE-Error-Code: outcome_unconfirmed` means the write may have succeeded.
Always retry with the original IDs. A `405` indicates an older Daemon.
Never fall back to bulk `DELETE`, which ignores the selection on older Daemons.

## Retained history consistency

Retained identities bind the complete event-store incarnation and session revision,
including appends and replacements. Bounds and identity share one transaction,
with independent indexed first/last sequence lookups. A stale token produces HTTP
409; two successful blocks with different identities fail metadata validation.
Mixed snapshots never replace the last readable window. Unchanged incomplete
histories use identity probes instead of full replays.
Identity installation reserves SQLite's writer before checking its schema, so
concurrent first openers cannot race a read-to-write upgrade. Reentry preserves
the existing incarnation and session revisions; lock waiting remains bounded by
the connection's busy policy.

File-backed retained reads reuse the independent query-only search reader, not
the event writer. Identity, bounds and raw rows share one read transaction; commit
and release the reader before JSON decoding. Native byte blocks use the same
reader and keep their blob transaction until the bounded bytes have been copied.
Private memory and temporary databases use their original connection. Raw retained
pages preserve scanned rows and cursors without turn alignment.

Migration 54 defers identity installation when `acp_events` is absent, including an
existing empty database. The normal opener creates schema before identity; actual
SQL errors still propagate. Backward unsigned cursors above SQLite's signed range
include its maximum sequence; in-range cursors remain strict.

Scratch parser storage disables synchronization but keeps DELETE journaling,
FILE temporary storage and a fixed cache. Production parsing batches each event
inside the existing outer transaction. `Context::parse` must not start a nested
transaction. Malformed records mark incompleteness without losing readable rows.
Attachments retain both object and five-position Serde sequence compatibility,
including optional names, and contribute the same rendered/copied count.

Retained replay records disk-backed invocation provenance before the shared
reducer can overwrite a reopened start. Explicit reopening creates an independent
invocation; later terminal snapshots replace only within that invocation. Retained
formatting consumes those invocation rows and the shared reducer's unfinished
outputs, not a second projected row set. Shared Core rows still drive live
replacement, removal and lifecycle deltas. Retained tab layout
uses logical four-column stops and disk continuation metadata. Source tab bytes
belong to their first painted cell even across wraps and eviction; active
`MemoryGlyphs` control filtering stays unchanged.
An explicit start after a terminal tool state begins fresh invocation metadata:
empty arguments and changes do not inherit the prior call. Updates within that
same invocation continue to merge normally.

Tool-start lookup uses a backend-owned position index rather than scanning earlier
rows. Retained indexes reuse the scratch store's keyed disk map and fixed cache;
they do not grow a resident hash table with transcript length. Appends record the
position, row compaction rebuilds it, and replacing a start with another row kind
revokes its entry. The memory and disk reducers share the same index contract.


The worker owns read cancellation and disk preparation. Loading copy is refused,
not deferred. Lifecycle/profile ownership must match before copy-all; mouse release
reconciles only the last painted window and never performs another scroll. Read
failures back off at 2, 4, 8, 16, 32, then 60 seconds; only a usable window resets
the streak, not metadata-only success.

### Clipboard and terminal ownership

One application executor assigns monotonic request tickets before preparation.
Only the newest pending request survives. Stale prepared results cannot submit,
and a single joined worker serializes desktop helpers and OSC 52 output. Dropping
a reader cancels preparation but cannot detach an active helper. The helper
finishes or reaches its deadline before newer output starts. Feedback reports
admission separately from completed desktop output or complete OSC byte emission.
Superseded replies cannot update current feedback.
Serve's background copy job owns its exact ticket receiver and displays that
transport result; finishing clipboard admission alone never means "copied".
Clearing a selection or invalidating its painted geometry cancels unadmitted
preparation, not an admitted output receipt. The reader retains the matching
ticket and result until completion, failure, or supersession, so successful
desktop output cannot leave a permanent admission-only caption.
Terminal success, failure, and closed replies retire their ticket. A later history
refresh cannot relabel a confirmed output result as cancelled.
Published source updates are reconciled before prepared copy results. Replacement
cancels stale preparation while retaining the last readable window. Clipboard
admission holds the publication read guard through ticket submission, so a source
already published by the worker cannot be overtaken by an old prepared export.
All copy producers finalize a private export as an unlinked read-only file before
submission, so helpers cannot write through inherited stdin. Desktop helpers receive
the complete export. OSC 52 skips exports larger than 1 MiB (1,048,576 raw bytes),
before emitting either direct or tmux-wrapped framing. Smaller exports retain both
transports; feedback distinguishes full desktop output, skipped OSC and failed OSC.
Encoding bounds every read and rejects a changed payload instead of completing a
truncated sequence.

App, standalone ACP attach and remote-home frames use the same terminal
coordinator for setup, drawing, titles and teardown. Before an attached child
owns the terminal, a suspension refuses clipboard OSC writes; it spans terminal
mode handoff and restoration.
Busy handoffs are safe refusals with retry feedback, not application errors.
Admission precedes restart preparation and editor probing or child execution.
Admission includes the complete leave-screen control transaction before changing
raw mode, dropping the input stream, probing an editor or preparing native start.
Backpressure keeps the unsent controls and queues restoration behind them, refusing
the child without disabling input. After an admitted child returns, raw/input state
is restored immediately; its result is kept while the bounded coordinator pumps
terminal restoration before any later frame or OSC. A child is never rerun to
complete restoration.

App shutdown cancels queued and active clipboard work before restoring cooked
input, dropping the terminal backend and joining its executor. Helpers are reaped
on cancellation or failure; successful native clipboard owners may remain.
OSC mutex admission, framing and payload writes observe the same cancellation.
Interrupted framing is recovered independently of the cancelled request.
All three terminal owners cancel obsolete drawing without an emission receipt
and queue the final mode/title transaction behind pending controls.
Lock admission and the final control pump share a 250 ms deadline.
Permanently stalled output or contention past that deadline can prevent delivery before exit.
This is bounded best-effort emission, not confirmed display-mode restoration.
Unwritten controls disappear with the process; no detached writer races the resumed
shell. Cooked input restoration does not wait for display output.
Incomplete or failed cleanup is reported through the application log, not a
synchronous diagnostic on the stalled terminal.
Ratatui cursor drop never invokes a synchronous stderr diagnostic.
A direct flush that writes no bytes retains its staged command for retry. A partial
failed command recovers terminal framing instead of replaying its written prefix.
Exit cleanup recovers poisoned output custody and discards an unsubmitted capture;
ordinary rendering still refuses poisoned state.

The initial guard covers failure in `App::new`. After successful construction,
the guard moves into a binding declared after `app`, intentionally reversing drop
order. On return, error, and unwind, the guard first cancels clipboard admission
and work, restores input, drops its terminal wrapper (cursor cleanup), and attempts
final display controls. Only afterward does `App` drop and join the executor.
Keep this binding order when changing startup. Standalone ACP attach and remote
home use the same guard, created immediately after raw mode is enabled and before
fallible output or terminal construction. Each standalone executor is declared
before its guard: error and unwind restore input before any clipboard worker join.
Nested structured views borrow the remote owner's terminal and executor, so
returning to the picker does not disable raw input. Abort and fatal termination
do not run Rust destructors.

Private PTY restoration checks compare all four flag groups and control characters
with a kernel-read baseline while the child holds terminal custody, before release
and normal reaping.
Current-thread frame-pump regressions await a future timer deadline so the HTTP
producer can progress; readiness still requires a real window and emitted frame.
Private emulator readers consume release-frame output concurrently and are stopped
and joined before the terminal is deliberately blocked.

If a terminated process leaves input unusable, run `stty sane` from the shell.
Input repair does not reset display modes. For supported xterm-compatible terminals,
`printf '\030\033\\\033[?2026l\033[?1000l\033[?1002l\033[?1003l\033[?1006l\033[?2004l\033[?1049l\033[0m\033[?25h'`
cancels incomplete framing and resets common display modes after exit.
Terminal-specific reset commands may still be required. This recovery guidance
does not strengthen the bounded best-effort shutdown guarantee.

The OS layer independently opens and verifies the TTY descriptor. Duplicating
stdout is not safe because duplicated descriptors share `O_NONBLOCK`.
Writable readiness uses `poll` on Linux and `pselect` on Darwin, where the
controlling-terminal alias supports select rather than device polling.
Only one moved frame buffer may remain pending. Each bounded write resumes its
unsent suffix before capturing another frame, emitting OSC/title bytes, or
handing the terminal to a child. A matching emission receipt commits mouse mode;
pointer geometry stays unavailable until that frame and retained window match.
Unpresented geometry cancels drag/copy selection without blocking keyboard input.
Interactive presentation also owns a view-unique semantic revision, not merely
frame bytes: approval selection, elicitation and subagent-stop targets, focus,
picker/input and side-channel changes invalidate old authority. Older receipts
cannot authorize replacement requests or child-stop targets. Draft editing and
whole-turn cancellation remain available. Revisions are scalar; unchanged authority
compares borrowed identities and does not clone a model or allocate per frame.

Home confirmations bind consent to a unique dialog owner and its input revision.
Trash, permanent-delete and group-delete submission requires the matching emitted
frame; opening or replacing a dialog and changing its options cannot reuse an old
receipt. Only the foreground confirmation actually painted by that frame receives
authority; a covering notice does not authorize a hidden prompt. Cancellation and
option navigation remain available while output is pending.

Sidebar input requires the emitted row-model and layout grant. Canonical
rebuilds revoke it independently of preview and confirmation grants.
Double-click pairing follows the same session or profile-qualified group,
not a reused screen coordinate. Preview focus alone does not change the emitted
row map.

Actual nonblocking writes and readiness polls share a deadline. Interrupted OSC
strings and fatal frame writes record pending framing recovery; recovery emits CAN
and ST, including a separately
tmux-wrapped CAN, then sync/link/style resets. Interpretation remains terminal
dependent, with no remote acceptance or rollback guarantee. Later terminal bytes
wait for bounded recovery, but input never waits for the output mutex. Recovery
forces a full redraw. Permanently stalled output cannot display feedback, yet
input and cancellation remain responsive. Unsupported output paths return errors,
never an unbounded stdout fallback. Desktop helpers remain independent transports.
Standalone error screens keep polling the same bounded output coordinator while
waiting for dismissal. Both a partial frame and an initial capture refused by
active OSC resume without requiring a dismiss key.

## Persistence and the context primer

Transcripts persist in a SQLite event log. The web client mirrors each session's reduced state into `localStorage` (`aoe:acp-state:v1:<sessionId>`, 7-day expiry, full replay past the origin quota) so a reload hydrates instantly and fetches only the seq delta.

Unconfirmed queued prompts without attachments are persisted separately per row under `aoe:acp-pending:v1:<sessionId>:<rowId>` (7-day expiry; attachment rows are excluded to protect origin quota), while confirmed or removed rows write a terminal tombstone under `aoe:acp-pending-done:v1:<sessionId>:<rowId>` before deleting the pending entry. When a tab reloads or opens a session, `withStoredPendingRows` and `adoptPendingRows` merge active pending entries from other tabs and drop any legacy transcript copy that another tab already marked done, so edits never resurrect a confirmed or cancelled prompt. A pending Clear stores its selected draft IDs separately under `aoe:acp-queue-clear:v1:<sessionId>:<attemptId>` to prevent replay across reloads. A refusal releases that attempt. Other open tabs retry messages they skipped once no pause or terminal mark blocks them. `clearAcpCache` removes these key families, the Not sent and Not confirmed rows and the dismissed marks of stored prompts under `aoe:acp-unsent:v1:<sessionId>:<rowId>` (URL-encoded, since an API prompt id may hold a colon; a mark's row id ends in `@` and the seq of its attempt), and the scroll position under `aoe:acp-scroll:v1:<sessionId>`: per session on session delete, globally on logout, and on dashboard load for each Session the orphan sweep finds gone from the session list (`sweepOrphanAcpState`). The sweep only considers Sessions this browser held state for before the first session list was requested (`recordStoredSessions`, called before the dashboard renders), since another tab may have created one after the list was read, and it leaves a Session this page holds in memory.

Native ACP HTTP history decodes each existing JSON replay page incrementally, with a fixed-size read buffer and no copy of the entire encoded body. Replay pages and individual events or rows may exceed 16 MiB; the generic daemon response decoder remains size-bounded. The native history decoder retains the 15-second body-read deadline, requires a complete valid document through EOF, and cancels a pending body read if its caller is dropped. Count-based paging and raw/rows cursor metadata are unchanged. This does not change the pre-existing WebSocket message limits.

An interactive cold open loads recent-first rather than folding from seq 0.
Ordinary backward replay, including `view=rows`, trims a leading partial turn
when older rows remain. The client paints the tail and pulls a small `since=0`
prefix for the composer's handshake state. Scrolling to the top prepends older
history with the scroll position frozen. Each page fetches both frames and rows;
failure on either leg abandons the page without advancing its cursor.

The TUI loads the newest page of rows (`before` past the head, 1,000 events) on
open and after a lag. On open, up to five older pages follow within two seconds
until one holds a prompt that isn't marked **Not sent**, so that a long answer
comes with its own. The TUI pages older rows in front of them when the reader
scrolls to the top, keeping the row at the top of the pane in place. A `transcript_snapshot` whose `base_seq` is
below the rows held puts its older rows in front of them. One with
`has_more_history` merges when the rows held
reach its `base_seq`; otherwise the TUI drops them and loads the tail again.

The runner and daemon use private control protocol version 9. A native operation is scoped to its original producer, selected target and attempt. A persisted receipt and the ordered replay boundary establish the result. A connection alone does not. Replaying a historical event cannot authorize a live callback.

If context restoration fails, AoE preserves the selection and transcript. A context primer can summarize history, but does not restore native state or authorize a replacement conversation.

## Permission modes and model channels

Modes come from `NewSessionResponse.modes`, and the picker shows whatever the adapter reports; Gemini's `auto_edit` / `yolo` fold onto `acceptEdits` / `bypassPermissions`. YOLO fires `session/set_mode("bypassPermissions")` after `session/new`, best-effort. `claude-agent-acp` gates that mode on `ALLOW_BYPASS=1` in the daemon's environment; without it `set_mode` returns "not available" and the session stays `default`, surfaced as an amber notice.

Model and reasoning-effort selectors arrive over two wire mechanisms, normalized into one dropdown: `SessionUpdate::ConfigOptionUpdate` (a full snapshot of every selector whenever one changes, so the client replaces its cached list) and the `unstable_session_model` capability (`SessionModelState` on `session/new` and `session/load`, switched with `session/set_model`). With both present, `config_option` wins, since it has a push path; `session/set_model` only acks, so the client synthesizes the confirming update. The UI is pessimistic (the chip keeps the prior value until a confirming update arrives) to avoid snap-back on slow tunnels. The cached list clears on `AgentSwitched` but survives `/clear`, since capabilities are process-scoped.

Selector persistence and backend changes are fenced against disk reloads. Model/config-option and legacy mode requests share the provider switch's per-session submission lock; worker readiness waits run outside the instance mutation lock.

Session notices (`SessionUpdate::Notice`) are live advisories, not conversation history. The adapter only sends them when the client advertises `clientCapabilities.session.notices`; without that it folds each one into a bold-label agent message indistinguishable from the model's reply, so advertising the capability is what makes them identifiable. They ride on `AcpState` capped and scoped to the current turn, which is what feeds the dismissible strip on both surfaces, and they also land in the transcript as an `advisory` row, which unlike a `notice` row both surfaces render, so the history survives a dismissal. Dismissal is client-local: the folded list is shared, so clearing it server-side would blank every other client.

Notice IDs use the durable event sequence, not the count of retained events, so replay after pruning preserves client-local dismissal.

Approval nonces are server-generated and single-use, and are never revealed to the agent. Resolving an already-resolved approval clears the card quietly.

## Stuck-turn watchdogs

Three layers recover a turn that stops progressing:

1. **Cancel escalation.** The agent ignores `session/cancel` mid-tool. After a ~10s grace the daemon ends the connection, SIGTERMs the runner, and respawns via `session/load`. Banner reason `agent_unresponsive`.
2. **Force end turn (client).** No streaming chunk for 30s with no tool in flight surfaces a button that publishes a synthetic `Stopped` plus a best-effort cancel. With a tool in flight, or during a latched compaction phase, it stays hidden so it cannot discard real progress.
3. **Silent-orphan watchdog (daemon).** The agent has not sent the `PromptResponse` that closes `session/prompt`. With no tool call in flight, the watchdog checks for progress followed by `silent_orphan_grace_secs` (120 seconds) of silence. The profile raises that floor to 480 seconds for Claude and 300 seconds for Codex and omp. A live subagent or reported omp background job raises the grace floor to 30 minutes. Replay does not renew either hold. Without a hold, a cost-populated `UsageUpdate` reduces the grace to 20 seconds. An adapter-only connection then ends the turn quietly. A runner-connected turn still needs an authenticated result: the daemon uses cancellation and the grace from step 1 rather than inventing completion.

**Off-protocol work** suppresses the watchdog, because some agent features go quiet with no ACP signal. An async `Agent` tool is tracked precisely (a tailer follows the sub-agent's transcript and an in-flight set keeps the watchdog from firing). `/compact` is detected from the ACP `compaction_update` the client advertises `session.compaction` for, or from text markers for agents without it, and its start latches a 30-minute grace floor so a large compaction is never cut short; the same signals publish `ConversationCompactionStarted` / `ConversationCompacted` so both clients know the phase, followed by `ConversationCompactionSummary` when the agent reports the summary it retained. A backgrounded `Bash` latches the floor until a cost-populated usage update arrives. Separately, a backgrounded `Bash` is tracked as a task: its start (`BackgroundTaskStarted`) comes from the tool result's `toolResponse.backgroundTaskId`, and its end (`BackgroundTaskFinished`) from the `<task-notification>` Claude Code writes to the session transcript (`task_transcript.rs`), which a tailer follows through the shared file watcher (a 30s re-read covers a dropped kernel event, and a 500ms poll takes over when no watcher is available). The adapter's own `async_task_*` updates are not used: declaring the AIR extension that unlocks them makes the adapter strip the output of every Read that names a path. Tasks are tracked for host sessions only; a sandboxed session's transcript is in the container. A host session's `Monitor` is followed the same way, so its wait ends with its script, but it neither lights the busy signal nor blocks a conversation reset. A background command that can't be followed, a `Monitor` with no timeout that hasn't ended and a `_meta.aoe` `monitor` outside a tool call have no known end, so they keep an idle worker until the session has been quiet for 24 hours. Such a command gets a `BackgroundTaskFinished` with no `status`, and a later `TaskStop` ends its wait. An open task keeps the session `Running` and the busy signal lit like a background sub-agent. A reattached worker's open tasks resume tailing from the start of the transcript, and teardown or a worker replacement finishes any left open. `omp acp` also keeps `session/prompt` open, sending nothing, while a background job of a `bash`, `eval` or `task` call runs, including a job an earlier, cancelled turn started. Those calls report the job in `rawOutput.details.async`, and the 30-minute floor holds, across turns, until each reports an end or a usage update arrives, which omp sends only when a run ends. Job reports expire 30 minutes after the runner received the job's last update, since the job may have finished between prompts. A proxy that handles `background_task` replaces this reading. A `ScheduleWakeup` suppresses recovery until `wakeup_at` plus the floor, on a monotonic deadline that multiple wakeups extend. An agent-initiated turn that streamed output but reported no cost-bearing end and scheduled no wake is a stalled stream rather than a parked monitor, and recovers on its own 120s grace.

Task monitoring uses the host Claude store captured for the launch or attachment.
Transcript completion matches task ID and captured tool-use ID in the machine header, never quoted summary or result text.
Reusing a task ID supersedes its prior monitor, which cannot retire the replacement.
Pending tasks block conversation reset and idle shutdown, and restore canonical busy status after daemon restart or reattachment.
Client busy indicators include tasks without changing the main-turn rules for sending prompts or Esc-to-cancel.

## Rate-limit handling

A backend reporting an account-level limit (`errorKind` `rate_limit` or `billing_error`, or a `_meta.aoe` `turn_error` of kind `rate_limit` or `billing`) is a clean terminal state, not a crash. A proxy whose hello `handles` the `rate_limit` and `turn_error` primitives replaces core's reading of Claude's meta and text; see [the primitive contract](acp-primitive-contract.md#limits-and-turn-errors). The quota window (`five_hour`, `seven_day`) is not an `errorKind`: it becomes `RateLimitInfo.kind` from the rejected window the agent reported or from the status text. The daemon emits `RateLimit` plus `Stopped { reason: "rate_limited" }`, drops the worker handle, and does not respawn into the same limit. The park is durable (the latest `RateLimit` with no prompt, agent switch, or unrelated stop after it) and survives a daemon restart, so a failed resume neither clears the banner nor disarms auto-resume. `RateLimitInfo.resets_at` is filled from a reset the agent attributed to the window it rejected, or from a reset the status text names (parsed in the stated time zone); it stays `None` when neither exists, so no guessed time reaches the UI. An agent-initiated turn reports a limit with no error. When it ran no tool, the connection's idle tick parks it on a captured rejected window or on a lone usage-limit sentence. Terminal-repair sees only the transcript, so it parks a missed turn only when that sentence is its sole text, instead of closing it as `inferred_prompt_complete`. It does not when the live proxy claims `rate_limit`.

With `[acp] rate_limit_auto_resume`, the reconciler resumes the same worker once `resets_at` plus a 15s grace passes, or, with no reset from either source, an hour after the park with the wait doubling per redelivery (1h, 2h, 4h, 8h, 16h). Each resume re-delivers the interrupted prompt once, capped at 5 per streak, after which the session parks on `Stopped { reason: "rate_limit_exhausted_retries" }`. The streak is counted from persisted `RateLimitAutoResumed` breadcrumbs since the last organic turn end or agent switch, kept in a per-session row outside the pruned transcript. Nothing un-parks a session on a timer otherwise: dispatch treats the park like idle dormancy, which is what makes "send a new prompt" true.

## Crash-loop park

The supervisor shares a rolling 60-second restart budget between respawns and same-runner control recovery. When the budget is exhausted, it parks the session and publishes a separate `SessionNotice` with key `restart-budget`, leaving the existing startup diagnostic intact. The notice reports why automatic restart paused; it does not prove a crash cause or that native conversation history was saved. Fix the underlying startup error before restarting. If conversation establishment is unresolved, use the dashboard's targeted recovery instead of an ordinary restart.

A respawn reuses the stored launch, which can't rebuild a sandbox container. When a sandboxed worker's stream closes, the drain asks the runtime whether the container exists, and the reaper asks too for a worker whose record is gone. `docker rm -f` ends the agent before the container disappears, so both keep asking for up to 500ms, wait up to 3s in all for an answer Docker is holding, and count a container being removed as gone, whether or not the record still exists. A stop or restart asked for skips the question, or voids the answer when it lands during the wait. When the container is gone, the Daemon publishes `AgentStartupError` whose `cause` is `{"kind": "container_missing"}`. In the drain, a container that still exists, a runtime error or no answer leaves the ordinary respawn rules in effect, so a worker whose record is gone still counts as stopped; the reaper tears the worker down either way.

The session then waits while that error is its newest startup error and no `AcpSessionAssigned` follows it, unless its container exists again: before holding a session, the Daemon asks the runtime once, for up to 500ms, and a missing container, a runtime error or no answer keeps it waiting. The reconciler skips it, so queued messages stay queued and a Daemon restart doesn't start it. A user's prompt is queued, and a plugin message is refused with `container_missing`. An explicit start (`POST start`, Retry, `aoe acp restart`) or Recreate container ends the wait.

## Restart

`POST /api/sessions/{id}/acp/restart` restarts the structured-view worker without
changing the selected agent. It first validates the stored session and requested
agent, then fences new launches, cancels or stops the current worker, waits for
the worker to become absent, and starts a replacement with explicit resume
authority. A concurrent restart returns `409 restart_in_progress`. If permanent
deletion fences the session before the restart claim or replacement admission,
the endpoint returns `409 purge_in_progress`. If the old worker cannot settle
before the bounded shutdown wait, the endpoint returns a `503` settlement error
and leaves replacement admission to a retry. A separate `409 worker_not_stopped`
response is used when the worker is still present after a successful shutdown
wait. The restart request is runtime-owned,
so disconnecting the HTTP client does not leave the session half-restarted.

Targeted dashboard recovery sends `{ revision, action }` to the same endpoint.
The revision compares the current selection, execution context and establishment
authority; it is not itself authority to use a native session. A stale selection
refuses recovery. **Retry** (`same`) retries the exact eligible Load target
and store after a definite refusal or proven exit of the exact Load runner.
It never falls back to New. A Load still in progress is not eligible.
Retry of a prepared New that provably was not issued is a separate **Retry**
case. **Start fresh** (`fresh`) explicitly authorizes New with no earlier
context; it leaves the retained transcript available. Neither action implicitly
resends the failed prompt. Plain restart, including from the CLI or TUI, does
not select either action or bypass unresolved establishment.

## Agent switching

`POST /api/sessions/{id}/acp/switch-agent` stops the current worker, spawns the target, persists `agent_name`, clears `acp_session_id` (the old id belongs to a different vendor), resolves the model from the request alone so the old backend's pick does not follow the session across vendors (as `Instance::swap_tool` does), and emits `AgentSwitched { from, to, reason }` so reducers drop backend-specific transient state and the transcript shows a divider. The composer is pre-filled with a context-primer recap, never auto-sent. CLI: `aoe acp switch-agent <session> <target> [--model <name>]`. `reason` is `manual` or `rate_limited`. Completion commits through the scoped native store under canonical exclusion. An automatic respawn retains the originating launch intent; an independent launch supersedes it and refuses the old completion.

Claude-family provider changes restart the worker, preserve conversation and reasoning effort, and reset the model to the target provider default. Active turns and background work refuse the change. The web client keeps one pending request per session across route remounts; an observed canonical provider change invalidates a late response echo, including an away-and-back transition.

## Agent profiles

A profile holds capability gates, the card-classifier alias map, MCP prefixes and title separator, special-title patterns, the memory path regex, the free-text options (`free_text_options`), and the help the dashboard shows: the sign-in steps (`sign_in`), startup error hints (`startup_error_hints`) and whether a usage limit quotes the agent (`use_agent_wording`). `resolve_for` in `src/acp/agent_profiles.rs` takes it from the `[agent_integrations.profile]` declaration of the plugin that wins the tool (see Agent profile in `docs/plugin-api.md`; only a reserved-namespace plugin such as `aoe.claude` can supply the profile of a replaceable bundled fallback key (`claude`, `omp`), and no plugin can for other built-in keys; a user custom agent with the same name shadows the plugin tool and its profile), else from the core table in that file. Each session row sends it to clients as the versioned `agent_profile` object (`AgentProfileWire`, `v`); the web client reads it from the row and keeps no per-agent table. A plugin profile sets the presentation fields; one it omits takes a neutral default, not the core entry's value. `startup_banner`, the patterns auto-naming drops from a terminal capture, is never sent to clients either, but a plugin profile can declare it, and one that omits it keeps the core entry's. `native_config_agent`, `mcp_env_refs`, `ignores_mcp_servers`, `loads_native_mcp_servers`, `replays_after_load`, `silent_orphan_grace_floor` and `reports_background_jobs` stay daemon-only and come only from the core table. Prompt execution (reset and compact aliases, driven reset, queue batching, the YOLO mode at spawn and reset) and approval-mode classification (`classify_mode`) resolve the picked ACP agent through `resolve_session`, which returns the core profile for that agent id under the session's configured reset alias, the provenance of the registry row that launches it, and the `Execution` prompts run with: core's, with the execution fields of the launching row's own plugin profile applied only when that row is Builtin or Featured. A worker pins its `Execution` at spawn (`WorkerHandle::pinned`, also passed to the runner as `--execution`, which writes it into its first record before the adapter starts), and a reattach restores it from the record, falling back to core's under the session config for a record without one. A live runner not reattached yet is classified from its record the same way. A neutral-boot launch or respawn pins core's execution, since the adapter then runs without the plugin's proxy, and a respawn whose plugin row changed pins the current row's. Its prompts and its row's client profile read that pin, except that a worker launched through a custom agent's own `agent_acp_cmd` (recorded as `Execution::own_command`) takes the `agent_clear_alias` configured now (`live_execution`), since the daemon drives that reset itself, so a plugin change reaches it only on restart; a session with no worker resolves live. `client_profile` puts the same `Execution` on the client profile, so the payload shows what runs. Classification floors both core's YOLO mode id and the executed one as unattended, so a plugin can add a floor but never lift core's. An agent is reviewed only when its core entry carries the reviewed flag and core or a featured plugin runs it: a non-featured plugin takeover (a dev plugin in `aoe.*` included), the user's `agent_acp_cmd`, a custom tool that inherits an agent through `agent_detect_as` and a request key no row serves stay unreviewed. Changing its shape needs a `WIRE_VERSION` bump. An added field doesn't, since the wire reads a missing field as its default.

Profiles are conservative: an unverified tool surface is omitted rather than guessed, so the generic tool card is the fallback. Mode-picker sources resolve in order: a `category:"mode"` config option, then the ACP `SessionModeState` channel, then, for claude-family agents only, the built-in taxonomy. Subagent indentation needs the adapter to emit `_meta.<namespace>.parentToolUseId` on child tool calls; for a profile that supports subagents the link comes from the delegation `session_message` instead (see Subagent sessions). An off-protocol subagent that streams no children (opencode's `task`) is classified by `ToolCall.raw_name` through the profile's `subagent_tool_names`, not by the mutable title an update overwrites. To diagnose a tool rendering as a generic card, compare the tool-start frame's `tool.kind` / `tool.name` against the profile; the alias map only fires when `kind` is `"other"`.

## Security model

- `fs/read_text_file` / `fs/write_text_file`: agents never touch the disk directly. aoe reads and writes on their behalf and enforces the sandbox roots (the session's worktree plus any explicit `--repo` paths).
- `terminal/*`: commands run in aoe's process, in the worktree, or inside the sandbox container via `docker exec`.
- Approval nonces are server-generated and single-use, so a compromised agent cannot synthesize one. `AOE_TOKEN` is not forwarded to the agent subprocess.
- **Sandboxed sessions** wrap the agent argv in `docker exec` while the daemon stays on the host, and `fs/*` paths are translated from container to host before the inside-roots check. Translation covers the workspace mounts only, so config, credential, and `extra_volumes` mounts are rejected. The project root's `dev`/`ino` is recorded in `SandboxInfo` and as the `com.agent-of-empires.workspace-root` container label at creation. `spawn` and `resume` refuse with `FsRootIdentityMismatch` when the pinned root is another directory; a container with no recorded identity stays unchecked. A mismatch keeps the container: **Recreate container** is the recovery, since it discards files outside the mounts. A workspace mount that `extra_volumes` points away from the project is refused as a configuration conflict before any container is touched; Terminal launches are unaffected. The image must bundle the ACP adapters, or the handshake exits with status 127.

## Prompt origin

`UserPromptSent.origin` records where a prompt entered AoE: `dashboard`, `tui`, `cli`, `mcp`, `plugin`, `aoe` (daemon-generated turns), `history` (a past prompt replayed by an import or a fork) or `unknown`. HTTP clients self-identify with the `X-Aoe-Prompt-Origin` header and the daemon accepts only `dashboard`, `tui` and `cli` from it, never from a body. It is provenance, not proof that a human was present, and `unknown` (missing, forged or pre-origin data) must be treated as untrusted.

## Global tuning (`[acp]`)

```toml
[acp]
default_agent = "claude-code"
approval_timeout_secs = 300
destructive_require_double_confirm = true
max_concurrent_workers = 100
replay_events = 0                 # 0 = unlimited; caps per-session rows (rows of still-open background work are kept) and the client buffer
node_path = ""
show_tool_durations = true
wrap_tool_output = false          # initial line wrap of tool code and raw blocks, each can toggle; tables and markdown always wrap
show_message_times = false        # local send time above each prompt and agent turn; full date on hover in the dashboard
compaction_reminder = false       # opt-in /compact nudge past the threshold
compaction_reminder_percent = 75  # 1..99
notice_display = "persistent"     # persistent | timeout | hidden; errors always persist
notice_timeout_secs = 10          # auto-dismiss delay for notice_display = "timeout"; 1..2147483
silent_orphan_grace_secs = 120    # 0 disables; Claude, Codex and omp wait longer
auto_stop_idle_secs = 3600        # 0 disables; the next prompt respawns the worker
rate_limit_auto_resume = false
```

Cold-start resume parallelism is a fixed 4 spawns, clamped to `max_concurrent_workers`, to bound Node bootup memory. `auto_stop_idle_secs` stops an event-idle worker only if AoE can verify a saved transcript for that conversation. The session keeps its sidebar slot, and the next prompt loads the same conversation. Open turns, scheduled wakes, monitors and background work prevent idle stop. Without a readable declared host transcript store, idle stop and automatic retirement for MCP changes or a new Daemon build leave the worker running. A sandboxed session whose agent declares a transcript (only Claude Code among the bundled agents) is the exception for idle stop: AoE checks inside the container that the transcript holds the text of the agent's latest reply, by its message id. If the latest turn has no reply, or only the output of a local command such as `/context`, the worker keeps running. An automatic compaction doesn't count as a turn. MCP changes and a new Daemon build still leave sandbox workers running. AoE can't see a background command in a sandbox end, so it holds off the idle stop until the session has been quiet for 24 hours. `AOE_ACP_NODE=/path/to/node` overrides Node discovery for one process.
