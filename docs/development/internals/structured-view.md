# Structured View Internals

Contributor reference for the structured view (ACP) subsystem. Users want the [Structured View overview](../../structured-view.md) instead.

aoe is the ACP *client*; each agent (Claude Code, Gemini, `aoe-agent`, ...) is the *server*. The daemon (`aoe serve`) supervises one detached worker per session and brokers the protocol between that worker and the web and TUI clients.

## Worker lifecycle

Workers are detached `aoe __acp-runner` processes that outlive the daemon. `aoe serve --stop` drops the connection without terminating them, and a later daemon reattaches over the control socket, so in-flight turns survive a daemon stop, crash, suspend, or build-only update. `aoe acp stop|kill <session>` terminates one deliberately.

Each runner registers at `<app_dir>/acp-workers/<session_id>.json` (pid, socket path, cached ACP session id, `build_version`, `runner_version`) beside its `.control.sock` and `.log`; `aoe ps --acp --dead` lists them. The runner terminates ACP v1: it owns the handshake, the turn, and every JSON-RPC id on the agent's stdin, while the daemon speaks a length-framed control protocol over the control socket. Notifications and turn completion share that one ordered channel, so a turn's terminal event cannot overtake the chunks before it. That wire order is not an application-event completion barrier: asynchronous SDK notification dispatch can lag terminal or handshake bookkeeping.

Invariants worth knowing before touching this code:

- **One owner per generation.** Every spawn, attach and respawn has a local lease epoch tied to its captured runner generation. Shutdown, the reaper, the drain task and the reconciler refuse stale authority. A spawn completing after a stop tears its own runner down instead of installing it. Stop remains pending until its captured runner and scopes retire and any directly owned child is reaped, holding prompts and refusing resumes while the reconciler retries.
- **Compatibility is not liveness.** `runner_version` is 7 and the control wire is v8. The optional registry `control_protocol_version` is a prerequisite, not proof of native usability; missing/null stays Unknown without rewriting old records. Unknown, incompatible or unconfirmed live ownership is refused before adoption, replacement, budget or queue effects. The actual connected Unix peer must match the captured PID and kernel birth before Attach. Compatible v8 workers retain the existing build-staleness replacement policy.
- **Prompt admission responses.** HTTP refusals preserve the admission decision's status, headers and body.
- **Process-group termination.** Runners are group leaders via `setsid`, and every termination path signals the group, so the node wrapper and SDK child die with the runner rather than reparenting to PID 1. Prefer the verbs over `kill -9`, which leaves the runner no chance to clean up.
- **Self-termination watchdog.** A runner polls its own registry record and exits when abandoned: record gone, superseded, or detached from any daemon past a 48h retention window (reset on reattach). This is the backstop for a daemon that dies without killing its runners.
- **Detach buffer.** Ordinary outbound frames have a 4096-frame budget. Two bounded bootstrap slots and retained completion/loss items preserve management progress without reducing it; all share the 128 MiB byte bound. Admission charges actual retained completion bytes, prefix included, and reserves loss bytes separately. After identity announcement, continuing notifications wait for real writes rather than evicting the backlog. Detached overflow remains best effort. Reverse calls outstanding at detach are cancelled toward the agent and queued replies are dropped; `terminal/release` remains idempotent cleanup.
- **Native-session admission.** Only lifecycle results select native identity; notification and callback metadata never do. Native content remains historical, including content reporting an unknown SID; it grants neither current-state effects nor callback, filesystem or terminal permissions. Pending replay covers the producer's full bounded ordinary, bootstrap and retained-item budget and charges original control-wire bytes. Authenticated incomplete replay is accounted and closed without forwarding its tagged partial content. Stored history is not rewritten.
- **Qualified publication.** Current events retain their captured constructor or request scope through queueing. Contention waits outside publication locks, then revalidates that same scope; stale events become historical. Native forwarding waits for confirmed journal publication of its exact qualified `ThinkingStarted`. Failure, historical publication or a closed confirmation refuses submission, without replay or Native outcome. This confirms local admission, not Native execution or output. Matching terminal correlation settles only that original operation.
- **Publication order.** One bounded writer FIFO owns host DATA and full SDK completion items, including metadata, captured context, journal confirmation and pending responder ownership. It allocates sequence numbers before attachment writes, journal commit, control fold and broadcast, without retaining sequence or global worker/lifecycle locks across store I/O. Borrowed processing and replay are created only inside sequential completion; acknowledgment follows the actual durable result. Flush observes all earlier jobs. Proven retirement queues cleanup in that same order; the exact counter slot is retired and removed only after its journal, budget, seal and cached-projection cleanup succeeds.
  Queue admission alone does not prove journal or live-delivery completion.
  Post-EOF restart-budget notices use this lane and recheck the original owner
  before allocating their sequence.
  An already committed Native phase returns its original durable sequence.
  Its unused candidate is released only on the same still-current, nonretired
  counter slot; real missing rows remain Unknown rather than implying main idle.
- **Clear display boundary.** Successful Fresh publishes `SessionCleared` with the establishment journal's certified `clear_after_seq`. Transcript rows retain their actual creation sequence through patches. Web and TUI place the new conversation's pre-result messages and plan after that boundary without rewriting or duplicating raw history. The cut is display metadata, never Native identity, readiness or operation authority.
- **Command preparation.** Before enqueue, the client freezes its original receipt, Applied projection, owner and operation correlation. The first lifecycle-locked capture fixes the permission; subsequent waits cannot rebase it onto a newer generation. Identified lifecycle or registry contention waits outside physical guards within one deadline, with cancellation on client termination. The same anchored profile, candidate and live owner are revalidated before the command is queued once. No Native RPC or user intent is replayed.
  Cancel consumption retains that captured permission through bounded contention waits before arming, sending and publishing. It neither recaptures a successor nor retries an issued Native send.
  A successful Fresh result waits for the same Original physical exclusion before local adoption, even if the caller deadline has passed. Contention never reissues New.
- **Launch authority.** Preparation pins the native profile, title, lifecycle generation and provider under owned namespace, submission and instance exclusion. Startup is reserved before those preparation guards are released; hooks and readiness never run while holding them. Blocking admission owns its namespace guard through native checkpoints, including caller cancellation.
- **First creation.** Inserting a genuinely absent structured row captures its sole Original attempt. Setup finalization retains that attempt and its selected target; permission is consumed once after the same-generation and selection checks. It proves neither Native readiness nor permission to retry an unresolved outcome.
- **Establishment readiness.** Initial client capture is observational, without physical Native admission competing with original replay. Applied binding and replay durability precede actual SDK usability, then final physical admission. The waiter retains its captured client, establishment and original deadline. Saved-mode restoration retains the same source through waiting and permission capture; concurrent Fresh cannot redirect it.
  Replay completion requires both SDK consumption of the exact closing marker and confirmed forwarding of that marker, regardless of their scheduling order.
