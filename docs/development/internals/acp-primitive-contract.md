# ACP primitive contract (`_meta.aoe`)

Core consumes generic `_meta.aoe` primitives plus standard ACP. Anything specific to one agent's own `_meta` is translated into these primitives outside core, usually by a plugin-shipped proxy sitting between the worker and the adapter. The wire shape is published as [`assets/aoe-meta-v4.schema.json`](../../../assets/aoe-meta-v4.schema.json) ([v3](../../../assets/aoe-meta-v3.schema.json)), generated from `src/acp/aoe_meta/`.

## Three versions

Each moves independently.

| Version | Where | Meaning |
|---|---|---|
| Manifest `api_version` | plugin manifest | What the plugin may declare. |
| Proxy protocol version | `_meta.aoe.proxy.protocol_version` | The proxy process and hello contract. Core speaks `2`. |
| Primitive schema version | `_meta.aoe.v`, `_meta.aoe.proxy.primitive_schema_version` | The shape of the primitives below. Core speaks `4` and still accepts `3`. |

A frame or hello naming a version core does not speak is rejected. Every primitive rejects unknown fields, so adding a primitive or a field to one bumps the primitive schema version. Core speaks the current version and the one before it.

## Hello

A proxy adds `_meta.aoe.proxy = {plugin_id, protocol_version, primitive_schema_version, handles}` to the `initialize` response, next to the adapter's own unchanged `agent_info`. No hello means a plain ACP agent: it is not held to this contract and a malformed `_meta.aoe` from it is ignored. A launched proxy that sends no hello, a different `plugin_id`, or an `agent_info` outside its declared compat is an invalid hello. Under the `refuse` failure policy that refuses the session with `StartupErrorDetail::InvalidProxyHello`; under `neutral_boot` the supervisor relaunches once without the proxy and posts a notice.

`handles` is required: the set of `parent_tool_call`, `memory_recall`, `ephemeral`, `wakeup`, `monitor`, `background_task`, `workflow_run`, `rate_limit` and `turn_error` the proxy owns for the connection. An empty set is legal and hands everything to core. For each primitive in the set, core skips its own agent-specific parsing of that data, such as Claude's `_meta.claudeCode` fields or tool results, and the plugin owns the result, so a primitive it claims but does not emit is missing. A primitive left out keeps core's fallback. `ephemeral` has no core parsing to skip: claiming it only permits emitting it.

`monitor` requires `background_task` in the same set, since a `background_task` `ended` is the only thing that ends a claimed monitor; a hello with one but not the other is invalid. A hello with `primitive_schema_version` 3 that claims `rate_limit` or `turn_error` is invalid too: a v3 frame cannot carry them, so the claim would only turn core's parsing off. `background_task` covers Bash background commands; Claude's `Workflow` launch parsing, which starts the workflow journal tailer, is dropped only by claiming `workflow_run`. Claude's `TaskStop` result, the only end signal for a killed task, is parsed unless `background_task`, `workflow_run` and `monitor` are all claimed, since core still starts tasks for any it lacks.

A proxy must claim every one of those primitives it emits: a frame carrying one outside `handles` is a contract violation and the connection is lost with `ContractViolation`.

A proxy that claims a primitive on a `tool_call` must rewrite the adapter's frame in place with `_meta.aoe` and must not replay the `tool_call` body as a separate annotation, or the call starts twice. `wakeup`, `background_task` and `monitor` are known only after the call, so anchor them to a later frame with `after_adapter_sequence`. A proxy that claims `wakeup` covers the pending window with a `lease`, since core no longer arms its between-prompt watchdog from the tool call. A lease first acquired on the frame that carries the `wakeup` covers only that wakeup (see [Leases](#leases)).

`rate_limit` turns off the `_claude/rateLimit` usage meta and the limit sentence in agent text at turn end, and `turn_error` turns off the `errorKind` and message text of a `session/prompt` error, including the `Authentication required` check. Terminal-repair (`src/server/acp_reconciler/idle.rs`) parses a lone limit sentence unless the running worker's proxy claims `rate_limit`, and never parks on a kept window. When an unprompted turn ends with no `rate_limit` claim, such a sentence wins over a kept window with no reset, since it may name the reset. A lost integration claims neither, and ingest drops every frame, so only the prompt-error `errorKind` and the text fallback return; the `_claude/rateLimit` usage meta no longer reaches capture. A kept rejected `rate_limit` window parks a turn that ends in error, on its latest reset or else the unknown-reset schedule, only when the proxy claims `rate_limit`. A cancelled turn never parks.