- **Producer-owned cancellation.** Spawn records exact process identity before awaiting readiness; attach captures original identity and scope at admission. Cancellation wakes connection and handshake work. Abort closes the captured control socket and bounds task join. Failed joins retain original SDK, constructor and publisher custody and block retirement acknowledgment; physical retirement remains separate.
- **Borrowed attachment.** Before installation, timeout or waiter drop releases only the attempted connection and reservation. Retry preserves the original runner and turn. Explicit stop claims the captured original before waking its handshake. A captured stop may displace an uninstalled observer, never an installed replacement.
- **Exact scope retirement.** Scoped runners persist their exact transient unit alongside PID and generation; unscoped and unresolved ownership are distinct. Explicit stop waits for only the captured unit to stop and become empty before settling. Rejected or timed-out scope retirement keeps its lease and retry debt, even after the leader exits. A SID wildcard never authorizes ACP retirement or recovered purge cleanup.
- **Original callback I/O.** Filesystem and terminal requests require their actual written Original constructor or successful Original receipt, a reported SID matching the established SID when known, and the same live replay and owner fences. Framing acquires no decision stamp or lifecycle exclusion; their effect handlers revalidate namespace, lifecycle and registry guards without blocking subsequent Native stdout frames. Missing Current permission never supplies Original authority; pre-write, lost, superseded, stopped and deleting sources are refused. Pending constructors relay callbacks without waiting for their own result.
- **Original human decisions.** A needed handshake approval or form carries a positive `OriginalRequestStamp`, frozen before queueing, rather than a missing Current stamp. Its real journal publication and live responder grant only its exact `original_decision_nonces` capability, including before Applied and across that same Original's confirmation. Main input and unrelated controls remain gated on Native readiness. Source validation covers publication, answer consumption and actual Native response writes; contention waits outside the responder map, retaining the exact nonce and publication without refreshing purpose or replaying RPCs. Retirement, replacement and connection loss revoke the capability. Current decisions still require their own positive Applied stamp.
- **Reverse-response settlement.** Publishing a decision to the daemon's control socket does not release its captured callback duration. Only the matching attachment's `ServerCallSettled`, sent after the source-checked Native response write attempt or terminal refusal, releases it; deadline or connection loss retains the existing cleanup path. Fresh waits for that duration. This acknowledgment proves neither Native acceptance nor a successful tool or user outcome.
- **Control-channel recovery.** A live runner's control-channel loss can redial only the captured runner under the same lease. Registry identity, kernel birth and live Native admission remain required. Native Prime, explicit stops and `agent_unresponsive`, `prompt_orphaned` or `user_forced` keep their existing paths. Recovery uses the shared restart budget, 3 per 60 seconds, and at most 3 attempts with a 3-second resume deadline and existing backoff. Confirmed replay completes outside that attempt deadline. Exhaustion reports the captured loss, never a successful Native outcome or permission to replay input.
- **Mid-turn reattach.** `ResumeSession` reobserves the same Native actor without New, Load or Fork. Its authenticated greeting snapshots the latest admitted request and matching cached completion together. Admission does not prove a Native write. Only the exact head and local epoch settle adoption; older results retain their original correlation as history, never replacement authority. Written/outcome qualification requires the actual pending call's frozen receipt and window. Native idle/watchdog inference cannot manufacture completion or authorize replacement.
  A Pending Fresh attachment certifies only its same owner's sealed predecessor store, not Current authority. An authenticated, still-pending written Original invocation can open collection of its later genuine result. A complete original prefix and closure must commit before the outcome gains a new seal. Earlier local startup metadata lies outside that collection; an already-completed cached head cannot manufacture a missing seal or Original invocation.
- **Completion publication.** One bounded historical fact in the existing establishment journal records the latest genuine Native prompt's diagnostic and terminal sequences independently. Actual request IDs are ordered only within their original runner identity. Replayed components already committed are neither appended, folded nor broadcast again, even after ordinary retention removes their rows. Same-runner Fresh preserves that fact, not its old authority. Local-only refusal creates no Native publication receipt.
- **Establishment failure custody.** Native New, Load and Fork outcomes use the same attempt-qualified establishment receipt and ordered replay path. Rejected, unsupported and unknown outcomes preserve the selected conversation and history; they do not consume a fork/import seed to permit an implicit New. There is no separate fork-rejection receipt or checkpoint. Physical retirement, producer completion, binding/projection settlement and controller-journal acknowledgment remain distinct obligations.
- **Startup requeue.** Failed startup and an ended attached connection can clear the reconciler's attempted-session pin. This preserves the existing retry budget and still passes canonical admission; a requeue ID grants neither a new native invocation for Pending/Blocked authority nor permission to reset conversation selection.
- **Managed consumer fixture custody (`cfg(test)`).** The private host re-enters its current libtest executable as the real production runner, with separate argv, socket and birth-observation files for each launch. The actual native parent records the original child's birth before waiting/reaping; cleanup may only compare that birth, never adopt the current occupant of an old PID. A helper panic remains a permanent fixture failure even if the body ignores its join result. The host completes owned cleanup and restores its environment before reporting that failure; unconfirmed cleanup still aborts before restoration. These fixtures require the original Node shim dependencies, not a separately built normal `aoe` executable.
- **Background recovery.** Retained allocation witnesses bind only to the actual established Control receipt; adoption revalidates the original identity before transcript I/O. Retained selectors, never current configuration or paths alone, choose the source. Child progress and END retain the child's allocation without a prompt outcome or Written window. Captured teardown can publish Detached only for the exact durable allocation, including unfinished children of a finished workflow; it does not prove Native completion or success. Failed allocation reads retain cleanup debt. SDK teardown cancels local readers before joining their event drain; Native work and durable witnesses remain. Private witnesses and transcript paths never reach clients.
- **Subagent sessions.** A profile with `supports_subagents` declares ACP subagents. `SessionIngress` admits a child only after an admitted `subagent_update` names it. Child permission and elicitation requests remain supported; filesystem and terminal requests are refused because they assume the root workspace. Child traffic uses `handle_child_notification`, not root dedup or compaction. Only source-qualified Current child traffic contributes watchdog liveness; a running child holds the turn through the 30-minute off-protocol floor. Historical replay grants neither liveness nor input authority.
  The adapter's parent-to-child `session_message` supplies the delegation card ID and the child's `parent_tool_call_id`. A reply or hand-back completes that card; background children follow roster state. Child tool calls and model reach the transcript under that card. `SubagentUpdated` is a merged, last-write-wins snapshot.
  The reducer folds `runs` separately: each idle-to-active transition adds one.
  Clients keep that count across snapshots and do not recount covered frames.
  Stop uses `session/cancel` for the child through `POST /api/sessions/{id}/acp/subagents/{child_id}/cancel` or control protocol 8, only with announced `capabilities.cancel`. The client freezes Current parent, route and capability. The wire carries parent, child and original `NativeRequestScope`; the runner retains attachment, owner and selected-parent checks through the scoped Native write. The emitted notification names only the child. Protocol 5/6/7 remains incompatible. Grandchild `session_message`s are dropped. Reset is refused while a child runs. `session/load` does not restore children; the resumed tailer resolves retained async agents.
  Native ingress freezes the physical source, observed parent SID and admitted
  ancestry before queueing or pending replay. Private persisted metadata, not
  payload IDs, carries that proof. Historical child snapshots may update display
  records without root effects. Both child/resource arrival orders require
  matching checked source, parent, allocation and delegation-card provenance
  before joining a child to a current background resource; missing legacy proof
  stays unqualified.

Owned-runner unit fixtures require a freshly built normal `aoe` binary from the
same candidate and feature set. CI builds `--no-default-features --features vendored
--bin aoe` before bare-core unit tests and `--features e2e-tests --bin aoe` before
macOS unit tests. Targeted runs may set `AOE_TEST_ACP_RUNNER_EXE` to that matching
binary; fixtures never build it or borrow a stale executable. The separate
Node-free default-build proof remains independent.

## Native autonomous lifecycle

The optional Native ACP extension negotiates
`_meta.ompAutonomousTurns.version = 1` in both initialize directions. Only
positively observed `_omp/autonomous_turn/start` and its matching
`_omp/autonomous_turn/end` establish and settle independently initiated root
work. Ordinary content, accounting, compaction and silence remain historical;
they cannot manufacture either boundary.

The original physical actor allocates a source-local lifecycle ordinal. Its
root SID, run identity, physical birth and original context are frozen before
queueing. This readonly qualification stays private and `history_only`; it
creates no Original/Written request, Native input permission, callback grant
or child/resource authority. Main request completion and failed-main budgets
remain independent. An autonomous terminal cannot manufacture main-idle
knowledge when retained main history is unknown.

Same-original reattachment restores the captured readonly constructor and
revalidates its original fence. The authenticated greeting retains the latest
actual start/end alongside the independent cached prompt result. These facts
share the existing bootstrap slots and byte bound, not another frame allowance.
An old main completion cannot release autonomous work, and late old-source
boundaries cannot take ownership of replacement work.

One bounded nullable `autonomous_commit_json` fact on the existing establishment
row commits with its real event. It survives ordinary row retention and
deduplicates already committed phases without new sequence, fold or broadcast.
Cold replay reads events, this fact and high-water in the same read transaction.
Missing legacy proof stays unqualified; malformed present proof is an error,
not an empty history or zero frontier. Migration59 reconciles the nullable
column idempotently without rewriting `seal_json` or `prompt_commit_json`,
inventing legacy authority or renumbering Frontier60. A fenced host orphan
boundary retires only its captured old custody; it is not a Native terminal.
Public HTTP/WebSocket serialization omits the private lifecycle proof and run
identity. Reduced activity does not imply current Native controls.

## Owned retirement and idle decisions

Stop-intent consumers compare the complete observed intent, including its token,
and an attested PID/generation/birth record under the same per-session registry
flock. The claim freezes the original runner before that flock is released for
retirement capture. Reaper, installation and drain paths recheck the original
lease and identity; malformed or unreadable intent can fence admission but
cannot authorize a signal, handle release or a synthetic user-stop receipt.
A separately kernel-qualified owner exit can settle its own retained custody.
Lease epochs are not `Instance.lifecycle_generation`.
Registry resume verification strictly reads ownership even without a Stop token;
quarantined or unreadable records never become permission through token absence.
A non-destructive attached detach retains lifecycle exclusion through its final
synthetic-work sweep, without holding the lifecycle mutex during publication.

An explicit native stopped-resume first completes original retirement without
consuming the intent, then reserves supervisor capacity. The native transaction
rechecks the bound row and exact intent before committing its transition and
consuming the token. Agent/provider switches select their destination before
arming its sole establishment attempt in that transaction. Restart, explicit
Start and prompt delivery, including accepted queued intent, preserve the
captured reservation through launch instead of rearming its unborn producer.
Already-present, cancelled, pending-retirement and capacity refusals leave the
stop fence intact; capacity refusal also preserves the stopped native row and
generation. An applied native write with unconfirmed publication is reported as
applied/unconfirmed, not as an uncommitted refusal. This is not a cross-file
atomicity guarantee.

Registry admission uses nonblocking flock acquisition. An attachment's existing
three-second absolute budget begins before registry admission and follows its
registration, revalidation and handshake stages. Supervisor worker and lifecycle
map guards are released before waiting, then all ownership fences are rechecked.
An already-born runner's self-registration has one three-second budget and uses
its armed lifetime shutdown future for cancellation. Its native birth guard
precedes registry acquisition and remains held through complete native birth;
publication uses that acquired registry guard without nested flock acquisition.
No timed blocking mutator can change ownership after refusal.
Contention is deferred/unknown, not absent ownership,
native channel loss or permission to replace a conversation. The reconciler
refunds only a charged tick, retaining prior failures; an uncharged preliminary
probe receives no refund. These bounds do not claim arbitrary synchronous
filesystem I/O is deadline-bounded.

Retained ownership also retains a decision driver. A post-birth refusal
preserves the original registration, client and receiver as one claimable
continuation in the existing retirement resources.
The reconciler claims it before its ordinary resuming skip, with the same actor,
lease, original connection choice and remaining post-install obligations. It
does not replay a native request or charge, refund or forget another attempt.
Pending values and futures contain no strong lifecycle lease. Stop cancels an
active claim before waiting for the existing retirement gate; cancellation
returns the original continuation, and retirement drains its queued final
identity without restoring control authority.
Installation recovery waits on writer-backed orphan and resource reads without
holding the global worker lock. The same owned payload survives a recovery
deadline; bounded reacquisition rechecks the registry, exact lease and physical
identity before installing its handle. A retry recognizes only that original's
matching Running lease and identity, without calling lifecycle installation
again or admitting arbitrary Running work.
Large pre-install values use one owned payload allocation which moves unchanged
between a reservation and its existing custody slot across retries. Registration
completion is boxed only when registration was deferred; the post-install future
keeps its existing allocation. Ordinary reservations and prompt-touch results
remain inline rather than gaining a per-request allocation.

The original resources retain immutable SDK identity results, including an
assignment queued before a first drain. Physical retirement does not make a
broadcast frame or cached routing SID durable custody. The native controller
captures its full source selection and exact prepared destination, then commits
the retained result through the existing bound native store before acknowledging
the original retirement. ACP identity, pending establishment metadata, route
provenance and exported-default-store markers participate in this checkpoint.
The exact local producer and captured runner birth must still own its completed
retirement entry; equal native generations or SIDs do not substitute for that
ownership. An equal SID alone never authorizes route enrichment: a newer route
is declined or refused, while an unchanged legacy route can gain the original
SDK's positively observed marker through the existing attestation writer.

Keep, Stop, resume, restart, archive/trash, snooze, agent/provider switches and
profile/worktree conversions use that native-controller boundary. Native flocks
are released before joining the original producer, then reacquired for the
checkpoint; no listener completion is awaited under those flocks. An applied
write with failed canonical adoption still retires its captured original actor,
but leaves metadata custody pending until a healthy checkpoint or known
supersession permits acknowledgment. Background retirement also includes
handleless original constructors killed externally by the CLI: only their
captured kernel-qualified death can settle them when their registry record is
gone, without weakening the exact stop-intent claim or consuming its token.
An enqueued selector may already be applied when persistence fails. Cleanup retains
its dispatch lease and cannot retire a replacement or cancel newer pending or
restart requests. Storage failure neither waives original physical retirement nor
grants replacement authority.
After original physical/producer retirement and any deferred-original-receiver
drain, absence of a captured binding obligation avoids native write/adoption.
An unconfirmed Original projection retains its exact retirement custody. This completion
does not prove that a normal installed drain consumed every SDK result before
its existing retirement abort; establishment durability owns that separate
barrier. After a proven Stop,
the controller still attempts its exact health-independent reservation release
when checkpoint or publication fails; this neither rolls back the Stop nor
acknowledges unconfirmed metadata.

A committed permanent purge can settle its exact original projection only through
the existing purge-owner journal, after proving the captured producer and runtime
retired. This records permanent-forget custody, not a Native result, Applied or
Ready. Row absence alone grants no authority.

Non-destructive quota parking retains its existing release and capacity policy:
it is not a physical retirement and gains no metadata-ACK hold or private-frame
authority. Readiness requires binding and ordered replay durability; neither
parking nor a retirement checkpoint supplies that permission.
Background metadata repair cannot take a Keep or purge journal's acknowledgment;
those controllers retain their own durable retirement checkpoint.

Restart publication holds that same flock through staging and rename and returns
an explicit refusal on contention. Claim/take and accepted Clear decisions share
the exclusion. Idle and exact-intent retirement preserve markers. Other existing
Clear policies apply only after phase, lease, handle and attested full-owner
checks accept the stop; cancellation requests, preexisting stopping phases and
failed or superseded claims never clear. A request published after the accepted
decision survives subsequent teardown and retries, even for the same generation.
The reaper consumes a preserved request only after original retirement, matching
that original attested owner; a replacement owner's marker survives even if its
numeric generation is identical.

Idle reaping takes the existing submission barrier before its fresh substantive
activity, in-flight turn, open-tool and pending-interaction probes. A bound
physical-profile/row-creation/native-generation witness and ordered complete-store
mutation write one identical dormancy stamp to memory and disk. Absence or a
failed write is not an applied mark. Workers/lifecycle exclusion fences the exact
running lease and its admitted activity sequence through the stop decision and
handle transfer. Submission exclusion is released before asynchronous client or
process retirement. A declined decision rolls back only its exact witness and
stamp; a newer wake, queue, row, profile or generation is never overwritten.
Native observation acquisition and reload happen before workers/lifecycle
guards; the qualified observation remains held through their nonblocking
acceptance, without a second native reload inside those maps.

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
| Ordinary local prompt result | Emits `PromptRuntimeError` then one `Stopped("prompt_failed")`. SDK result provenance and reported code do not establish provider origin. The connection, native identity and history remain available for the next explicit request. |
| Ordinary adopted runner completion | Preserves the same diagnostic and failed terminal, ordered before a new local turn. Aborted completion is not success. |
| ACP transport or control closure | Remains a connection failure, including idle EOF and closure after a request error. It is not relabelled as a provider response or automatically retryable evidence. |
| Rate limit | Retains its existing distinct quota parking path. Error ingestion does not authorize a fresh conversation. |
| Lifecycle load rejection | Preserves the selected conversation and transcript history. Continuation remains blocked pending explicit recovery, not an implicit `SessionContextReset` followed by New. |
| State, Status and clients | Failed completion closes the main turn. Background records do not grant current main-turn authority or reopen a failed main. Transcript, usage and pending approvals/elicitations survive. No implicit prompt replay occurs. |