## Envelope

`_meta.aoe` on a `session/update`, a tool call, or a permission or elicitation request (see [Option previews](#option-previews)):

```json
{"v": 4, "key": "call-17", "parent_tool_call": "call-3"}
```

- `key` is an idempotency key. A repeat is dropped, among the last 4096 keys of a native session; a reset starts a fresh key space. A proxy must not replay a key older than that window.
- `after_adapter_sequence: N` marks a frame the proxy emitted itself, for example from a transcript tailer. It is not an adapter frame and takes no number; core delivers it after adapter frame `N`. Adapter frames are numbered from 1 per adapter process and keep counting across a conversation reset and a runner reattach, including frames the runner sheds from a full queue. At most 1024 frames may wait; a reset drops them.
- `lease` is described below.
- Primitives: `parent_tool_call`, `ephemeral` (drop before the reducer), `memory_recall`, `plan_proposal`, `tool_presentation`, `option_preview`, and the lifecycle primitives below. Among `session/update` frames, `parent_tool_call`, `memory_recall`, `plan_proposal` and `tool_presentation` are read on `tool_call` updates only, where the first three produce the same events as the matching agent-specific path. `plan_proposal` is also read from a `session/request_permission` request's `_meta.aoe` to fill `Approval.plan`; a malformed envelope there reads as absent. For a non-destructive approval, a nonblank request-level proposal wins over the supported raw `ExitPlanMode` input; a blank or absent one falls back to the raw input. A destructive approval carries no plan.

Frames are consumed in arrival order before they are mapped to events (`src/acp/acp_client/aoe_ingress.rs`).

A `session/update` with no `_meta.aoe` is an unanchored adapter frame: it is counted and delivered in arrival order, never held. A proxied agent may omit the envelope on any frame, which opts that frame out of `after_adapter_sequence` ordering and is not a contract violation.

## Tool presentation

`tool_presentation: {icon, label, primary, chips, role}` is the header of the call's card, carried as `ToolCall.tool_presentation`. `icon` is a name, preferably a lucide kebab-case one such as `calendar-plus`; a client draws its default icon for a name it does not know. `role` is `todo_list` or `workflow` and asks for the todo or workflow card. A client draws the header only for a tool call of kind `other`. `workflow` applies only to kind `other`; `todo_list` applies to any kind but needs a `todos` array in the call's input. Limits, in characters: `icon` 32, `label` 64, `primary` 256, at most 6 `chips` of 32 each. A header over a limit is a malformed frame, which for a proxied agent loses the integration. `role` and the limits are new in v4: a v3 frame with `role` is malformed, and a v3 header over a limit is accepted and clamped to it when carried.

Without one, core builds the header from the agent profile's `tool_presentations`, keyed by tool title (plugin API 74), on the `tool_call` and again on the `tool_call_update` that brings the input, titled or not. That header never replaces one the agent sent, and only it carries `omit_args`, the input arguments the card hides.

## Option previews

`option_preview: {option_id, markdown}` previews one option of a `session/request_permission` (matched on the option's `optionId`) or a form `elicitation/create` (matched on the option's value). Core reads it from the request's `_meta.aoe` and from each option's own `_meta.aoe`, and carries it as `ApprovalOption.preview` or `ElicitationOption.preview`. Each envelope previews one option. In a form, a request-level preview applies only when exactly one option in the whole form has that value, and never replaces the option's own preview. Requests do not pass through the ordering and key checks above, so a malformed envelope on one is ignored.

## Limits and turn errors

Read on any update kind, on live frames and on the frames a runner replays to a daemon that adopts the turn (below). They are read on an `ephemeral: true` frame too, so a proxy can send them on a frame of its own that never reaches the transcript. Frames from a subagent's session are not read. A proxy claims each one it sends in its hello's `handles`, plus `ephemeral` for an ephemeral frame. A plain ACP agent may send them too. Both are new in v4: a v3 frame with either is malformed.

- `rate_limit: {status: allowed|warning|rejected, resets_at, window, overage: allowed|rejected}`: one quota window's state. `resets_at` is an RFC 3339 time. A `rejected` window with no `overage: allowed` is kept until the turn ends; any other status, or `overage: allowed`, drops the window again. Windows are kept by `window` (absent is its own window), so each has one reset, and a report with no `resets_at` does not replace one that was still ahead when the report was received. Reports of one window apply in receipt order, even when `after_adapter_sequence` holds one back. A turn that ends while one is kept parks the session until the latest future reset, as a prompt error of kind `rate_limit` does. When no kept window has a future reset, one with no `resets_at` parks it on the unknown-reset schedule, and one with a past reset does not park. A rejected report with no `resets_at` that arrives between turns counts only for an unprompted turn that starts within 60 seconds of it; a later one discards it, and a prompt drops every window. One that belongs to a turn does not expire while that turn runs. One held for ordering counts only for its own turn: the turn it arrived in, or else the next to open.
- `turn_error: {kind: rate_limit|billing|auth_required|overloaded|server_error|other, message}`: why the current turn is about to fail. Send it on a `session/update`, usually an `ephemeral` one, before the `session/prompt` error response; it applies to that error and is cleared at the next prompt. `rate_limit` and `billing` park the session (`billing` with no reset), using `message` as the status when set. `auth_required` ends the turn as a missing login: the prompt error ends the connection rather than only the turn, as Claude's `Authentication required` does. The resulting startup error carries `cause` `{"kind": "auth_required"}`, which account failover and the dashboard read. A restart reads the matching typed launch error. Failover matches message text only for an error without a cause. The dashboard also matches text when the cause has no remediation of its own. The other kinds end the turn as a plain error. When a turn error is present, core does not read the error's `errorKind` or text.

A daemon can die mid-turn, and the next one adopts the turn from the runner. So it can classify the completion, the runner keeps the open prompt's delivered `rate_limit` and `turn_error` frames, only for the prompt's own session and for at most 8 entries: each `window` is one and `turn_error` is another. It keeps the latest `turn_error` and, per `window`, the latest rejection with a `resets_at` and the latest one without; any other report of that window replaces both, and so does a newer dated rejection. A rejection with no `resets_at` replaces only an older one with none. Past 8 entries the stalest window goes with all its frames, but not the one on the frame of the latest `turn_error`. The runner sets `_aoe/received_at`, in epoch milliseconds, in the params `_meta` of every update, over any value the agent sent; kept copies carry it. The daemon judges a report and the start of the turn a frame opens by it, or by its own clock when there is none. A non-ephemeral frame is kept as an `ephemeral` copy with only its `v`, `key`, anchor and these two fields, so its content does not reach the transcript twice; when the hello does not claim `ephemeral`, it is not kept. A full queue sheds neither a queued signal frame that no newer one replaces nor a replayed one. Each new attachment gets them ahead of anything still queued and, when the completion was already delivered, ahead of that completion too. A daemon that attaches with no turn in flight ignores that completion and drops the windows with no reset that no turn owns; dated windows and the windows of a turn stay. The next prompt drops the kept frames. A runner older than this sends no `turn_signals_kept` in `SessionReady`; for a turn adopted from it, core falls back to its own `errorKind` and text parsing even when the proxy claims `turn_error`, and a `rate_limit` window the previous daemon consumed is lost.

## Leases

`lease: {id, kind: busy|task|compaction, op: acquire|renew|release, ttl_ms}` holds the session as working without further frames. `ttl_ms` is 1 to 3,600,000 and required for acquire and renew. A lease expires on its own, so a dead proxy drains. A live `busy` or `task` lease suppresses the silent-orphan and between-prompt watchdogs; any live lease but a wakeup-only one refuses a conversation reset. Replayed history never grants a lease, and a conversation reset releases every lease.

A lease first acquired on a frame that carries `wakeup` is wakeup-only: it covers only that wakeup. Its renewals keep that, even one that arrives after it expired, until it is released. Other work needs a lease with another id, and a live lease that already covers work never becomes wakeup-only. A wakeup-only lease holds the watchdogs as any `busy` or `task` lease does, with one exception: while a rejected `rate_limit` window that would park is kept, it does not stop an unprompted turn from ending and parking. The mark lives in one daemon connection, so after a daemon restart a renewal without `wakeup` counts as work, and at most 256 marks are kept: past that the mark of a lease no longer held is forgotten, so a late renewal of it counts as work.

## Lifecycle primitives

Read on any update kind, and forbidden together with `ephemeral: true`. Replayed history emits none of them and takes no lease from them.

- `background_task: {id, state: started|ended, ttl_ms, status, exit_code}`: emits `BackgroundTaskStarted` or `BackgroundTaskFinished`. It is listed as a commandless row in the panel's shells group, labelled with its id, and keeps the session `Running` until it ends. On `ended`, the optional `status` (`completed`, `failed`, `stopped` or `killed`) and integer `exit_code` record how it finished; without a `status` it folds as `completed`.
- `workflow_run: {id, state: started|ended, ttl_ms, progress: {label, completed, total}}`: emits `WorkflowRunStarted`, `WorkflowRunProgress` and `WorkflowRunFinished`. Open runs keep the session `Running` and clear on `ended`, a conversation reset or a clear.
- `wakeup: {at, reason}`: emits `WakeupScheduled`. `at` is an absolute RFC 3339 time, never a delay.
- `monitor: {description}`: emits `MonitorArmed`. On a `tool_call` or `tool_call_update` it belongs to that `toolCallId`: a `background_task` `ended` with that id ends it, even on the same update, and so does the call failing. Until then, or with no call to name, it keeps an idle worker until the session has been quiet for 24 hours. Send a watch with a known end as a `background_task`, which holds the worker until it ends.

`started` requires `ttl_ms` (1 to 3,600,000) and `ended` forbids it. `status` and `exit_code` are allowed on `ended` only, and any other `status` value is a malformed frame. `completed` may not exceed `total`. Ids must not be blank.

A `started` repeated for an id that is still open renews the task lease and emits no `Started` again (a `workflow_run` renewal still emits its `progress`).

### Derived leases

`background_task` and `workflow_run` hold a `task` lease for `ttl_ms`: `started` acquires or renews it, `ended` releases it. A lease that expires without an `ended` finishes its task or run when the session is next idle between prompts, so a lease that lapses mid-turn finishes after the turn. A conversation reset, a re-hello and a lost integration finish every open task and run. These leases live in their own namespaces, so a derived lease never collides with an explicit lease of the same id, and they share the 256 lease bound and its `LeaseOverflow` failure. The bound counts live leases plus lapses not yet reported, so a long turn cannot pile up lapses; a new id is refused while the two together fill it.

## Failure

For a proxied agent, a frame that breaks the contract, an overfull hold buffer or an overfull lease table emits `Event::IntegrationLost` and core ignores the agent's later frames. The same event with reason `proxy_exited` follows when the proxy, or the agent behind it, exits after its hello, unless the daemon stopped or restarted the session. Nothing then continues unproxied: a prompt queues until a respawn or reattach assigns a session. A process that has not announced itself is never held to this.

## Conformance

`aoe acp lint-stream <ndjson|->` checks a recorded agent-to-client stream, one JSON-RPC frame per line, and exits 1 on any finding. `--require-hello` also fails a stream with no hello. Plugins run it in CI. It replays the stream through the same ordering as the runtime, starting a fresh key space whenever a result carries a new `sessionId`. An update for any other session than the latest result is skipped as the runtime drops it, but still takes its adapter number, so frames for a session that arrive before its `session/new` result are not checked. It checks the hello (on an initialize result only), envelope shape and version, empty keys, keys reused on a different update, lease ttl and unknown lease ids, the lifecycle primitives' rules, and a `background_task` or `workflow_run` that ends without a start (all applied at each frame's anchor), more than 1024 frames waiting on an anchor, anchors beyond the end of the stream, and the four `tool_call`-only primitives elsewhere, and a primitive outside the hello's `handles` (`unclaimed_primitive`). On `session/request_permission` and `elicitation/create` it checks only envelope shape, on the `_meta` of the request and of each option the runtime reads, with the same codes. It does not count simultaneous leases: a recorded stream has no clock, so it cannot tell which have expired.