An issued native reset and its default-option requests remain SDK-owned through settlement and publication, independently of the caller's deadline. Default-option tasks retain their duration READ through the result publisher. While a Native operation still owns that READ, source-qualified callbacks can inherit it despite a queued Fresh writer, retaining it through actual reverse-write settlement. New Native requests cannot bypass Fresh, and the existing drain frontier still applies before arm. See the [session persistence contract](../../structured-view/controls.md#session-persistence) for caller-visible timeout and recovery behavior.

Main adoption follows actual normal and diff-comment input boundaries, not live
background work. Canonical failed main outcomes keep terminal inference latched
through retained attachment, accounting and ambient progress until a genuine main
input or outcome supersedes them. Background restoration cannot reopen a failed main.

`prompt_failed` never replays the failed request. A distinct already-explicit
queued intent may follow under the existing governor only while the same current
native channel is genuinely Available. Unknown/refused/lost ownership cannot wake,
spend a retry budget or deliver that intent. A late cancel cannot replace the
already-published failed terminal.
Unsupported-session prose in an ordinary prompt error cannot discard the native
SID or authorize reset; the next explicit input uses the same available runtime.
Ordinary request failure preserves actual approval and elicitation responders.
Qualified channel unavailability instead retires impossible owned controls and
folded/SQL pending metadata without synthesizing approval decisions or nonce
resolutions. Historical diagnostics and transcript content remain intact.
A refused management attachment, including a borrowed pre-Hello timeout, does
not establish native-channel loss. Its current controls remain unavailable,
while retained turn/tool/monitor state, callback history and retry-budget
boundaries remain intact. Only actual qualified native loss closes those
durable boundaries; no synthetic prompt completion or permission answer is emitted.
An SDK-private pre-loss pending-request set can remain frozen until explicit
teardown; this is not permission for new native I/O or callback effects.
An already correlated completion remains its genuine outcome even if its SDK
relay marker, or a later relay, fails. The separate connection loss fences
further native controls; it cannot rewrite a completed result as `NativeLost`.
An unreachable SDK output route releases only an outcome already correlated by the control reader, before waking ordered-loss foreground cancellation. SDK output EOF and actual SDK close share that retirement path. Ordinary runner EOF does not release a marker still readable by the SDK; its earlier ordered completion remains deliverable.
An idle established command loop observes the ordered loss boundary so SDK
close cannot wait forever for that foreground to finish. Pending-ingress
overflow fails closed, discards its uncommitted replay and establishes its own
ordered protocol-failure boundary; it does not wait for the SDK close that
depends on foreground completion.

Control wire v9 preserves Native establishment receipts, result custody and replay
ordinals independently of proxy adapter frame counts. `SessionReady.adapter_frames`
is the baseline for frames the attachment will not replay. Queued updates and
`AdapterFramesShed` markers advance the count in delivery order after readiness.

Shared turn delivery, pending-initial-turn drains, dormant queue wakes and the
existing rate-limit auto-resume admission consult qualified unavailability
before resume, publication, redelivery-budget or mutation effects. Refusal
retains queued and pending intent; it is not a startup failure.
Admitted requests and notifications share the identity fence for their effects.
A pending human response therefore does not block native progress, a later
prompt error, or EOF dispatch. Identity begin and commit/replay take exclusive
access; candidate requests wait for commit without holding shared access.
An explicit reset still waits for old callback replies within its existing
deadline. Expiry leaves the conversation and unanswered cards intact; it does
not answer or discard them.

The existing terminal claim records the failed outcome of its owned main turn.
Ambiguous later output, thinking or accounting cannot mint a second main-turn
terminal for that failed owner. Native content and tool/background bookkeeping
still flow, and background work keeps its own records. The main failure can
therefore remain Error while background work continues. An explicit next prompt,
successful intentional conversation reset, or new runtime ownership releases
the local outcome fence. This is producer ownership, not permission to retry,
replace a provider, or create a conversation. Rate-limit parking for owned
outcomes is unchanged. Error and Idle alone never authorize effects.
A completed adapter-initiated idle turn consumes its terminal claim, so a stale
Cancel cannot terminate it again.

Optional `PromptRuntimeError.evidence` carries source, operation, independently
observed runtime facts, blocking scope, reported code, ingestion time and the
publishing worker epoch. Unknown origin or recoverability stays unknown.
Terminal observations use the separate instance lifecycle-generation namespace.
Publication rejects superseded workers before allocating a sequence, persisting
or folding. Snapshot metadata is a diagnostic hint, never effect authority.
Admission-refusal and quota-resume producers use the same per-session
sequence-and-publication critical section; a separately allocated sequence must
not escape that fence.
The exact original drain may still publish its tagged tail while its current
lease retains retirement custody, including a late native session ID needed for
Keep handoff. This does not authorize an absent uncaptured publisher, a replaced
lease, or publication after the retained join slot is quiesced. Retirement-only
publication does not mutate an absent worker or replacement configuration.
Adopted completions capture their head and local epoch without claiming a terminal.
Publication reserves capacity, validates original evidence and rechecks that exact
head/epoch before settlement. Genuine older results remain historical even after
local supersession. No synchronous guard crosses an await. SDK EOF first fails
pending requests. Its close callback drains the local prompt and correlated nonprompt outcomes through publication
before fatal connection handling. It never waits indefinitely for unresolved
native requests. Early abandonment still cancels the prompt's owned future.
An adopted completion uses the existing private SDK completion-marker lane.
Its payload holds the bounded classified diagnostic and original request evidence,
not raw error data or another local outcome's waiter.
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

### Current native-input projection

Physical worker liveness, sidebar Status, operation diagnostics and native-input
availability are separate facts. `AcpConnectionUnavailable` exposes only bounded
source/cause/local-phase fields; neither EOF nor a banner asserts process death.
Original event semantics and the captured owner/native context stay private,
including when journal failure substitutes an `AgentStartupError`. The common
projection rechecks physical profile, instance lifecycle generation, original
worker epoch and the live connection latch after waits. A stale producer cannot
allocate a sequence, persist, fold or mutate the current instance.

Cold replay, warm folds, status/list consumers, lag recovery and WebSocket
snapshots use that projection. Historical readiness is never current health;
a genuine current owned Available receipt is sufficient without a historical
ready event. Current loss dominates an earlier ready receipt. An unreadable or
refused owner remains unavailable or Unknown, not permission to replace it.
An actual positive owned channel receipt can heal only a connection-error Status
under the same context, owner and epoch fences. The observed control frontier stays
held through status mutation; a later operation invalidates the old snapshot.
Operation diagnostics and history survive. Cached identity, a superseded subject
or a sticky live loss cannot perform that repair. A typed channel loss
at final delivery still returns `unavailable` (HTTP 409) and never becomes
retryable worker-not-ready permission. Before publication, refusal preserves
pending and named queued intent. After publication, the admitted request
supersedes the pending initial turn even when its forward is refused; the named
queue row remains parked, and no native input is replayed.

Web background Stop actions for the root or a child use the live session's
cancellation path and recheck the current connection and native-input admission
at the gesture. A cached card, Unknown receipt or callback from a replaced
session cannot authorize a POST.

Current Web snapshots carry integration loss separately from startup and
operation errors. Its reason stays visible without native-input readiness,
does not grant that readiness and does not replace unrelated diagnostics or
offer startup repair by itself. An accepted current snapshot's explicit
`integration_lost: null` clears the diagnostic; older snapshots, legacy omission
and raw session assignment do not.

Publication samples supervisor worker state before taking publication or instance
exclusion. Producers and native-control admission try the native flock/cache
without blocking under workers/lifecycle guards. On contention, they release both
global guards, wait outside them and recheck every current lease/actor/native fence
before effects or sequence allocation. The original pending event is retained
exactly once. Read-only current-availability projection initially returns Unknown
on native, lifecycle or registry contention. Identified contention settles outside
those guards, then freshly
requalifies the exact owner, lease and native scope at the same frontier without
requiring a new ACP event. Stable Unknown, supersession or loss cannot become Ready.
The existing attach deadline also bounds the control Hello exchange, not just
socket connection and runner registration.
A timeout while observing an attested retained runner releases only the borrowed
attachment and re-arms the existing reconciler tick. It does not manufacture a
persistent ownership refusal, terminate native work or authorize replacement.

Stop preserves its exact Original establishment projection and binding checkpoint
before advancing the generation. Unqualified trailing frames cannot change its native store.
Keep handoff may explicitly capture a metadata-only publisher capability in its
existing original retirement resources, under the promoted root generation,
physical profile, row creation, exact runner birth/lease and selected conversation/store.
Only correlated SID observations survive that capability, with readiness false;
old turn/status/callback traffic consumes no new-root sequence. The original
native-control fence remains unchanged and cannot gain input or fresh-conversation
permission from metadata custody. Replacement or a newer choice supersedes it.

The live `reduced_state` wrapper sequence qualifies `connection_ready` and
`connection_unavailable`. A same-sequence refresh is meaningful; an older
snapshot or covered raw frame cannot overwrite newer authority. Socket-open,
session IDs, cached views and optimistic rows grant no controls. Disconnect and
view reopen withdraw authority without discarding the previous diagnostic.
Only actual current Available enables native mode/config/cancel/responders.
Graceful Stop obeys that native gate. Explicit local force-end remains available
after server-confirmed cancellation or an accepted graceful cancel for this
session/turn. A refused gesture never arms escalation or queues cancellation
across Unknown.
Web native admission synchronizes its state and socket-status references together
in layout. The app's Stop receives the current session/turn callback directly,
independently of the SDK's passive adapter publication. Retained callbacks keep
their original identity; they cannot redirect an old gesture to a newer turn.

The runtime-only `prompt_wake_eligible` snapshot field separately represents the
existing explicit WorkerDown queue/wake and initial-start governor, including ordinary known
absence, dormancy, snooze and rate-limit parks. It is not native health, generic
unreadable/ambiguous-owner admission, automatic replay or fresh-conversation permission.
An installed, current owned connection that completed Initialize but still awaits its initial session result retains only explicit initial-start intent eligibility. The producer qualifies its lifecycle lease, Native context and connected owner under the existing observation fence. It does not claim Native readiness or admit generic phase-zero Unknown. Stop, loss, replacement and completed-driver observations revoke the claim; the daemon still rechecks submission under its existing governor before any Native input.
TUI consumers accept the live wrapper at sequence zero and same-sequence
refreshes too. They retain wake eligibility separately from native readiness;
the optional wake field is deserializable live metadata but is omitted from
`AcpState` serialization, never cached/history authority. Both full-screen and
embedded management disconnects withdraw the accepted receipt. Submission and
native responder/mode/cancel effects check it before consuming a composer,
recall edit or picker selection. Existing named queue edits/deletes, link opening
and read-only picker inspection remain management/local actions. Local plan
inspection (open/read, rendered/raw, copy and close) likewise needs no native
decision authority; approval decisions still require it. Refused new
intent cannot silently become a queue write; a retained ordinary request failure
alone does not withdraw a genuine current Available receipt.

Current work and current actionability stay distinct in the WebSocket projection:
a RunnerRecord management admission refusal disables native controls but preserves
the observed active/cancelling/compacting turn, tool/thinking state and historical
pending responder metadata. Actual qualified SDK/control/native channel loss
retires impossible current controls and work; neither projection fabricates a
human response or rewrites the original event history.

A header can precede raw catch-up. Covered raw frames still restore fields absent
from the reduced snapshot: configuration/results, usage and cost baselines,
capabilities, diagnostic text, cap/park bookkeeping, wake/monitor/primer state
and background-agent history. They cannot replace current native availability,
turn or responder authority, and only a matching prompt echo settles its local POST.
Replay tracks turn context at its own raw cursor separately: an old stop followed
by a new prompt must reset cap/park metadata even when the newer visible snapshot
is already active and steering is enabled. Actual same-turn steering retains that
turn's metadata; neither case rewrites current turn or callback authority.
Queue listing is safe on socket-open, but unconfirmed cached intent remains local
until a current Available or explicitly governed wake receipt permits migration.
An empty queue listing preserves unconfirmed cached rows; confirmed drained rows
are never re-created.
A queue GET may reconcile only the unchanged local queue it began reading.
Acknowledged delivery settles the named row again, and retained-row replies
upsert by ID, so a delayed list cannot erase new intent, duplicate a refused row
or resurrect an already-claimed row.

## Terminal handoff

Terminal handoff persists intent before retiring the original runner. It retains that intent through proven retirement, the exact Terminal commit, required terminal launch and projection cleanup. Cancellation or a committed-write adoption failure leaves recoverable debt, not a successful receipt. Recovery selects the matching intent and original authority; reservation age never permits another driver to steal it.

A CLI-resumable handoff preserves the final native conversation and its exact execution/store binding, including newer identity from that recorded execution. Missing custody remains pending rather than launching a fresh conversation. Restore the original native store or explicitly bind a verified target with `aoe session set-session-id SESSION ID --store /absolute/store`. Explicitly clearing the ID with `aoe session set-session-id SESSION ""` authorizes a fresh terminal conversation. Target changes require completed original retirement, no active launch and proof that the captured target cannot still execute; they retain handoff identity and invalidate older generation results. The physical census includes renamed sessions and nonzero pane indexes on the captured server. Names, launch markers and a missing receipt alone never prove absence. A receipted dead pane may remain for the ordinary start path to remove. A live, unowned or mismatched pane is retained. Unknown scoped Native ownership also retains debt; an Unscoped observation does not attest arbitrary detached Native processes. See [session resume](../../guides/session-resume.md) for operator prerequisites and recovery limits. Retry disable to adopt an already-live matching pane without another launch.

Handoff snapshot capture observes typed registry contention outside title and
instance lifecycle locks. It retains the captured producer within that
observation's deadline and rechecks the same intent before mutation. An actor
mismatch leaves debt; waiting never replays a Native request or terminal launch.

Enabling Structured view commits its eligible selected load target and replay
intent before starting the adapter, under the same full conversation/store and
lifecycle comparison as the view change. Stop during the first load preserves
that choice. The binding keeps its existing provenance: a durable selection does
not prove native load success, applied replay or readiness, and does not authorize
accepting superseded callbacks or an implicit new conversation. This selection
checkpoint is separate from native-result and replay durability.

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

Raw event frames carry one required, flat `scope`: `history_only`,
`session_current`, or `operation_current`. The event payload and its shared
allocation do not change. Missing or invalid qualification cannot grant current
effects. Qualified historical content remains visible in its original
conversation, without inventing a prompt or turn association.

`session_current` permits freshly qualified session usage, configuration, mode,
and command observations, including idle sessions. It does not acknowledge a
selection request, clear its error, end a turn, or repair connection health.
`operation_current` additionally requires the genuine original request and its
still-current owner. A stale genuine outcome can settle only its exact
still-owned local pending request, identified by its original operation UUID and
request nonce; that exception does not update current model, diagnostics, or
Native permissions. Replay preserves that correlation, but content, equal
values, session IDs, and temporal windows never acknowledge requests.

Metadata arriving after successful New retains its closed positive Original
receipt across pending application. Queueing captures the same owner, reported
SID, generation and postimage; publication rechecks that constructor scope.
Commands cannot grant main-input readiness or rebase an old observation.

A Native prompt observation window opens only when the real `ChildStdin`
accepts the complete newline-bearing request frame, synchronously before flush.
The Native reader freezes its observation before its first delivery await.
Concurrent written prompts remain ambiguous: no newest prompt is selected.
Uncertain output belongs only to original written requests observed at that
ingress; an old queued frame cannot taint a later prompt. Exact response IDs
close only their original windows. Temporal observation is not prompt causality,
successful RPC completion, or permission to perform a new Native effect.

An output-attribution diagnostic requires an original result and a `Written`
observation whose exact window is marked uncertain. Silence, thinking, compaction,
notices and steering do not by themselves diagnose missing output; historical
results retain their content without gaining temporal authorship.

A positive main-prompt cancel does not prove an individual tool's outcome.
Partial output and its recorded uncertainty survive reload without a fabricated
tool result or terminal state.
The daemon folds the event stream once per WebSocket connection into two projections, so clients do not re-derive them:

- **Control state**: turn flags, pending approvals and elicitations, usage, plan, modes, slash commands, shipped as `reduced_state` on connect, on lag snapshots, and after events that can change a serialized control field (see `projects_control_state` in `src/acp/state.rs`). Other events, such as message chunks, send only `transcript_delta`. The reconnect cursor (`last_seq`, TUI `since`) also advances from `transcript_delta.seq`, so clients must not rely on `reduced_state` to advance a streaming cursor. `unchanged` names the cold fields the socket already holds, which the daemon omits rather than re-serializing. The connect frame is folded over the whole session even with a `since` cursor, because clients adopt it verbatim.
- **Transcript rows**: a `transcript_snapshot` on connect plus a `transcript_delta` (`Append` / `Patch` / `Remove`, reconciled by row id) per event, with `GET /api/sessions/{id}/acp/replay?view=rows` for history. Presentation (markdown, tool cards, diffs) stays client-side.

With a `since` cursor, retained prefix events advance the projection watermark
without recreating historical rows. Tool lifecycle and latest output survive
the cursor, so later completions keep their correlation and turn ends close
only still-open tools once. Turn endings discard orphaned output; metadata
alone does not reopen completed or elicited tools. After broadcast lag, both
projections rebuild from retained history before processing queued frames.
Operation-scoped terminals settle only their original waiter. They do not prove
that unrelated or background Native tools ended. Without exact tool ownership,
the transcript preserves partial tools until their own Native terminal event.

Hidden-prefix folding retains the same journal metadata as visible folding, including HTTP message markers. Both use one tool-closure predicate: an operation-scoped `Stopped` never globally closes tools or consumes their buffered output. Replaying overlapping sequences remains idempotent.

The web carries a `tool_start` row's streaming output separately from its eventual tool result. Ordinary and subagent cards render that partial output while leaving the tool part open; no completion, stopped flag, or end timestamp is fabricated. An actual terminal replaces the partial display. This retained-prefix handling does not recover starts already removed by journal retention.

Trash inspection orders unfinished snapshots by their first content event rather
than tool start order. Replacement snapshots keep that order. Turn endings move
orphan snapshots into read-only history without inventing stopped rows or feeding
that output into subsequent tool invocations.

Raw event frames still stream for what the daemon does not model (worker lifecycle latches, monitor and wakeup badges, the usage cost baseline, rejected prompts). A client reading only the projections passes `?frames=0`, as the native view does. A `notice` row carries a failed startup, a dead turn, a refused mode switch, or an auto-resume; the native view renders it inline while the web shows the same information as a dismissible banner.

The daemon also owns prompt dispatch: `POST /acp/prompt` runs `acp::dispatch::decide` and returns `sent`, `steered`, or `queued`, and the server-owned queue persists follow-ups until its turn-end drain. Cancelling and compacting turns always queue; a dormant worker is sent the prompt so the request wakes it.

## Retained history consistency

Retained page identity combines the event-store incarnation with the session
revision. Every append or replacement invalidates the complete snapshot.
Bounds and identity are read in one SQLite transaction; independent indexed
first/last lookups avoid scanning payloads for metadata. A stale identity reaches
the HTTP client as a conflict, while coherent successful pages carrying different
identities are rejected as inconsistent metadata. Neither may publish mixed rows.
Unchanged incomplete histories retain their identity for cheap refresh probes.
Identity installation reserves SQLite's writer before checking its schema, so
concurrent first openers cannot race a read-to-write upgrade. Reentry preserves
the existing incarnation and session revisions; lock waiting remains bounded by
the connection's busy policy.

File-backed retained reads reuse the independent query-only search reader, not
the event writer. Identity, bounds and raw rows share one read transaction; commit
and release the reader before JSON decoding. Private memory and temporary
databases use their original connection and still release it before decoding.
Raw retained pages preserve scanned rows and cursors without turn alignment.
Forward retained replay keeps reducer state across pages.

Migration 54 installs identity only when `acp_events` exists. An existing empty
database defers to the normal EventStore opener, which creates schema before
identity. Corruption and access failures are not empty-database cases. Backward
cursors remain strict within SQLite's signed sequence range; a larger unsigned
cursor includes the maximum stored signed sequence rather than dropping it.

## Persistence and the context primer

Transcripts persist in a SQLite event log. The web client mirrors each session's reduced state into `localStorage` (`aoe:acp-state:v1:<sessionId>`, 7-day expiry, full replay past the origin quota) so a reload hydrates instantly and fetches only the seq delta.

Unconfirmed queued prompts without attachments are persisted separately per row under `aoe:acp-pending:v1:<sessionId>:<rowId>` (7-day expiry; attachment rows are excluded to protect origin quota), while confirmed or removed rows write a terminal tombstone under `aoe:acp-pending-done:v1:<sessionId>:<rowId>` before deleting the pending entry. When a tab reloads or opens a session, `withStoredPendingRows` and `adoptPendingRows` merge active pending entries from other tabs and drop any legacy transcript copy that another tab already marked done, so edits never resurrect a confirmed or cancelled prompt. `clearAcpCache` removes all three key families (per session on session delete, and globally on logout).

Schema 55 stores qualification separately from unchanged event JSON. Legacy
unqualified rows remain historical; migration preserves payloads, sequences,
private subjects, attachments, historical reconstruction, and existing durable
retry-budget spend. SQLite backups include committed WAL contents through the
SQLite engine, not a copy of the main database file alone.

Native ACP HTTP history decodes each existing JSON replay page incrementally, with a fixed-size read buffer and no copy of the entire encoded body. Replay pages and individual events or rows may exceed 16 MiB; the generic daemon response decoder remains size-bounded. The native history decoder retains the 15-second body-read deadline, requires a complete valid document through EOF, and cancels a pending body read if its caller is dropped. Count-based paging and raw/rows cursor metadata are unchanged. This does not change the pre-existing WebSocket message limits.

An interactive cold open loads recent-first rather than folding from seq 0.
Ordinary backward replay, including `view=rows`, trims a leading partial turn
when older rows remain. The client paints the tail and pulls a small `since=0`
prefix for the composer's handshake state. Scrolling to the top prepends older
history with the scroll position frozen. Each page fetches both frames and rows;
failure on either leg abandons the page without advancing its cursor.

Failed context restoration preserves the selected conversation and history; it never authorizes an implicit New. An explicit reset can render the "Conversation context reset" callout and offer `GET /api/sessions/{id}/acp/context-primer?before_seq=<reset-seq>`: a compact recap of the last ~20 turns, capped at ~24k characters with bulky tool I/O omitted, pre-filled into the composer and never auto-sent.

`aoe-agent` ships as sources inside `aoe`, is installed into the data dir on demand (a digest over its lockfile and sources decides whether the installed copy is current), and persists each native conversation in `${AOE_ARTIFACT_DIR}/aoe-agent-<native-session-id>.jsonl`. Only completed user/assistant text is persisted, not tool calls. A load of a missing or unreadable transcript fails explicitly without changing the selected conversation; without an artifact directory, sessions are ephemeral and load is unavailable.

## Permission modes and model channels

Modes come from `NewSessionResponse.modes`, and the picker shows whatever the adapter reports; Gemini's `auto_edit` / `yolo` fold onto `acceptEdits` / `bypassPermissions`. YOLO fires `session/set_mode("bypassPermissions")` after `session/new`, best-effort. `claude-agent-acp` gates that mode on `ALLOW_BYPASS=1` in the daemon's environment; without it `set_mode` returns "not available" and the session stays `default`, surfaced as an amber notice.

Model and reasoning-effort selectors arrive over two wire mechanisms, normalized into one dropdown: `SessionUpdate::ConfigOptionUpdate` (a full snapshot of every selector whenever one changes, so the client replaces its cached list) and the `unstable_session_model` capability (`SessionModelState` on `session/new` and `session/load`, switched with `session/set_model`). With both present, `config_option` wins, since it has a push path; `session/set_model` only acks, so the client synthesizes the confirming update. The UI is pessimistic (the chip keeps the prior value until a confirming update arrives) to avoid snap-back on slow tunnels. The cached list clears on `AgentSwitched` but survives `/clear`, since capabilities are process-scoped.

Selector persistence and backend changes are fenced against disk reloads. Model/config-option and legacy mode requests share the provider switch's per-session submission lock; worker readiness waits run outside the instance mutation lock.

Session notices (`SessionUpdate::Notice`) are live advisories, not conversation history. The adapter only sends them when the client advertises `clientCapabilities.session.notices`; without that it folds each one into a bold-label agent message indistinguishable from the model's reply, so advertising the capability is what makes them identifiable. They ride on `AcpState` capped and scoped to the current turn, which is what feeds the dismissible strip on both surfaces, and they also land in the transcript as an `advisory` row, which unlike a `notice` row both surfaces render, so the history survives a dismissal. Dismissal is client-local: the folded list is shared, so clearing it server-side would blank every other client.

Notice IDs use the durable event sequence, not the count of retained events, so replay after pruning preserves client-local dismissal.

Approval nonces are server-generated and single-use, and are never revealed to the agent. Resolving an already-resolved approval clears the card quietly.

## Stuck-turn watchdogs

Managed Native completion requires the matching RPC result. Silence, cost updates and callback cleanup cannot infer it or authorize cancellation, replacement or `session/load`.

**Force end turn (client)** is a local control, not a Native completion. No streaming chunk for 30s with no tool in flight surfaces the button; a tool in flight or latched compaction phase keeps it hidden.

Only same-current Native owner, SID, generation and receipt qualify runtime
compaction. Structured cues and recognized lifecycle text request that existing
producer stamp; historical or foreign cues cannot latch a replacement's phase.
Contended cues retain their exact Original scope without blocking the reader.
Runtime consumers requalify it; unresolved qualification stays Busy. Armed Fresh
pins its explicit new Original before ingress, even when the lifecycle generation
does not change. Older Originals cannot move that conversation's runtime fold.

Compaction updates publish `ConversationCompactionStarted`, `ConversationCompacted` and any reported `ConversationCompactionSummary`. Background work is tracked independently of the main prompt: an async `Agent` follows its transcript, and a backgrounded `Bash` starts from `toolResponse.backgroundTaskId` and finishes from the transcript's matching `<task-notification>`. The shared file watcher has a 30s reread for dropped events and a 500ms fallback poll. Adapter `async_task_*` updates are not used because their AIR extension strips Read output. Host transcript monitoring does not apply to container-local sandbox transcripts. Reattachment restores local observation without finishing Native work or discarding its durable allocation evidence.

Task monitoring uses the host Claude store captured for the launch or attachment.
Transcript completion matches task ID and captured tool-use ID in the machine header, never quoted summary or result text.
Reusing a task ID supersedes its prior monitor, which cannot retire the replacement.
Pending tasks block conversation reset and idle shutdown, and restore canonical busy status after daemon restart or reattachment.
Client busy indicators include tasks without changing the main-turn rules for sending prompts or Esc-to-cancel.

## Rate-limit handling

A backend reporting the account-level `errorKind` `rate_limit` or `billing_error`
ends the main turn with `RateLimit` and `Stopped { reason: "rate_limited" }`
without discarding a healthy native actor or its background work. The durable
park holds ambient turn inference, pending delivery and idle reaping; observing
the same actor through Attach or a Ready receipt is not replay consent.
Canonical park metadata is independent of worker liveness.

Managed terminal repair can park an attested autonomous run that ran no tool.
The run's own transcript must contain only the usage-limit message and final
usage evidence. Repair rechecks the run and worker ownership before retirement.
Ambient quota reports do not authorize a park, and repair cannot settle an
open Native prompt.

Quota windows such as `five_hour` and `seven_day` belong in `RateLimitInfo.kind`,
not in `errorKind`. `RateLimitInfo.resets_at` uses a reset attributed to the
rejection: the reported epoch for its window, or a reset parsed from its status
text in the stated time zone. When neither gives a usable reset, it stays `None`.

Original prompt quota hints remain bound to their authenticated physical source
and Written window across control reconnection. Unnamed quota reports normalize
to `rate_limit`; another window's reset cannot supply the rejected window's time.

Historical control has three states: known present, known absent and indeterminate.
Foreign operations and unqualified legacy rows cannot change qualified turn or
quota ownership. A missing retained prompt does not prove an agent-initiated turn.
Cold reconstruction uses only the retained contiguous suffix. An older prompt
before a missing row cannot establish that no later quota or terminal occurred.
A live cursor crossing a sequence gap also discards older logical ownership,
without changing the independently durable budget.

Schema 57 adds `known` to the existing durable retry-budget row. Indeterminate
ownership clears only this bit, preserving `spent` and `armed` across retention
and restart. A missing row is indeterminate; neither replay nor a new Native
admission reconstructs a zero budget. Initial zero requires a truly empty
journal's first inserted event. Owned outcomes and existing qualified host
resets can reset a budget. Budget changes commit with their event.
A matching local refusal closes only its admission; it invents no Native outcome
and preserves park and budget knowledge.

Indeterminate control refuses automatic continuation, retry breadcrumbs and
budget exhaustion claims. It still permits attested read-only attachment and a
distinct explicit input after native readiness, without New, Load or old-prompt
redelivery. Session-list snapshots expose this distinction as
`rate_limit_known: false`. WebSocket control snapshots expose `rate_limit_park`
as `"none"`, `"armed"`, `"exhausted"` or `null`; omission also means unknown.
Clients derive park and exhaustion controls only from these canonical snapshots,
never raw historical stops. A projection-frontier mismatch reports unknown
without advancing the frame's sequence. Storage errors fail the query or close
the stream, rather than reporting an absent or unknown park.

For a known qualified park with `[acp] rate_limit_auto_resume`, the reconciler
resumes the same worker once `resets_at` plus a 15s grace passes. With no reset
from either source, it waits an hour after the park, doubling the wait per
redelivery (1h, 2h, 4h, 8h, 16h). Each selected continuation re-delivers the
interrupted prompt once and consumes its independently durable retry budget,
capped at 5 per streak. After that, the session parks on
`Stopped { reason: "rate_limit_exhausted_retries" }`. `RateLimitAutoResumed`
breadcrumbs record retries; they never reconstruct or refund that budget.
Indeterminate control remains held rather than exhausted or reset to zero.
Nothing un-parks a session on a timer otherwise: dispatch treats a known park
like idle dormancy, permitting distinct explicit input.

Manual retry does not require auto-resume opt-in. Both paths serialize selection,
breadcrumb and chosen delivery under one submission guard. Newer queued intent
can supersede the interrupted continuation while preserving queue and attachment
order. An attested retained owner is reobserved through read-only `ResumeSession`,
never an Attach-to-Spawn fallback.

Automatic account failover retains the captured park until the target's actual
bootstrap is usable. Release revalidates the same park, frontier, generation and
Native permission before selecting input. A typed Load quota or authentication
refusal retires its captured target and restores the prior account and binding;
it neither consumes the park nor authorizes Fresh.

## Crash-loop park

A worker that exits within ~10s (broken command, missing adapter, failed handshake) logs a `warn` on the `acp.runner` target and counts against a respawn budget: more than 3 spawns in a rolling 60s parks the session, publishes one `AgentStartupError`, and stops auto-respawning. Recovery is a dashboard retry, `aoe acp restart <session>`, or an `aoe serve` restart.

A respawn reuses the stored launch, which can't rebuild a sandbox container. During the respawn backoff the drain asks the runtime whether the container exists; when the runtime says it is gone, the session parks at once with `AgentStartupError` whose `cause` is `{"kind": "container_missing"}`. A runtime error, or no answer within the backoff, lets the respawn go ahead.

## Restart

`POST /api/sessions/{id}/acp/restart` restarts the structured-view worker without
changing the selected agent. It first validates the stored session and requested
agent, then fences new launches and cancels pending construction before waiting
for launch exclusions. Both early-constructor and running-worker retirement use
the same captured original target. Its delegated native binding checkpoint must
commit before ACK and replacement admission; physical absence alone does not
settle metadata debt. A stopped resume carries its existing reservation directly
into launch rather than admitting twice. Journal or handoff ownership refuses
checkpoint takeover, and failed foreground commits retain custody.
A concurrent restart returns `409 restart_in_progress`. Permanent deletion
fencing the claim or replacement admission returns `409 purge_in_progress`.
If the old worker cannot settle before the bounded shutdown wait, the endpoint returns a
`503` settlement error and leaves the replacement admission to a retry. A
separate `409 worker_not_stopped` response is used when the worker is still
present after a successful shutdown wait. The restart request is runtime-owned,
so disconnecting the HTTP client does not leave the session half-restarted.

### Governed initial intent and explicit Fresh

While establishment is unresolved, a prompt may be accepted as a host-only
intent in the existing bounded actor queue. Its `202` response with disposition
`sent` and no `queued_id` proves host admission, not a Native prompt write.
Only the same captured Original attempt, generation, profile, choice, producer
and client may issue it after genuine Applied confirmation and ordinary Native
operation capture. Stop before that write settles this intent once without a
Native prompt or cancel RPC; a replacement cannot inherit its payload.

The authoritative live snapshot can expose `host_prompt_intent` independently
of Native readiness and `turn_active`. Web Stop and TUI Ctrl+C submit that exact
UUID to the existing cancel endpoint. A supplied stale, missing or replaced
identity refuses without falling back to whichever Native turn is current.
After actual issue, cancellation still needs the matching original request and
unchanged Native authority. Bodyless Native cancellation retains its own checks.
Host-only Stop does not retire the physical worker or display worker-stopped
chrome. Completion, Stop, Fresh, failure and supersession invalidate the host
identity; cached/replayed state cannot restore it, and reconnect must reobserve
the live source. Other Native and child controls inherit no host-only permission.

Fresh requires explicit confirmation against the `recovery.revision` captured
when the recovery gesture opens. The public revision is an opaque 32-byte array,
a stateless comparison digest, not authority. It covers the complete private
comparison state, including checkpoint namespace distinctions, without exposing
endpoints, userinfo, routing/config/socket paths, container or Prime snapshots.
The server compares it with the same freshly fenced canonical state before
Stop or New, then retains the full internal Expected/CAS checks. A changed or
missing revision requires reobservation and renewed consent, never silent
retargeting. Successful recovery does not resend a stopped prompt; a later
explicit send waits for actual current Native readiness.


## Agent switching

`POST /api/sessions/{id}/acp/switch-agent` stops the current worker, spawns the target, persists `agent_name`, clears `acp_session_id` (the old id belongs to a different vendor), resolves the model from the request alone so the old backend's pick does not follow the session across vendors (as `Instance::swap_tool` does), and emits `AgentSwitched { from, to, reason }` so reducers drop backend-specific transient state and the transcript shows a divider. The composer is pre-filled with a context-primer recap, never auto-sent. CLI: `aoe acp switch-agent <session> <target> [--model <name>]`. `reason` is `manual` or `rate_limited`. Completion commits through the scoped native store under canonical exclusion. An automatic respawn retains the originating launch intent; an independent launch supersedes it and refuses the old completion.

Claude-family provider changes restart the worker, preserve conversation and reasoning effort, and reset the model to the target provider default. Active turns and background work refuse the change. The web client keeps one pending request per session across route remounts; an observed canonical provider change invalidates a late response echo, including an away-and-back transition.

## Agent profiles

A profile holds capability gates, the card-classifier alias map, MCP prefixes, special-title patterns and the memory path regex. `resolve_for` in `src/acp/agent_profiles.rs` takes it from the `[agent_integrations.profile]` declaration of the plugin that wins the tool (see Agent profile in `docs/plugin-api.md`; only a reserved-namespace plugin such as `aoe.claude` can supply the profile of a replaceable bundled fallback key (`claude`, `omp`), and no plugin can for other built-in keys; a user custom agent with the same name shadows the plugin tool and its profile), else from the core table in that file. Each session row sends it to clients as the versioned `agent_profile` object (`AgentProfileWire`, `v`); the web client reads it from the row and keeps no per-agent table. A plugin profile sets the presentation fields; one it omits takes a neutral default, not the core entry's value. The host-owned fields always come from the core profile for the agent id (what the daemon executes; neutral for an id with no core entry), under the session's configured reset alias: clear and compact aliases, driven reset, the YOLO mode id, the legacy mode fallback and the fullscreen probe. The one-shot banner patterns, `native_config_agent` and `expands_mcp_env_refs` stay daemon-only and come only from the core table. It changes only the payload clients receive. Prompt execution (reset aliases, queue batching), reviewed status and approval-mode classification (`classify_mode`) read the core profile for the agent id, until the resolved ACP implementation (#5319) supplies provenance. Changing its shape needs a `WIRE_VERSION` bump.

Profiles are conservative: an unverified tool surface is omitted rather than guessed, so the generic tool card is the fallback. Mode-picker sources resolve in order: a `category:"mode"` config option, then the ACP `SessionModeState` channel, then, for claude-family agents only, the built-in taxonomy. Subagent indentation needs the adapter to emit `_meta.<namespace>.parentToolUseId` on child tool calls; for a profile that supports subagents the link comes from the delegation `session_message` instead (see Subagent sessions). An off-protocol subagent that streams no children (opencode's `task`) is classified by `ToolCall.raw_name` through the profile's `subagent_tool_names`, not by the mutable title an update overwrites. To diagnose a tool rendering as a generic card, compare the tool-start frame's `tool.kind` / `tool.name` against the profile; the alias map only fires when `kind` is `"other"`.

## Security model

- `fs/read_text_file` / `fs/write_text_file`: agents never touch the disk directly. aoe reads and writes on their behalf and enforces the sandbox roots (the session's worktree plus any explicit `--repo` paths).
- `terminal/*`: commands run in aoe's process, in the worktree, or inside the sandbox container via `docker exec`.
- Approval nonces are server-generated and single-use, so a compromised agent cannot synthesize one. `AOE_TOKEN` is not forwarded to the agent subprocess.
- **Sandboxed sessions** wrap the agent argv in `docker exec` while the daemon stays on the host, and `fs/*` paths are translated from container to host before the inside-roots check. Translation covers the workspace mounts only, so config, credential, and `extra_volumes` mounts are rejected. The project root's `dev`/`ino` is recorded in `SandboxInfo` and as the `com.agent-of-empires.workspace-root` container label at creation. `spawn` and `resume` refuse with `FsRootIdentityMismatch` when the pinned root is another directory; a container with no recorded identity stays unchecked. A mismatch keeps the container: **Recreate container** is the recovery, since it discards files outside the mounts. A workspace mount that `extra_volumes` points away from the project is refused as a configuration conflict before any container is touched; Terminal launches are unaffected. The image must bundle the ACP adapters, or the handshake exits with status 127.

## Prompt origin

`UserPromptSent.origin` records where a prompt entered AoE: `dashboard`, `tui`, `cli`, `mcp`, `plugin`, `aoe` (daemon-generated turns) or `unknown`. HTTP clients self-identify with the `X-Aoe-Prompt-Origin` header and the daemon accepts only `dashboard`, `tui` and `cli` from it, never from a body. It is provenance, not proof that a human was present, and `unknown` (missing, forged or pre-origin data) must be treated as untrusted.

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
wrap_tool_output = false          # initial line wrap of tool output blocks; each block can toggle
compaction_reminder = false       # opt-in /compact nudge past the threshold
compaction_reminder_percent = 75  # 1..99
notice_display = "persistent"     # persistent | timeout | hidden; errors always persist
notice_timeout_secs = 10          # auto-dismiss delay for notice_display = "timeout"; 1..2147483
silent_orphan_grace_secs = 120    # 0 disables
auto_stop_idle_secs = 3600        # 0 disables; the next prompt respawns the worker
rate_limit_auto_resume = false
```

Cold-start resume parallelism is a fixed 4 spawns, clamped to `max_concurrent_workers`, to bound Node bootup memory. `auto_stop_idle_secs` stops a known-idle worker with no in-flight turn (the session keeps its sidebar slot and shows `Stopped { reason: "idle_auto_stop" }`); mid-turn or indeterminate historical control holds ambient idle inference. The check runs about once a minute. `AOE_ACP_NODE=/path/to/node` overrides Node discovery for one process.
