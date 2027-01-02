# HTTP API Reference

`aoe serve` exposes a small HTTP API so external orchestrators (other
agents, MCP tools, CI scripts) can drive sessions without attaching to
a terminal. This page documents the orchestration endpoints. The web
dashboard uses the same API surface plus additional internal routes.

## Authentication

TCP endpoints require authentication unless the server was started with
`--no-auth`; see [dashboard security](guides/web-dashboard.md#security) for
token and passphrase modes. Token authentication accepts three transports:

| Transport | Example |
| --- | --- |
| Bearer header (recommended for clients) | `Authorization: Bearer <token>` |
| Query parameter | `?token=<token>` |
| Cookie | `aoe_token=<token>` (set automatically by the dashboard) |

The private local Unix socket verifies its owner instead. A native client using
that socket does not need the TCP passphrase or a loopback login, including when
the dashboard runs behind a proxy.

Local native transport trusts processes running as the same OS user. Kernel peer
credentials establish UID ownership, not the identity of a particular daemon
instance or executable. Namespace, tmux locator, and protocol checks reject
accidental runtime mismatches; they do not authenticate a malicious same-UID peer.

Native clients require HTTPS for credentials outside loopback and disable
redirects. Local native connections bypass environment proxies. Their error
diagnostics omit login and elevation response bodies, which can reflect secrets.
Native HTTP operation deadlines cover connection, headers, and the complete body
stream with one absolute budget, including explicit longer operation timeouts.

Read-only mode (`aoe serve --read-only`) blocks write endpoints
with `403 read_only`. Read endpoints work normally. `POST /api/push/unsubscribe` also stays
allowed, so that a device can end its own notifications.

## Push subscriptions

`POST /api/push/subscribe` answers `410 Gone` for an address that its push service no longer takes, as
long as the keys are the same. Sending the saved body again does not help: drop the subscription on the device,
make a new one with fresh keys and send that. `GET /api/push/status` takes the address to ask about in
the `X-Aoe-Push-Endpoint` header. For the owner, `subscription.p256dh` is the public key that aoe
encrypts with; otherwise it is `null`. If it is not the device's own key, send the subscription
again. `POST /api/push/unsubscribe` takes `endpoint` and optionally the subscription's `keys`. With them a
device can end its notifications also after its login or access token changed.

## Device sign-in

A new device signs in with a one-time code that a signed-in browser or the TUI shows; see
[Adding a device](guides/web-dashboard.md#authentication). It calls these two routes without any
credentials. `device_binding_secret` is 32 random bytes in base64url that the device makes and keeps:
the code, and then the login, work only with it.

| Endpoint | Description |
| --- | --- |
| `POST /api/login/device/claim` | Body `{"code", "device_binding_secret"}`. Ties the code to this device: `{"number"}`, which the person compares on both devices. The same device may claim again until Allow and gets the same number; no other device can. |
| `POST /api/login/device/collect` | Body `{"code", "device_binding_secret", "finish"?}`. `202` `{"ok": false}` while the code waits for Allow, then `200` `{"ok": true}`. Only `"finish": true` signs the device in and sets the login cookie; without it the answer just says whether it may. |

Each step has its own time limit:

| Step | Limit |
| --- | --- |
| Claim | 2 minutes after the code was made |
| Allow | 2 minutes after the first claim |
| Collect | What is left of those 2 minutes after Allow, at least 30 seconds |
| Collect again, when the answer was lost | 30 seconds after the sign-in, for the same login |

Errors: `404` `device_code_ended`, as `AoE-Error-Code` too, for a code that is wrong, used by another
device, closed or past its limit; `400` `bad_request`; and `429` `rate_limited` with `Retry-After` after 5
wrong codes from one address. The Unix socket answers `409` `conflict`, and CityHall mode `403` `cityhall_mode`.

## MCP server

Set `[mcp] enabled = true` in global `config.toml`, then restart the
Daemon to enable Streamable HTTP at `/mcp`. The route is absent by default.
It shares the existing API router and does not expose TCP or web assets when
running core-only. With token authentication, `/mcp` requires a valid token,
sent as an `Authorization: Bearer` header (the form `aoe mcp config`
generates), an `aoe_token` cookie, or a `?token=` query parameter, and returns
`401` when it is missing or invalid. With passphrase authentication, a request
needs a valid `aoe_session` login cookie, accepts no daemon bearer token, and
gets `401 login_required` without one. The login wall covers loopback callers as
well as remote ones. A token-authenticated daemon that also has a passphrase,
such as `--remote`, still requires that login session on `/mcp`, so a bearer
token alone is not enough. The one exception is a session's scoped credential,
below. A daemon running `--auth none` needs no credential.
The private `daemon/api.sock` accepts the authenticated same-UID owner peer
without a token. To connect an agent, see
[Controlling AoE over MCP](guides/mcp-control.md).

| Tool | Arguments | Returns |
| --- | --- | --- |
| `list_sessions` | `state` (`live`, default, or `all`), `group` (exact path and descendants), `children_of` (direct parent id) | The `{sessions, workspace_ordering}` envelope from the published canonical snapshot. A scoped session credential sees `access_request` and `mcp_links` only on its own row. |
| `whoami` | none | `{session, mcp_access}`: the calling session (same row shape as `GET /api/sessions`) and the `mcp.access` level its tools reach (`full` for a plain session credential), when the request carries its own session credential; both `null` otherwise. |
| `create_session` | `path`, `tool`, and optionally `title`, `view` (`terminal` or `structured`; omitted opens the Agent's configured default view, terminal for an Agent that cannot run structured view), `agent_name`, `agent_model`, `agent_effort`, `group`, `worktree_enabled`, `worktree_branch`, `create_new_branch`, `base_branch`, `sandbox`, `sandbox_image`, `yolo_mode`, `profile`, `prompt`, `parent_session_id`, `mcp_access`, `idempotency_key` | `{session, fresh, prompt_sent, prompt_delivery, prompt_error?, prompt_error_code?}`. `fresh` is false when `idempotency_key` matched an earlier create, whose session it returns. `prompt_delivery` is one of: `none` (no `prompt`); `pending_initial_turn` (a structured session kept it for delivery, stored as the create's first turn or queued for its worker); `sent` (submitted to a structured session, or typed into a terminal session once its agent's status rules show an empty or live input box); `blocked_waiting` (the terminal agent is waiting on a dialog, such as Claude's folder-trust question, so nothing was typed: a person answers it in the terminal, then `send` the prompt); `not_ready` (the terminal agent did not reach its input prompt within 30 s, its input box held a person's unsent text, or the input-line check could not read the box, so nothing was typed; an agent without a status manifest has no input-prompt rule to read, so it gets `not_ready` at once. `send` can deliver the prompt, but it has no dialog check for such an agent either, so check the pane first (`read_output`)); `ignored` (the session was ignored, because another session manages it, before the prompt could be typed, so nothing was typed: take ownership back, then `send` the prompt); `not_running` (the terminal session did not start); `replayed` (a retry of an earlier create with the same key; the prompt is not delivered again, and the first create's outcome is not reported, so read it with `read_output`); `failed` (submitting or typing it failed). `prompt_error` explains `failed`, `blocked_waiting`, `not_ready` and `ignored`. `prompt_error_code` is `input_line_busy` when the input box held a person's draft, `input_line_unreadable` when the agent has an input-line rule but the box could not be read, `agent_blocked` when a plugin agent integration's declared blocked marker matched the screen, or, with `failed`, the code of a Claude Code first-run question that came up after the check (`agent_folder_not_trusted`, `agent_folder_trust_refused` or `agent_bypass_not_accepted`); it is absent otherwise. Both input-line codes mean nothing was typed. Delivery is `not_ready` if the readiness check refused the prompt, or `failed` if the final send refused it. Once the box is readable and the draft is clear, `send` the prompt to the returned session. Repeating the create with the same key only returns `replayed`. A `prompt` that strips to nothing is refused with `invalid_request`. An omitted `parent_session_id` defaults to the calling session when it is in the profile being created in, otherwise the new session is top-level; `group` defaults to the parent's group. `sandbox_image` runs the session in a sandbox, so it is refused with `invalid_request` beside `sandbox: false`. `mcp_access` (`tree`, `profile` or `full`) sets the new session's own level; a session credential cannot exceed its own, and a login session needs a recent passphrase to set one (`elevation_required`). |
| `send` | `session_id`, `message` | Reaches the Sessions the caller's `mcp.access` level names (see the session credential below); any caller without a session credential reaches any Session. Returns `{disposition, reason?, queued_id?, seq?}`. A structured session reports `sent`, `steered` or `queued` and the prompt's event `seq`; a terminal session reports `sent` with no seq. A message that strips to nothing is refused with `invalid_request` in either view. A terminal session is refused with `waiting`, and nothing is typed, when its agent's status rules detect a dialog or question waiting on a person (such as Claude's folder-trust question), when the pane check fails to run, or when an agent with a status manifest but no input-line rule has an unreadable pane. For an agent with an input-line rule, `send` returns `input_line_unreadable` if the readiness check cannot read the box or a failed input capture during the final send is not followed by a readable empty box within the wait. A draft seen during that wait takes precedence and returns `input_line_busy`. In either case nothing was typed; retry once the box is readable and empty. The readiness check returns `input_line_busy`, without waiting, when Claude Code's or Antigravity CLI's input box holds text a person typed and has not sent. A detectorless OMP session reports `Waiting` readiness on an undecided screen and `NotYet` on a busy one. A plugin agent integration can also declare blocked markers, plain captions of the dialogs it draws: a match refuses the message with `agent_blocked` and nothing is typed, whether or not the agent has a status manifest. One of Claude Code's first-run questions that no status rule detects is refused with `agent_folder_not_trusted`, `agent_folder_trust_refused` or `agent_bypass_not_accepted`. Beyond those two checks, this one is only as good as the rules: a dialog they don't recognise is typed into, except an OMP session with no plugin, or a plugin below 0.9.1, which reports `Waiting` readiness on an undecided screen and refuses explicit `send`; an agent with no status manifest has no input-prompt rule to read, so check the pane first (`read_output`). `send` is therefore not a way to keep an agent's questions or approvals for a person. HTTP `POST /send` checks Claude Code's first-run questions, declared markers and the input box, but does not apply the general MCP dialog check. A stopped terminal session is refused with `not_running`; `send` doesn't start it. A structured prompt that was recorded before its agent stopped is refused with `send_failed`: it is in the transcript, but its delivery is not confirmed. Its `PromptHandoffFailed` event in `read_output` with `raw`, when there is one, says whether the agent refused it or may have acted on it; read that before resending it. A structured prompt held for the sandbox login, or because the session's `before_start` hook failed, stays in the queue and is refused with `send_failed` naming its `queued_id`; it goes out after the login, so don't resend it. |
| `set_mcp_access` | `session_id`, `mcp_access` (`tree`, `profile`, `full` or `inherit`) | `{session_id, mcp_access}`. Sets the session's own `mcp.access` level. Any caller without a scoped session credential may set any value, but a login session on a login-gated server needs a recent passphrase first (`elevation_required`); a scoped session credential may set only a session its own level reaches without counting links, and only to a level its own covers (`inherit` is refused for it, since it could resolve to a wider one). |
| `request_access` | `mcp_access` (`tree`, `profile` or `full`), `reason` | `{status, mcp_access?}`. Asks the user to widen the calling session's own `mcp.access` level and waits for the answer, which the user gives in the session's transcript, where the call shows as a permission prompt (in the dashboard's structured view; a terminal-view session has no answer control yet, see #6770). `status` is `accepted` (with the granted `mcp_access`, which may be below the one asked), `denied`, `cancelled` (a newer request replaced it) or `timed_out` (no answer in 10 minutes; the request is withdrawn). Nothing changes until the user accepts. One request is pending per session and a new one replaces it. `already_covered` when the level already reaches that far, `out_of_scope` for a sandboxed caller. In memory only: a Daemon restart drops it. |
| `request_link` | `session_id`, `reason` | `{status}`. Asks the user to link the calling session to another session of its profile, so each reaches the other at `tree` without a shared parent, and waits for the answer (`accepted`, `denied`, `unavailable`, `cancelled` or `timed_out`, as for `request_access`). `not_found` for a session that is missing, trashed, archived or in another profile; `out_of_scope` when the caller is sandboxed, and `not_found` for a sandboxed peer. The link is stored on both sessions (`mcp_links`), does not give approval authority, the right to parent or to set the other's `mcp.access`, and the user can remove it from the reach dialog. |
| `request_adopt` | `session_id`, `reason` | `{status}`. Asks the user to let the calling session adopt another session of its profile, for one outside its reach, and waits for the answer (`accepted`, `denied`, `unavailable` when it can no longer be adopted, `cancelled` or `timed_out`). Checked when asked (`not_found`, `already_managed`, `invalid_request`, `out_of_scope`) and again when the user accepts (`409 adopt_unavailable`); only an accepted request changes the session's manager. A session the caller already manages is answered `accepted` at once, without a prompt. |
| `find_session` | `keywords` (an array of 1 to 8 strings, such as `["staging", "restage"]`), `reason` | `{status, sessions?}`. Asks the user to let the calling session search for a session outside its reach by title, and waits for the answer. A session matches when its title holds any keyword (each at most 50 characters; the one to eight count distinct, non-blank keywords after trimming and lowercasing), in any case, and the sessions holding the most come first, so one call can carry every spelling. Accepting returns `sessions`, up to ten live sessions of the caller's profile as `{id, title}`, possibly none (a match already in the caller's reach counts toward the ten); `denied`, `cancelled` and `timed_out` return none. It reveals ids and titles only and grants no reach: `request_link` or `request_adopt` follows. `validation_failed` for no keywords, more than eight or a long one, `out_of_scope` for a sandboxed caller. |
| `send_to_parent` | `message` | What `send` returns plus `parent_session_id`, for a prompt sent to the calling session's parent. Listed in `tools/list` only when the caller has a parent in its own profile that is neither archived nor trashed; otherwise refused with `no_parent`. |
| `suggest_session` | `title`, `prompt`, and optionally `reason`, `project`, `id` | `{id}`. Adds a suggestion under Suggested sessions (the built-in Agent provider, [guide](guides/suggested-sessions.md#without-a-plugin)); the same `id` replaces it. The item's source reads as the calling session's title. |
| `read_output` | `session_id`, `since` and `raw` (structured), `lines` (terminal, 1 to 2000, default 200) | A structured session's transcript after `since` as text, or its raw events, with `next_since` and `has_more`; a terminal session's pane capture. A text page holds whole events up to 48 KB, so following `next_since` reads every event once; one event that alone renders past 48 KB comes back whole as the only event on its page. |
| `wait_for` | `session_id`, and optionally `states` (HTTP status spellings; default `Idle`, `Waiting`, `Stopped`, `Error`), `timeout_s` (default 60, at most 300), `after_seq` (structured) | `{status, timed_out, messages?, next_since?, has_more?, pending_approvals}`. Returns as soon as the status is in `states`, including when it already is; on timeout, `timed_out` is true and `status` is the current one. With `after_seq` (the `seq` from `send`), `Idle` counts only once that turn has ended, and `messages` is the transcript after it, paged like `read_output`; a terminal session ignores it. A session being deleted is refused with `not_found`, and a daemon shutting down with `busy`. |
| `list_approvals` | `session_id` | `{approvals}`: a structured session's pending approvals, each `{nonce, tool_name, summary, destructive, choice, options}`. Empty for a terminal session, or while the agent is not running. |
| `approve` | `session_id`, `nonce`, `decision` (`allow`, `always`, `deny`, or `option` with `option_id`) | `{approved: true}`. An approval whose `choice` is true takes only `option`. An unknown or already settled nonce is refused with `not_found`, a terminal session with `invalid_request`, and a session whose agent is not running with `not_running`. As with the HTTP route, `approved` means the answer reached the agent: a decision the agent offered no option for (such as `deny` with no reject option) cancels the request instead, which `read_output` shows. |

A session can authenticate to `/mcp` as itself: a bearer equal to
`hex(HMAC-SHA256(secret, session_id))` sent with an `X-AoE-Session` header naming
that `session_id`. The secret is generated once per app directory and never
rotates. The pair is accepted only on `/mcp`, and only while the session exists
and is neither archived nor trashed; any other case reports the same `401` as a
missing token. It never bypasses the passphrase wall for a remote caller. The
daemon-wide bearer keeps working unchanged. A session credential has the same
authority as the daemon-wide bearer on `/mcp`: `list_sessions` is not scoped to the
caller, so one session can list every session.

With `[mcp] enabled`, every Session AoE launches under an agent that takes a
credential by reference in MCP entries (Claude Code, `claude` and `claude-code`,
and OMP, `omp`) gets an `aoe` entry pointing at `/mcp`, unless a server already
holds that key. It carries a second credential, derived from the same secret but
distinct from the one above:
`hex(HMAC-SHA256(secret, "aoe-scoped-mcp-v1" ‖ len(session_id) ‖ session_id))`,
sent with `X-AoE-Session`, by reference (`Authorization: Bearer ${AOE_PLUGIN_MCP_CRED_<id>}`
for Claude Code, the bare `AOE_PLUGIN_MCP_CRED_AUTH_<id>` for OMP), so the value lives in
the agent's environment and not on its command line. Like the one above it works
only while the session is neither archived nor trashed.
Unlike it, this one passes the passphrase login, from any source, on exactly
`/mcp`, so a Session works under `--auth=passphrase` and `--behind-proxy`. Anyone
holding the value can use it that way, including through a tunnel, which is why
the tools confine it to what its Session's `mcp.access` level reaches:

- The level is the first of the Session's own setting, its project's, its profile's and
  the global `[mcp] access` that is not `inherit`, read on every request, so an edit
  applies at once. The global default is `tree`, a sandboxed Session never exceeds
  `tree`, and a repo's own config cannot set it. Writing it from the dashboard needs a
  recent passphrase.
- It lists `whoami`, `list_sessions`, `create_session`, `send`,
  `set_mcp_access`, `request_access`, `request_link`, `request_adopt`, `find_session`, `send_to_parent`, `read_output`,
  `wait_for`, `list_approvals` and `approve`.
  `suggest_session` is refused with `out_of_scope`.
- `set_mcp_access` takes the same Sessions as `send`, and only a level the caller's own
  covers (`tree`, `profile` or `full`, never `inherit`), so a Session can lower or hand
  on its level but never raise one above its own.
- At `tree`, `send`, `read_output` and `wait_for` take the caller, a Session it started
  (directly or through others) or a sibling, meaning a live Session in its profile with
  the same parent; a sandboxed Session gets no siblings. At `profile` they take any live
  Session in the caller's profile, and at `full` any Session. Any other id, whether or
  not it exists, is `out_of_scope`.
- `list_approvals` and `approve` take only Sessions the caller started at `tree`, any
  live Session in its profile at `profile` and any Session at `full`. A Session never
  lists or answers its own approvals, at any level and with any credential, and a scoped
  credential never those of a Session it descends from. That stops direct self-approval and
  a child answering for its parent. It is not a boundary at `profile` or `full`: any other
  Session in reach, such as a peer the caller prompts or a Session it creates under a peer,
  can answer. `wait_for` returns `pending_approvals` to a scoped credential
  only for a Session it may administer, and to no credential for the caller's own.
- `request_adopt` is the only way a session takes another as a child. It asks the user first, and any live session of the caller's profile that has no manager and is not an ancestor of the caller can be asked for, whether or not the caller's level reaches it; a sandboxed caller can ask only for sandboxed sessions.
- `send_to_parent` puts a prompt into the caller's parent, so a leaked scoped credential
  can prompt that parent at every level.
- `list_sessions` lists the Sessions the caller reaches: at `tree` itself, its descendants and
  its siblings, at `profile` the live Sessions of its profile, at `full` every Session. A
  `children_of` filter may name any Session in reach or the caller's own parent (which lists
  its siblings); any other value is `out_of_scope`.
- `create_session` makes the caller the parent unless `parent_session_id` names a Session
  inside the level's reach (the caller's tree at `tree`, any live Session in its profile at
  `profile`, any Session at `full`, and in every case a Session of the profile the new one
  is created in); anything
  else is `out_of_scope`. `group` places the new Session and defaults to its parent's
  group. `mcp_access` (`tree`, `profile` or `full`) sets the new Session's own level; it
  defaults to the caller's effective level, is written to the new Session explicitly, and
  is refused with `out_of_scope` above the caller's level. Because the level is stored on
  the new Session, lowering a project, profile or global `mcp.access` later does not lower
  it: revoke a Session's reach with `set_mcp_access` or its session menu. A sandboxed caller cannot
  create sessions at all (`out_of_scope`), since the new session could run outside the
  sandbox.
- A prompt runs code in the Session that gets it, and most Sessions run in yolo mode, so a
  leaked scoped credential is as strong as every Session its level reaches: the Session
  and its descendants and siblings at `tree`, everything in its profile at `profile` and
  everything at `full`. `full` also skips the passphrase login, like the rest of this
  credential.

It reaches `/mcp` only: the REST API, the plugin endpoints, and a trashed or
archived session's `/mcp` all answer `401`. A sandboxed session gets the `aoe` entry
only over the sandbox HTTP address (a wildcard bind, `host.containers.internal` in the
allowed hosts and plaintext remote access enabled), even where the plugin socket is
reachable, because that forwarder serves plugin endpoints only.

Every tool declares an `outputSchema` and returns `structuredContent`. A refusal is a
tool error (`isError`) whose `structuredContent` carries a `code`, such as
`read_only`, `not_found`, `not_running`, `busy` (retryable), `invalid_request`,
`waiting` (a terminal pane shows a dialog, or a plugin-owned Session's visible rows could not be read), `input_line_busy` (a terminal agent's input box holds a person's unsent text), `input_line_unreadable` (the rule-backed input box could not be read), `agent_blocked` (the agent's plugin declaration matched a dialog of its own on the screen), `send_failed`, `internal`, `no_parent`, `parent_not_found`, `parent_sandboxed`, `sandbox_required`, `sandbox_config_unreadable` (the global `config.toml` cannot be read, so a host session's agent isn't started for a message), `out_of_scope` (a scoped credential reached beyond its access level) or
`hooks_need_trust`, and a `message`.
An omitted `sandbox` follows the project's own setting, then
`sandbox.enabled_by_default`, when a container runtime is available. While
[`sandbox.required`](guides/sandbox.md#requiring-a-sandbox) is on, an omitted
`sandbox` is `true`, and `false` is refused with `sandbox_required`.
`create_session` takes no hook-trust, callback, command-override, environment or
fork fields, so repository hooks that need approval are refused with
`hooks_need_trust` until someone trusts them in the dashboard.
Listing does not persist workspace ordering or rebuild rows from mutable state.
Read-only mode permits `list_sessions`, `whoami`, `read_output`, `wait_for` and
`list_approvals`, and refuses `create_session`, `send`, `set_mcp_access`, `request_access`, `request_link`, `request_adopt`, `find_session`, `send_to_parent`, `suggest_session` and `approve`
with `read_only`. CityHall rejects `POST /mcp` with `403`,
as it does other non-allowlisted POST routes, including over the owner socket.
MCP POST requests remain tracked runtime work: shutdown interrupts them, and a
long-running request can delay draining. No request is replayed automatically.

## MCP server toggles

AoE-owned MCP servers (the built-in `aoe` server, plugin-served servers and the
servers of the global and profile `mcp.json`) can be switched on and off per
layer; agent-native and project-local `.mcp.json` servers cannot. The decision comes from the first layer that has one:
session, project, profile, global, then on. Servers keyed `plugin:<plugin id>/<server name>`
are plugin-served; every other key is a server name.

| Endpoint | What it does |
| --- | --- |
| `GET /api/mcp/toggles?agent=&profile=&project=&session=` | `{"rows", "plugins", "layers_unreadable"}` for the scope the query names (a `session` takes its profile and project from the session, and its agent too unless `agent` names another). Each row carries `key`, `enabled`, the `decided_by` layer, `unknown` for a stored key that matches no server, and optional `stored` and `inherited` decisions. `layers_unreadable` is true when a layer could not be read; every decision that does not come from the session layer is then off. |
| `PUT /api/mcp/toggles/{layer}` | `layer` is `global`, `profile`, `project` or `session`. Body `{"key", "enabled", "profile"?, "project"?, "session"?}`; `enabled` is required and `null` resets the key to inherit. `profile`, `project` and `session` name the scope the layer needs and are refused with `invalid_body` when missing. Answers `204`; an invalid key is `invalid_mcp_toggle_key`. |

`PATCH /api/projects/{name}?scope=global` (or `?scope=profile&profile=<name>`; the
scope is required) takes `overrides.mcp_toggles` as a map of key to a boolean or
`null`, which writes the project layer the same way.

## Speech input

The Daemon turns a recording into text through one Speech server: the user's own, OpenAI, ElevenLabs
or xAI.
Address, model and sign-in are stored in `speech.json` in the app directory, My words in
`speech-words.json` and correction suggestions in `speech-fixes.json`, all readable by the owner only. Any Client can use these endpoints; nothing in them is particular to the dashboard. No
response carries the sign-in. All of it answers `403` in CityHall mode.

| Endpoint | What it does |
| --- | --- |
| `GET /api/speech` | `{"connection", "local_server", "cloud_providers", "suggestions"}`. `connection` is `null` or `{"provider", "address", "model", "signed_in", "live_drafts"}`; with `live_drafts` a Client may send the words still being said about every second, and without it only at pauses, since a cloud provider bills each second it hears. `local_server` is an address on the Daemon's computer where a server answered, looked for only while nothing is set up and never on a read-only Daemon. `cloud_providers` lists `{"id", "name", "keys_at", "note"?}`; `id` is the `provider` to connect with, and `note` says what it costs beyond the others. `suggestions` is `{"on", "waiting", "phrases"}` with the user's own server and `null` otherwise, on a read-only Daemon or when `speech-fixes.json` cannot be read: whether a Client should notice fixes, how many suggestions wait, and the known words of more than one word. |
| `GET /api/speech/models` | `{"models": [...]}`, as the Speech server lists them. |
| `PUT /api/speech` | Body `{"provider": "own" \| "openai" \| "elevenlabs" \| "xai", "address"?, "model"?, "sign_in"?}`. `sign_in` is `{"kind": "none"}`, `{"kind": "key", "key"}`, `{"kind": "basic", "user", "password"}` or `{"kind": "header", "name", "value"}`; without it the saved one is kept while provider and address stay the same. An address needs no scheme, port or `/v1`. The connection is tested and saved only when it works: `{"connection", "seconds"}`. Needs an elevated session and a read-write Daemon. |
| `DELETE /api/speech` | Forgets the connection and its sign-in (`204`). Same requirements as `PUT`. |
| `GET /api/speech/words` | My words, newest first: `{"words": [{"word", "heard"}], "hinted"}`. `heard` lists what is always replaced by `word`. They apply only to the user's own server: the `hinted` words used last, up to 50 of them and 400 characters, go along as hints, and the replacements run on every answer, in any case and as whole words; Korean letters may follow, and in Chinese, Japanese, Thai and other scripts without spaces between words they run anywhere. A list that cannot be read is skipped, and the text comes back as heard. A cloud provider gets none of it; a plugin page the user dictates into gets the text with the replacements. Refused on a read-only Daemon. |
| `PUT /api/speech/words` | Body `{"word", "heard"?, "replaces"?, "was"?}` adds a word, or edits the one named by `replaces`. `heard` is the whole list of texts to replace: without it, as with `[]`, none are kept. `was` is the `heard` an edit began with: then only the difference is saved, and what another Client changed since is kept. Answers like `GET`, with `"saved": {"id", "new"}` when it changed something: `id` undoes this save with `DELETE`, and `new` tells that it made the word. `400` with a `message` when the word is already in the list, another word already replaces it or the same text, it would replace another word in the list, the word named by `replaces` is gone, or a limit is passed: 1,000 words, 20 texts per word, 50 characters each. Needs a read-write Daemon. |
| `DELETE /api/speech/words` | Body `{"word"}` deletes a word. `{"undo": ["id"]}` takes back saves by the `id` they answered with, and keeps what every other save made. A save is taken back once: an `id` that is not known, or no longer, changes nothing, and a word that was deleted and made again is another word. The word goes along with its last text, unless a save that is left made it, renamed it or kept it without any. The last 20 saves of a word can be undone. Answers like `GET`. An undo can be refused like a `PUT`. Same requirement as `PUT`. |
| `GET /api/speech/suggestions` | Words the user fixed after dictating, in at least two messages: `{"on", "waiting": [{"heard", "wanted", "times"}], "dismissed": [{"heard", "wanted"}]}`, most often first. What My words already replaces is left out. Nothing is added by itself; a Client adds one with `PUT /api/speech/words`. Refused on a read-only Daemon. |
| `POST /api/speech/suggestions` | Body `{"fixes": [{"heard", "wanted"}]}`: the fixes in one sent message, up to 20 (`204`). Each counts once. Ignored with a cloud provider, or while switched off. For each fix the Daemon keeps the two texts, a count and a date, never the message. A fix made once is forgotten after 30 days, a suggestion 90 days after its last fix; at most 200 made once are kept, and the oldest goes first; at most 50 wait, and the one fixed least goes first. Needs a read-write Daemon. |
| `PATCH /api/speech/suggestions` | Body `{"on": bool}`, `{"dismiss": {"heard", "wanted"}}` or `{"bring_back": {"heard", "wanted"}}`. Answers like `GET`. `on` is `speech.suggest_words` in `config.toml`. Switching it off also forgets the fixes made once. A dismissed one stays away until it is brought back; only the 100 dismissed last are kept. Same requirement as `POST`. |
| `POST /api/speech/transcriptions` | The body is a WAV file of at most 10 MB. `AoE-Speech-Hints` may carry words to expect, one per line, percent-encoded; the Daemon puts My words before them and common developer words such as worktree and rebase after them. `AoE-Speech-Provider` may name the `provider` the recording began with; once another one is connected, the request is refused with `speech_changed` and no sound leaves the Daemon. Answers `{"text"}`. Nothing of the recording, the hints or the text is stored or logged, apart from when one of My words was last used. What a Client sends to `/api/speech/suggestions` is kept as described there. Refused on a read-only Daemon. |

ElevenLabs bills a request with hints higher, by about a quarter
([price list](https://elevenlabs.io/pricing/api), "Keyterm prompting").

Over plain `http` the Daemon connects only to this computer, a private network or a tailnet.

Speech failures carry an `AoE-Error-Code`: `speech_not_configured`, `speech_address_refused`,
`speech_sign_in_refused` (also when the server wants a sign-in and none was given),
`speech_unreachable`, `speech_failed`, `speech_changed` (the connection was changed or forgotten
while a new one was tested, or changed during a recording) or `speech_busy` (too many recordings
are waiting). Three failures are named only in the body: `not_wav` (`415`),
`speech_word_refused` (`400`) and `speech_store_failed` (`500`; for My words and suggestions the message names the file).

## Voice

The Daemon stores one GPT-Live connection for realtime voice sessions. The feature is off by
default: turn on `voice.enabled` in the config (see [Configuration](guides/configuration.md#voice)).
The provider, model, voice and API key are stored in `voice.json` in the app directory, readable
by the owner only. No response carries the sign-in and no log line carries the key. Calls are
not available yet: the SDP exchange and the call WebSocket are stubs.

All routes refuse a read-only Daemon (`read_only`) and CityHall mode (`cityhall_mode`).
While voice is off, the routes answer `voice_disabled` (`400`), except `DELETE /api/voice`
and `POST /api/voice/sessions/{id}/end`, which still work so saved credentials can be removed
and an active session can be ended.

| Endpoint | What it does |
| --- | --- |
| `GET /api/voice` | `{"configured", "connection"}`. `connection` is `null` or `{"provider", "model", "voice", "signed_in"}`. |
| `PUT /api/voice` | Body `{"provider": "gptlive", "model"?, "voice"?, "backend"?, "sign_in"?: {"kind": "key", "key"}}`. Without `sign_in`, the saved one is kept while the provider stays `gptlive`. The model is fixed to `gpt-live-1.2` for now; any other value is refused. Default voice: `marin`. The Daemon checks the key and model with OpenAI before saving: `{"connection", "seconds"}`. Needs an elevated session and voice on. |
| `DELETE /api/voice` | Forgets the connection and ends every active voice session (`204`). Needs an elevated session; works while voice is off. |
| `POST /api/voice/sessions` | Starts the single voice session for the served profile: `{"session_id", "state"}`. Needs an elevated session. A second start answers `voice_busy` (`429`). The session ends after 5 minutes without activity, when its WebSocket closes, when voice is turned off, or when the connection is forgotten. |
| `GET /api/voice/sessions` | The served profile's session: `{"session_id", "state"}`, or `{"session_id": null, "state": "idle"}`. |
| `POST /api/voice/sessions/{id}/sdp` | Stub. Always refuses with `voice_failed` (`502`): voice calls are not available yet. An unknown or stale id answers `404` `voice_session_not_found`. Needs an elevated session. |
| `POST /api/voice/sessions/{id}/end` | Ends the session (`204`). An unknown or stale id answers `404` `voice_session_not_found`. Needs no elevation; works while voice is off. |
| `GET /api/voice/sessions/{id}/ws` | Call WebSocket with the `aoe-auth` subprotocol. Refused unless the id is active and voice is on. Only one client can attach at a time; a second attachment answers `voice_busy` (`429`). In this slice it holds the socket and ends the session when it closes or ends; audio relay arrives later. An unknown or stale id answers `404` `voice_session_not_found`. |

Voice failures carry an `AoE-Error-Code`: `voice_disabled` (`400`), `voice_not_configured` (`400`),
`voice_session_not_found` (`404`), `voice_changed` (`409`, the connection changed while a new one
was tested, or voice settings changed while a call was starting), `voice_busy` (`429`), and
`voice_sign_in_refused`, `voice_unreachable`,
`voice_failed` and `voice_sdp_exchange_failed` (`502`). The later tool features add
`voice_tool_denied`, `voice_tool_confirmation_required` (`400`), `voice_tool_timeout` (`504`)
and `voice_tool_rate_limited` (`429`).

## MCP server login

These endpoints log the Daemon in to an http MCP server that asks for OAuth. An `sse` server, a stdio
server and a server with a static `Authorization` header have no login and are refused
with `mcp_server_unsupported`.
A login belongs to one server definition: its provenance, name and URL, and for a
server from a project's `.mcp.json` also that project's root, so each project has
its own login. The Daemon
registers a client at the server, runs the authorization code flow with PKCE, stores
the tokens in `mcp_auth.json` in the app directory and refreshes them. No response
carries a token, an authorization code, a PKCE verifier or a client secret.

| Endpoint | What it does |
| --- | --- |
| `POST /api/mcp/auth/start` | Body `{"server", "profile"?, "project"?, "agent"?, "provenance"?, "redirect_mode"?}`; `"redirect_mode": "paste"` makes the login a paste login whatever Daemon URL the Daemon knows. Resolves `server` in the effective MCP set of `agent` (a server switched off by a toggle included) (default: the profile's default tool) for `profile` (default: the Daemon's) and the registered `project` path (without it, no project's servers are considered), and starts a login: `{"attempt_id", "authorization_url", "redirect_mode"}`. Open `authorization_url` in a browser. At most 5 starts per minute per Daemon. If the selected plugin or native store changes during lookup, the Daemon can return `409 mcp_login_selection_changed` without starting a login. Retry the sign-in. |
| `POST /api/mcp/auth/complete` | Body `{"attempt_id", "redirect_url"}`: the address the browser was sent to after the login. Exchanges the code, calls the server once with the new token and stores the login unless the server rejects it: `{"id", "server", "provenance", "verified"}`. `verified` is false when the server could not be reached; the login is stored anyway. The exchange finishes and its outcome is recorded even when the request is dropped. Tokens of a login the server rejects, and those of an earlier login it replaces, are revoked in the background when the server offers revocation. An answer whose `iss` names another authorization server is refused. |
| `GET /api/mcp/auth/callback?code=&state=` | The browser's landing page in `daemon` mode. Needs no Daemon credentials in any auth mode: the authorization server's redirect carries none, and the single-use `state` of a pending `daemon`-mode attempt is the credential. Completes the login whose `state` matches, then answers `200` with a fixed HTML page that repeats nothing from the request. After a stored login the page is a zero-delay `<meta http-equiv="refresh">` to the dashboard's relative `/settings/mcp` (a page navigation, not an HTTP redirect; the dashboard's `SameSite=Strict` cookies may still be withheld on that hop, so the dashboard signs the tab in itself, and under `--auth=passphrase` the daemon sends such a hard page load through `/login`) plus a link; a failure answers a short plain page with the matching status. All carry `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY` and a Content-Security-Policy that allows no scripts or framing. A request that lacks `state` or `code`, or whose `state` belongs to no attempt of the last 10 minutes, counts as a failed authentication for the client's address and leads to the usual lockout. A valid `state` with `error=` and no `code` (the user refused) ends the attempt and is not counted; a reload after the attempt finished shows its outcome again and is not counted either, and a reload while the code exchange still runs answers `202` with a page that reloads itself every 2 seconds. |
| `GET /api/mcp/auth/attempts/{attempt_id}` | The state of a login attempt this Client started: `{"status": "pending" \| "logged_in" \| "failed" \| "expired" \| "cancelled", "verified"?, "error"?}`. `verified` comes with `logged_in`; `error` is the `AoE-Error-Code` of a failed or expired attempt. A Client in `daemon` mode polls this until the browser has come back. Unknown or long-finished attempts are `404` `mcp_login_not_found`. |
| `DELETE /api/mcp/auth/attempts/{attempt_id}` | Withdraws a pending attempt (`204`): a browser that comes back for it later stores nothing. A Client calls it when the user cancels. Unknown or finished attempts are `404` `mcp_login_not_found`. Needs a read-write Daemon and, like start, an elevated session when login is enabled; the dashboard ignores a refusal, so an attempt it could not withdraw expires after 10 minutes. |
| `GET /api/mcp/auth?project=&profile=&check_usage=` | `{"logins": [{"id", "server", "provenance", "project", "resource_origin", "needs_login", "expires_at", "unused_reason"?}]}`. `project` is a short hash of the project root for a project's server, else `null`; `resource_origin` is the server's scheme, host and port; `expires_at` is Unix seconds or `null`. `unused_reason` is present only when `check_usage=true` (default `false`) and the login's own source definition no longer uses OAuth (`"authorization_header"`, `"unsupported_transport"`, `"invalid_url"`, `"url_changed"`, `"server_removed"` or `"project_config_untrusted"`), and is omitted when `check_usage` is omitted or `false`, when it still matches, when checking usage times out, when the config cannot be read, or when a project-local root is not registered. It reflects current config eligibility rather than whether an already-running session still uses the login, and global or profile logins are checked against their own file without contextual shadowing from other layers. With `project` (a registered project path of `profile`, default the Daemon's) only that project's logins are listed, so a Client never computes the hash itself; an unregistered path is `404` `project_not_found`. |
| `DELETE /api/mcp/auth/{id}` | Logs out: revokes the tokens when the server offers revocation and removes the login. `{"revocation_failed"}`; the login is removed either way. When removing it fails, the call fails and the login stays, marked `needs_login` (in memory if that cannot be stored either), so the proxy no longer uses its tokens. |

Each row of `GET /api/mcp/servers` whose server can log in carries `loginId`: the
`id` its login has or would have in `GET /api/mcp/auth`. The id covers the
provenance, name and canonical URL, so a login made for an earlier URL of that
server does not match the row. `GET /api/mcp/servers?profile=<name>` resolves the set of
that profile instead of the Daemon's, so a Client showing another profile lists the
servers its login start resolves. `nativePluginFailed` is the display name of the plugin
that reads the agent's own servers when it failed, so those are missing from the list,
else `null`.

Rows of both `effective` and `disabled` servers that can log in (aoe-owned http
servers without a static `Authorization` header) also say what a Client should offer:
`loginAction` is `log_in`, `log_in_again`, `check_login` or `none`, and Clients render it
instead of deciding themselves. A stored login always gives `log_in_again`, without any
probe. Otherwise the list only reports what an earlier check found: it never sends a probe
and never waits for one. A server nobody has checked yet is `unknown` with
`loginSupportReason` `not_checked` and `loginAction` `check_login`. A check is one
unauthenticated `POST` to the configured URL that sends no token or credential and follows
no redirect, run on request by `refresh=true` or by a login start, with the same
discovery a login would run, under the same URL policy. If the server answers that `POST`
with an `Mcp-Session-Id` header, the Daemon closes the session it opened with a `DELETE` to
the same URL (best effort, same policy). `loginSupport` is `required`
(`401` with protected resource metadata discovery accepts; `loginAction` `log_in`),
`not_required` (the server answered with a success status and no `401`; `none`) or `unknown` (`check_login`).
Any other non-`401` status (`403`, `405`, `500` and so on) leaves support `unknown`. An `unknown` row carries `loginSupportReason`: `not_checked` (never checked; ask with
`refresh=true`), `pending` (a requested check has not finished; ask again shortly), `timeout`, `unreachable`, `blocked_url`, `no_metadata`,
`unexpected_response` or `store_unreadable` (the Daemon could not read its saved logins, so no row can say whether it has one; the Daemon logs why, and no probe is sent); nothing of the response is forwarded. Answers are cached per login
id for 1 hour (5 minutes for `unknown`), probes of one server share a single request, at most 4
run at once, each is cut off after 5 seconds. A shown answer stays until a check replaces
it. `GET /api/mcp/servers?refresh=true` checks every eligible server that was never
checked, whose answer is `unknown`, or whose answer is older than its cache time, and waits
at most 2 seconds for the probes; an `unknown` answer is asked again at most once a second per
server. `refresh=true&only=<loginId>` checks just the server with that `loginId`; every other
row answers from the cache and is not probed. A row whose check is still running reads
`unknown` with `loginSupportReason` `pending` until it finishes. The probe is a read: it needs no elevation and is
not in the elevated route table, and the list, probe included, is refused in CityHall mode
like the rest of the MCP surface.

`redirect_mode` is `daemon` when the authorization server sends the browser to
`<Daemon URL>/api/mcp/auth/callback`, and `paste` when it sends it to
`http://127.0.0.1:1/callback`, where nothing answers. The Daemon URL is the Daemon's
own tunnel URL, else its first `https` `--allowed-origin`, else, behind
`--behind-proxy`, `https://` plus the first `--allowed-host` entry that is a name (not
`localhost` or an IP literal; a port other than 443 is kept), else its loopback address
for a loopback or wildcard bind (not behind `--behind-proxy`); it never comes from the
request. The mode is `daemon` whenever such a URL is
known, in every auth mode, and `paste` otherwise, when the request asks for it, or when
the Daemon URL is a loopback address and the request comes from another address (a
browser on another device cannot reach this host's loopback). In
both modes, posting the browser's final address to `POST /api/mcp/auth/complete`
completes the login, so `paste` stays a fallback for a browser that cannot reach the
Daemon URL. A `paste` attempt never completes through the callback. An attempt expires
after 10 minutes and ends at its fifth wrong answer.

When several layers define the name, start logs in the effective definition, the one
sessions use; a request that names another provenance is refused. Only servers aoe
owns can log in: the global and profile `mcp.json`, a trusted project's `.mcp.json`. A
server whose effective definition comes from an agent's own config is refused, and
agent-native definitions are never listed logins. Start, complete and delete need a read-write
Daemon and an elevated session when login is enabled; the callback needs a
read-write Daemon and nothing else. Every route is refused in CityHall mode. Errors carry
`AoE-Error-Code`:

| Status | Code | When |
| --- | --- | --- |
| `400` | `mcp_server_unsupported` | The resolved server cannot use OAuth login (non-http transport, static `Authorization` header, or invalid/unsupported URL). The body includes `provenance` (`"global"`, `"profile:<name>"` or `"project-local"`), `reason` (`"authorization_header"`, `"unsupported_transport"`, `"unsupported_url_scheme"`, `"url_has_credentials"` or `"invalid_url"`), `headers` when `reason` is `"authorization_header"` (the sorted list of all matching case-insensitive header key names, never their values), and `transport` (`"stdio"` or `"sse"`) when `reason` is `"unsupported_transport"` |
| `400` | `mcp_server_not_owned` | The effective definition comes from an agent's own config; the body's `agent` names the agent |
| `400` | `mcp_project_required` | The request names the `project-local` provenance without a `project` |
| `400` | `mcp_login_invalid` | The redirect URL is not the login's redirect address or its `state` does not match, or the login id is not 64 lowercase hex characters |
| `404` | `mcp_server_not_found` | No effective server has that name, or that name and provenance |
| `404` | `project_not_found` | `project` is not a registered project, or its root cannot be read |
| `404` | `profile_not_found` | `profile` is not an existing profile |
| `404` | `mcp_login_not_found` | No pending attempt with that id, or no stored login with that id |
| `409` | `mcp_server_no_login_needed` | Discovery at start found that the server answers without asking for a login |
| `410` | `mcp_login_expired` | The attempt is older than 10 minutes |
| `429` | `mcp_login_rate_limited` | More than 5 starts in a minute |
| `502` | `mcp_auth_failed` | Discovery, registration or the code exchange failed, the user refused, the server's OAuth metadata named a private or link-local address literal for a server that is not on one, or the server answered the new token with `401` or `403` (nothing is stored; an earlier login stays) |

## Skills

AoE discovers Agent Skills packages from its managed store and supported
user-level agent directories. A skill is a directory containing a valid
`SKILL.md` with `name` and `description` YAML frontmatter. External packages are
read-only. Adopt one to create an editable copy under AoE's managed store.

Physical source roots are stable ids:

| Source id | Directory | Consumers |
| --- | --- | --- |
| `claude-user` | `skills` in Claude's store, by default `~/.claude/skills` | Claude, OpenCode |
| `agents-standard` | `~/.agents/skills` | Codex, OpenCode |
| `gemini-user` | `~/.gemini/skills` | Gemini |
| `opencode-user` | `~/.config/opencode/skills` | OpenCode |
| `kimi-legacy` | `~/.kimi-code/skills` | Kimi legacy installations |
| `prime-agent-user` | `~/.prime/agent/skills` | Prime Agent |
| `aoe-managed` | `<app-dir>/skills` | AoE-managed packages |

Claude's store is `session.agent_config_dir` for `claude`, else
`CLAUDE_CONFIG_DIR` from the profile's host `environment` or the process, else
`~/.claude`. A `HOME` entry in `environment` moves `~`. When it is not `~/.claude`, `claude-user`
serves Claude only, and OpenCode, which always reads `~/.claude/skills`, gets
that directory as `opencode-claude`. A root's `relativePath` is absolute when it
is outside the home directory. The skills endpoints read both settings from
the profile the Daemon serves.

### GET /api/skills

Returns every discovered skill plus the external root registry. Skills with the
same directory name remain separate source-qualified entries.

```json
{
  "skills": [
    {
      "directory": "review",
      "name": "Review",
      "description": "Review code carefully",
      "provenance": { "kind": "external", "root": "claude-user" },
      "provenanceLabel": "external:claude-user",
      "writable": false
    }
  ],
  "roots": [
    {
      "id": "claude-user",
      "label": "Claude",
      "relativePath": ".claude/skills",
      "location": "/home/me/.claude/skills",
      "consumers": ["claude", "opencode"],
      "primaryAgent": "claude",
      "legacy": false,
      "unanswered": false,
      "exists": true
    }
  ]
}
```

A root whose folder does not answer within five seconds, for example on a hung
network drive, has `unanswered` true and none of its skills are listed. Reading
or adopting from it answers `503 skill_root_unavailable`; a sync answers as
described [below](#post-apiskillssync). A folder that answers while a read or copy
inside it makes no progress for ten seconds is treated the same way until that
work ends.

`exists` says whether the root's folder is there. It is false when the folder did
not answer. A sync creates a missing folder.

`location` is the physical directory behind the root, with symlinks resolved. It
changes when the store moves. Send it back with an adopt or a sync that replaces,
as below, to be refused with `409 skill_root_moved` when the root is no longer
the directory you looked at.

### GET /api/skills/{source}/{directory}

Reads one source-qualified package and returns its full `SKILL.md` in the
`content` field, and the root's `location` for an external skill. Use
`aoe-managed` for a managed skill or one of the external source ids above.

### POST /api/skills

Creates a managed skill and scaffolds its `SKILL.md`.

```json
{ "directory": "release-check", "description": "Validate a release candidate" }
```

### PUT /api/skills/{directory}

Replaces a managed skill's `SKILL.md` after validating its frontmatter and
1 MiB size limit. Neither this nor a delete looks at an external root: the
copies agents have change with the next sync. A skill AoE does not manage
answers `404 skill_not_found`.

```json
{ "content": "---\nname: release-check\ndescription: Validate a release candidate\n---\n" }
```

### DELETE /api/skills/{directory}

Deletes a valid managed skill package. External packages cannot be deleted
through AoE.

### POST /api/skills/{source}/{directory}/adopt

Copies an external package into the managed store without changing the source.
The optional `destination` field changes the managed directory name, and the
optional `location` is the source root's `location` you reviewed.

```json
{ "destination": "team-review", "location": "/home/me/.claude/skills" }
```

Answers `201` with the managed name and the source root's `location` it copied
from, whether or not you sent one:

```json
{ "ok": true, "directory": "team-review", "location": "/home/me/.claude/skills" }
```

### POST /api/skills/sync

Copies managed skills into the agents' own skills directories, so a skill
authored once in AoE is available to every agent. Pass `roots` to limit the
sync; omit it to reach every root.

```json
{ "roots": ["claude-user", "gemini-user"], "directories": ["review"], "replace": ["review"] }
```

`directories` narrows the sync to those skills, leaving every other one and
its copies alone; omit it to reconcile the whole store.

`replace` names skills AoE should take over, overwriting a skill it does not
manage or a propagated copy that was edited in place. It is the only way past
the never-overwrite rule below, so it must name each skill explicitly; an
omitted or empty `replace` overwrites nothing. A replaced entry becomes
AoE-owned, so later syncs keep it current on their own. Replacing a symlinked
entry moves the link aside and leaves whatever it pointed at alone, so a skill
managed by another tool keeps its own store.

`locations` maps a root id to the `location` you reviewed, taken from the
conflict's outcome. AoE checks all of them before the first write. When one has
moved (`409 skill_root_moved`) or does not answer (`503 skill_root_unavailable`),
the whole sync is refused and nothing is written.

After that check the answer is `200`, also when a root fails. A root that does not
answer, or stops answering during the sync, gets one `error` outcome with an empty
`directory`, and the sync goes on with the next root. So a `200` can be partial:
read every outcome. Skills copied to that root before it stopped answering stay
there.

Once a root is reported that way, the sync replaces, adds and removes no further
skill in it. If one such change had already started, the outcome's `message` says
that it can still finish. Hidden `.tmp-` folders can stay behind; a later sync
removes those older than an hour, except one that holds a copy you edited.

One sync at a time writes to a folder. Another waits up to five seconds, then
reports an `error` outcome for each skill, or one with an empty `directory` when
AoE manages none, and changes nothing there.

A sync and an adopt also take an optional `profile`: when the daemon serves
another one, the request is refused with `409 profile_not_served`.

Automatic syncs never replace anything.

Returns one outcome per skill per root rather than stopping at the first
conflict.

```json
{
  "ok": true,
  "outcomes": [
    { "root": "claude-user", "location": "/home/me/.claude/skills", "directory": "review", "status": "created", "replaceable": false, "message": null }
  ]
}
```

`status` is `created`, `updated`, `unchanged`, `removed`, `conflict`, or
`error`. `replaceable` is true for a conflict that `replace` settles, and false
when the managed source is gone, since there is nothing to copy.

A propagated copy carries an `.aoe-managed.json` marker naming its root, its
skill, and the package digest at the time it was written. That marker is the
only thing that lets AoE later replace or remove the directory, and only while
the copy still matches the recorded digest. So a skill you wrote by hand, or a
propagated copy you have since edited, is reported as a `conflict` and left
exactly as it is; it is never overwritten, and it is never removed when its
managed source is deleted. A copy carrying a valid marker is listed once, as its
managed original, rather than twice.

This is also what makes AoE safe to run alongside a symlink-based skill manager
such as `skillshare`: a symlinked skill directory is something AoE did not
deploy, so it is reported and left in place rather than followed or replaced.

Setting `skills.auto_propagate` runs the same sync at session launch for the
agent being launched. A sandboxed session gets the skills in its own store
instead, except a Codex one, which gets none; the host directory is left alone.
An OpenCode launch also refreshes or removes unedited AoE copies already in
`~/.claude/skills`, even if another profile moved Claude's store. It creates
nothing there and keeps edited, unreadable and foreign copies.
It is off by default because it writes into your real agent config directories.

All skill mutations require a read-write server and an elevated authenticated
session when login is enabled. They are unavailable in CityHall mode. Adoption
rejects symlinks, special files, packages over 64 MiB, individual files over
32 MiB, more than 1,024 files, and directory nesting deeper than 16 levels.

Native clients classify errors from the status and one `AoE-Error-Code` response header, never from the body. A missing, repeated, unknown or status-inconsistent value means "generic status". Plain HTTP from a non-loopback peer gets `426 tls_required` before authentication unless the bind sets `--dangerously-allow-plaintext-remote`.

`GET /api/sessions/status/ws` sends `{"kind":"ready"}`, then a `{"kind":"status", id, status, last_idle_at, epoch, revision}` frame after a status move. The frame carries the row as published in the snapshot its cursor names, `last_idle_at` null when never Idle, so a `GET /api/sessions` after it is never older; moves that land before one publication show only the latest status, and a removed row sends none. It also sends `{"kind":"sound_due", id, event}` once a Waiting, Idle or Error status has held for its dwell, and `{"kind":"resync"}` when moves were dropped. Nothing from before `ready` is replayed: read the list after `ready` and after `resync`.

Opening `/sessions/{id}/acp/ws` requires `protocol=<runtime protocol version>`; a missing or different value gets `426 protocol_mismatch` before the upgrade, including from the web dashboard. The daemon opens every socket with a `{"kind":"protocol","version":N}` frame. The first data frame must be a valid hello with the matching version, otherwise the client closes. Each `transcript_snapshot` carries `base_seq`, the seq its rows start after, and `has_more_history`, true when that is not the requested `since` and older rows exist to page over `GET /api/sessions/{id}/acp/replay?view=rows&before=base_seq+1`. While `acp.replay_events` is 0, a `since` of 0 or one far behind the head starts at a recent `base_seq`, raw frames included; with a retention cap there are no rungs and the cursor is kept; `bounded=0` replays and forwards everything after `since` instead. A mismatched dashboard cannot open the socket while the protocols differ. After a close, it retries up to seven times and then stops retrying automatically. It does not reload itself; the dashboard update banner offers a reload.

A session counts as open, and so as used, while this socket is. A client that only previews it adds `preview=1`: the session can then still become [unused](#post-apisessionsarchive-unused), until the client sends `{"opened":true}` because its user opened it, and again after `{"opened":false}`.

Raw events leave out `PromptHandoffFailed` (a stored prompt whose handoff to the worker failed) unless the client asks for it, because older clients of the same protocol version can't decode it. Add `handoffs=1` to `GET /api/sessions/{id}/acp/replay` for raw frames, or to `/sessions/{id}/acp/ws`, where it also works with `frames=0`. The event names the prompt's `row_id` and, in `failure`, the `outcome` (`refused` or `unknown`), the `reason` and the `attempt`: the `seq` of the `UserPromptSent` that failed. A later `UserPromptSent` with the same id is a new attempt, so ignore a failure whose `attempt` is not the prompt's latest `seq`. Transcript rows need no opt-in: they carry the same data as `prompt_seq` and `handoff_failure`.

The option changes which events are sent, not the cursors. A failure keeps its own `seq`, so it is valid as `since`. Without the option, `seq` can skip values, and `next_cursor` and `highest_seq` still count the events left out: page by `next_cursor`, not by the last frame. Adding the option later sends only failures after `since`, or after `base_seq` when the socket starts there. The rows a reconnect brings start there too, so a client that still shows an earlier prompt labels it from the event, by `row_id` and `attempt`.

## Home terminal

Shells on the Daemon's host that belong to no session: they start in the home folder, run outside any
sandbox and outlive the Daemon. `index` is 0 to 31, 0 by default; shell 0 is the one every client shows first.

- `GET /api/home-terminal` lists the running shells: `{"running": [0, 2], "tmux_session": "…"}`. `tmux_session` is
  shell 0's on the Daemon's tmux server, and is missing while that shell doesn't run.
- `POST /api/home-terminal?index=N` starts shell N, or finds the running one. The optional body is
  `{"size": {"cols": 120, "rows": 40}, "only_if_running": false}`; the answer is
  `{"tmux_session": "…", "status": "created", "input_pane": {…}}`, or `"exists"`. `input_pane` names this
  shell, not just its number, and is missing when the shell ended at once.
- `DELETE /api/home-terminal?index=N` with the body `{"input_pane": {…}}` ends shell N, from 1 up; 0 answers
  400. If that shell already ended it answers 204 and leaves a newer shell N alone.
- `GET /api/home-terminal/live-ws?index=N&pane=…` streams that shell and takes its input, as a paired terminal's
  socket does. `pane` is the URL-encoded JSON of `input_pane`. It starts none and shows no newer shell N: once
  that shell ended it closes with 4001. It refuses the upgrade with 503 if tmux does not answer, and closes with
  1013 `tmux_not_ready` if tmux is not ready after it. Both may be tried again, 4001 not.

Any signed-in caller may use them, without re-entering the passphrase, as with paired terminals. Plugin and
session credentials can't. A read-only server answers 403 `read_only` and CityHall mode 403 `cityhall_mode`, an
index out of range 400. Errors of `POST`, as `AoE-Error-Code` too: 409 `session_not_running` with
`only_if_running`, and 500 `terminal_failed`.

## Plugin commands

`GET /api/plugins/commands` lists active manifest contributions, not worker
readiness. Entries with CLI support include
`"cli":{"version":1,"context":"daemon","verb":"status"}`. Grouped entries add
`"group":{"verb":"tools","about":"Help for tools"}` inside `cli`. A command
without `cli` is not available for result-bearing invocation.

`POST /api/plugins/commands/{fqid}/invoke` takes the UI body `{"session_id":"…"}`
and returns `202 Accepted` when queued. For CLI v1, put the entire request,
including `session_id` when required, under `cli`:

```json
{"cli":{"version":1,"plugin_id":"acme.tools","command_id":"status","argv":["--detail"]}}
```

The Daemon checks the structured command identity against the route and active
manifest. A completed command returns `200 OK` with `stdout`, `stderr` and
`exit_code`. See [CLI invocation](plugin-api.md#cli-invocation-api_version--75)
for limits and context. Read-only allows discovery but not invocation.
CityHall mode refuses both. No elevation is required.

## Plugin pages

`POST /api/plugins/{id}/pages/{page_id}/terminal` opens the [terminal view](plugin-api.md#terminal-view)
of a plugin's page. The body is `{}` or `{"size": {"cols": 120, "rows": 40}}`; the answer is
`{"tmux_session": "…", "status": "created", "input_pane": {…}}`, or `"exists"` when it still runs. With
`"only_if_running": true` it starts nothing and answers 409 `session_not_running` when the program has
ended; `/ensure`, `/terminal`, `/container-terminal` and `/tools/ensure` of a session take the same field.
`"link"` is what the page should show; its plugin gets it once the view is open. The answer has
`"link_refused": true` when the plugin didn't take it within 2 seconds; the view is open then too. Without
`input_pane` the program isn't running, and the plugin did not get the link. Errors, as `AoE-Error-Code`
too: 400 `invalid_link`, 403 `local_owner_required` for any caller but the Daemon's owner on its Unix
socket, 403 `read_only` and `cityhall_mode`, 404 `plugin_terminal_not_found`, 409 `plugin_inactive` when the
plugin is off or not approved, and 500 `terminal_failed`.

`GET /api/plugins/{id}/pages/{page_id}/search?q=` asks the page's plugin what it finds for `q`,
and answers `{ total, results }` as in
[Search in the command palette](plugin-api.md#search-in-the-command-palette). A `q` of
fewer than two characters finds nothing, and so does a page that its setting hides, or whose setting can't
be read. Other failures have the statuses and codes of a [provider call](plugin-api.md#provider-calls-api_version--30),
such as 404 `provider_call_undeclared` for a page without `search`, 502 `provider_rejected` for an answer
without a `results` list, and 504 `provider_timeout` after 2 seconds or the call's shorter `timeout_ms`. With `--read-only`, where no plugin runs,
every search answers 503 `no_host`, and in CityHall mode 403.

## Plugin provider calls

`POST /api/plugins/{id}/provider-calls/{name}` calls a [provider call](plugin-api.md#provider-calls-api_version--30)
the plugin declares; the body is its params and the answer is the worker's reply. `mcp.list_native`
returns secrets, so any caller but the Daemon's owner on its Unix socket gets 403 `local_owner_required`.

## Plugin lifecycle

Install uses `POST /api/plugins/install/preview` with `source` and optional
`dev` (default `false`), then `POST /api/plugins/install` with those fields
and `expected_fingerprint` set to the preview's `fingerprint`. Update uses
`GET /api/plugins/{id}/update/preview` and
`POST /api/plugins/{id}/update/apply` with `expected_fingerprint`.
Update previews include a source `notice` and a fingerprint, including
`no_update`. Explicit CLI updates reapply that pinned source to repair missing
files; other consumers can keep treating `no_update` as no available version.
The CLI and both TUI review branches show the notice before applying.
Uninstall uses `POST /api/plugins/{id}/uninstall`.
Apply returns `202` with `job_id`; observe it through
`GET /api/plugins/jobs/{job_id}`. A second active lifecycle job returns `409`.
The response's existing `log` object contains `path` (the actual Daemon-host
filename), `exists`, `tail`, `lines_returned` and `truncated`. A bounded tail may
omit the original diagnostic; recover the full file on that host using `path`.
Older Daemons may omit the diagnostic `path`; native clients still observe
the job's status and tail without displaying an empty locator. Consent
disclosures and fingerprints remain required, including update source notices.
Generic preview failures return `502` with `AoE-Error-Code: preview_failed`.
A reserved-namespace candidate the featured index will not vouch for names its
reason instead, all `502`: `plugin_reserved_namespace` (the id is not in the
index), `plugin_version_unpinned` (this build's index does not pin the version)
and `plugin_tree_hash_mismatch` (the version is pinned at a different tree).
While plugin changes are fenced for recovery, a preview returns `502` with
`AoE-Error-Code: plugin_recovery_required`.
An already-installed install preview returns `409` with
`AoE-Error-Code: plugin_already_installed`; conflicting Daemon jobs return `409`
with `AoE-Error-Code: plugin_job_active`. Native clients show fixed recovery
guidance from these codes without reflecting response bodies.
The Daemon warns with the redacted chained preview cause under `plugin.install`;
an expected already-installed refusal is logged at debug instead.
Native install/update preview transport deadlines are two hours plus ten minutes;
mutation submission, job polling and general send deadlines are unchanged.

Lifecycle changes share cross-process exclusion with local TUI operations and
startup sweeps. If another process owns that exclusion, an accepted job fails
before fetching or applying its candidate; it is not queued or retried.

Only a verified local Unix peer may use absolute local directories or `dev`,
including updates whose recorded source is local. Other principals receive
`403` with `AoE-Error-Code: local_plugin_source_required`, even over loopback TCP.
Preview and apply retain read-only and CityHall restrictions; apply also requires
elevation. `POST /api/cityhall/apply` with `[[plugins]]` shares the same admission:
it answers `409` with `AoE-Error-Code: plugin_job_active` while another plugin
operation is running. See [plugin consent and job recovery](plugins.md#installing-external-plugins).

## Sandbox login

With `sandbox.shared_credential = "separate_login"`, these endpoints run the same login as [`aoe sandbox login`](cli/reference.md#aoe-sandbox-login) for the daemon's profile, or for the `profile` a request names. One login runs at a time. The sign-in link and the code never appear in logs or error text.

The login belongs to one shared credential file per profile and agent tool. `tool` names the agent whose file to read or log in (default: the profile's default tool when it has a sandbox login, else the only agent that has one): a wrapper agent with its own `session.agent_config_dir` entry has a file of its own, and a session of it waits on that file. The file follows the command the tool launches (`agent_command_override`, else `custom_agents`, else the built-in agent), as the launch gate reads it. `command` is the command a session's launch runs for `tool` when it has its own, the same value `aoe sandbox login --command` takes and the `command` of a `sandbox_login_required` error; it needs `tool` (without it the request answers `400` `sandbox_login_command_needs_tool`), and an empty one counts as none. Send what the error named: a session with its own command waits on that command's file, which the profile's command for the tool does not reach. `profile` is the profile of the session, the same value `aoe -p` takes and the `profile` of a `sandbox_login_required` error: the file, the default tool, the status and the login are those of that profile. Absent or empty is the daemon's profile. A name that is not an existing profile answers `400` `sandbox_login_unknown_profile`. Unlike `command`, `profile` does not need `tool`: without it the tool is that profile's default, as `aoe -p <profile> sandbox login` resolves it. Status, `running` and `held_sessions` describe that file only. A start while a login for another tool's file runs answers `409` `sandbox_login_busy`, and a tool with no sandbox login (or none named or implied) answers `400` `sandbox_login_tool_unsupported`.

| Endpoint | What it does |
| --- | --- |
| `GET /api/sandbox/login?tool=&command=&profile=` | `{"status": {"state": "needed" \| "ok" \| "not_applicable"}, "running": {"login_id"} \| null, "held_sessions"}` for the file of `tool` and `command` under `profile`. On Apple Container a login that is needed reads `not_applicable` with `"reason"` carrying the refusal message; a usable credential still reads `ok`. Needs no elevation and never returns the link. |
| `POST /api/sandbox/login` | Optional body `{"force": false, "tool": "<tool>", "command": "<command>", "profile": "<profile>"}` (at most 4 KiB). Starts a login for the file of `tool` and `command` under `profile`, or returns the running one: `{"login_id", "url", "lease"}`. `force` logs in again although the credential is usable. An optional `"lease"` (1 to 64 letters, digits, `-` or `_`) is the dialog's own lease: a start repeated with it returns the same lease, so a dialog that lost the answer can still leave. |
| `DELETE /api/sandbox/login?lease=` | A dialog that never got the answer to its start leaves by the lease it chose, without the login id. Ends the login only with its last lease; a lease nobody holds changes nothing. `204`, or `400 invalid_lease` when `lease` is missing or not an id. |
| `POST /api/sandbox/login/{login_id}/code` | Body `{"code"}` (at most 4 KiB). Hands the code to the login client: `{"ok": true}`. |
| `GET /api/sandbox/login/{login_id}` | `{"outcome": "succeeded" \| "failed" \| "pending" \| "unknown"}`: what the code exchange of that login came to, for a client that lost the answer to its code. An exchange in progress is waited for (up to 5 s); `pending` while the login still waits for its code or the exchange runs longer; `unknown` for an id that never exchanged a code or is no longer remembered. Needs no elevation. |
| `DELETE /api/sandbox/login/{login_id}?lease=` | A dialog leaves the login. Dialogs for one credential share a login and each start returns its own `lease`; the login ends with the last lease, or at once without `lease`. `204`, also when it already ended. A code exchange in progress is left to settle. |

The mutating endpoints need a read-write server and an elevated session when login is enabled, and are unavailable in CityHall mode. Errors are `{"error", "message"}`:

| Status | `error` | When |
| --- | --- | --- |
| `400` / `415` / `422` | none | The JSON body is malformed, has the wrong content type or the wrong field types. An unelevated caller gets the `403` first |
| `400` | `invalid_code` | The code is malformed. Nothing reached the login client and the same `login_id` accepts a corrected code |
| `400` | `sandbox_login_command_needs_tool` | A `command` came without the `tool` it is for (the status read answers it too) |
| `400` | `sandbox_login_unknown_profile` | A `profile` that is not an existing profile (the status read answers it too) |
| `404` | `login_not_found` | Unknown `login_id`, or that login already ended |
| `409` | `sandbox_login_not_separate_login` | The setting is `host_seed` |
| `409` | `sandbox_login_already_ok` | The credential is usable; send `force` to log in again |
| `409` | `sandbox_login_cancelled` | The login was cancelled while the request waited, or the daemon is shutting down |
| `409` | `sandbox_login_busy` | Another process runs a login for the same credential file, or this daemon runs one for another tool's file |
| `409` | `sandbox_login_unsupported` | The container runtime is Apple Container, which cannot run the login helper, and a login is wanted (the credential is unusable, or `force` was sent); `message` says to use `host_seed` or Docker/Podman. A usable credential answers `sandbox_login_already_ok` instead |
| `413` | none | The request body is over 4 KiB |
| `500` | `internal` | An unexpected helper failure; the detail is in the daemon log only |
| `422` | `sandbox_login_no_url` | The login client printed no sign-in link; `message` holds its redacted output |
| `422` | `login_failed` | The login client rejected the code or the login failed. The login has ended: start a new one for a new link |
| `504` | `sandbox_login_timeout` | No link or no answer in time |

After a successful code, the sessions that waited for the login resume within one reconciler tick. The startup error that keeps a session waiting is an `AgentStartupError` event whose `cause` is `{"kind": "sandbox_login_required"}`, which the dashboard keys its Log in button on, with the `profile` and, when the recovery needs it, the `command` of the `409` above inside `cause`. The dashboard shows the message as the server wrote it and starts the login with that `command` and `profile`, so the login lands in the file the session waits on, as the `-p <profile>` in the message says.

## Runtime CLI reads

The covered CLI reads (`list`, `status`, `session show`, `session list-trash`, `group list`, `profile list` or bare `profile`, and `project list`) require a Daemon answer. They use `/api/runtime/read/ws`, over the Daemon's local Unix socket by default and over HTTP when `--daemon-url` or `AOE_DAEMON_URL` selects an endpoint. `/api/runtime/ws` remains the separate TUI stream.

The covered local command handlers return an internal error if runtime dispatch is bypassed; they never read storage.

Explicit and environment-selected endpoints never fall back to local storage or start a local Daemon. Invalid configuration, connection failures, authentication errors, and protocol errors are final refusals against the selected target. Unreachable targets leave stdout empty and report reconnect guidance on stderr. Environment URLs retain a one-second TCP establishment budget; each served exchange has a 15-second deadline.

Covered reads still run the monolithic CLI's local startup preflight, including schema migrations, before contacting the Daemon. A local schema or migration failure can therefore block a read even with an explicit or environment-selected remote URL. Selecting an endpoint does not bypass this preflight.

CLI commands that still write storage directly can finish before the Daemon adopts their changes. Covered reads are eventually consistent with those writes, including when the Daemon was already running: a successful write does not guarantee immediate visibility in the next `list`, `session show` or `session list-trash`. Automation must wait for the expected state rather than assume read-after-write consistency; no fixed adoption deadline is guaranteed. The remaining writer cutover is tracked by [#4467](https://github.com/agent-of-empires/agent-of-empires/issues/4467), following [ADR 0004](adr/0004-cli-writes-through-the-daemon.md).

After upgrading the CLI, a `protocol_mismatch` means the target daemon uses a different protocol version. On that daemon's host, run `aoe serve --restart` for a detached daemon; otherwise restart the foreground daemon or its service through the service manager. Update that host's installation if needed. A missing runtime-read route can also indicate an older daemon, but first check the selected URL and proxy routing.

Without an HTTP endpoint, the CLI acquires the local Daemon through the [shared local auto-start policy](adr/0004-cli-writes-through-the-daemon.md), which starts one only when the API Unix socket is proven absent, then reads through that socket with peer-UID verification on Linux and macOS. A Client without a local backend requires a remote URL.

An implicit local read can still refuse after acquisition if the Daemon does not serve runtime reads. Check its mode and version compatibility.

A `403` carrying a valid `AoE-Error-Code: cityhall_mode` produces the CLI refusal code `cityhall_mode`, not `unauthorized`. CityHall refuses these reads over HTTP and answers them only from its own OS user on the Unix socket. This is a deployment-mode restriction; retrying authentication does not enable runtime reads. The refusal does not trigger login retries, a different target or local startup.

Identity refusals such as `peer_identity` require checking the expected Daemon, app/build namespace, versions and socket ownership through its manager. Do not start another Daemon while ownership is uncertain.

`--no-autostart` or `AOE_NO_AUTOSTART=1` disables local startup, not reuse of an existing Daemon. Startup failure or an absent Daemon with startup disabled is an error with guidance, never a disk answer. The spawning Client announces `Started aoe daemon (pid N)` only on stderr, including under `--json`. Local administrative commands keep their existing startup and configuration-recovery behavior; other reads outside this covered set remain unchanged.

The startup profile does not determine read scope. Reusing an existing Daemon does not resolve or validate a startup profile. A missing configured default does not block an explicitly scoped read or a profile-independent read; an unscoped read still reports that missing default from the Daemon snapshot. Only automatic read acquisition preserves a configured missing default in an empty profile registry. Administrative startup and native acquisition retain their initial profile creation. Configured aliases retain their read scope without becoming physical startup profiles.

On a genuine first run with no configured default, an unscoped read retains the existing `main` bootstrap during local preflight, even with auto-start disabled.

The route follows the daemon's authentication mode. CLI clients use `AOE_DAEMON_TOKEN` or `AOE_DAEMON_PASSPHRASE`; passphrase login shares the ACP client's device-bound session cache. Environment URLs discard query parameters, including query tokens. Explicit endpoints reject queries. HTTP on a non-loopback host is accepted only without credentials; remote authentication requires HTTPS. Localhost connections bypass proxies and pin both loopback address families.

Loopback HTTP does not verify the listener's OS user. If another local user binds the selected port, that process can receive the CLI's bearer token or passphrase. Use it only with trusted local users and port ownership; unset the HTTP endpoint to use the verified same-user Unix socket.

Runtime snapshots include stored launch commands on both transports to preserve CLI output. Commands may contain inline secrets; treat clients allowed to read snapshots as trusted, and do not expose `--auth none` to untrusted peers. Human output from served reads strips C0/C1 control characters from daemon-provided fields; JSON retains the original values.

Wire protocol **version 7** sends a `Hello` followed by a `Snapshot`. Projects carry `default_tool`, the override stored on that row, or `null` when the row sets none. When a global and a profile row share a path, sessions created in that profile use the profile row. An explicit tool choice, `--cmd`, or a fork's inherited agent wins over both. Rows synthesized from sessions (`registered: false`) always carry `null`, so check `registered` to tell the two apart. Sessions and their workspace repos carry `base_branch_override` and `diff_base_generation`. Profiles carry `name`, `listed` and `aliases`; aliases select the same physical store while preserving the requested spelling. Alias-only external stores are available through scoped reads but excluded from ordinary profile inventories and all-profile lists.

Eligible verified-local CLI JSON listings include the display-only scope glob
`aoe-session-<escaped-id>-*.scope` when local systemd scopes are enabled and
visible. Remote listings omit it. This pattern matches legacy and namespaced
unit names and may span application namespaces for the same session id. It
proves neither unit existence nor ownership. The Daemon retires only captured
exact units; the frozen protocol-4 snapshot does not carry scope metadata.

Runtime-read session identity and parent relationships are scoped to a profile. The same session ID may appear in different profiles without invalidating the snapshot. Stored absolute project paths retain their spelling, including legacy `.` / `..` components and repeated separators; reads do not normalize them or resolve them on the client.

Filesystem work that follows profile aliases runs in isolated workers. Each alias operation waits at most 250 ms for a fresh result; a blocked alias degrades only its own data. Several blocked aliases or operations can accumulate these waits. Cached session rows retain their physical-store identity and cannot be relabelled as a replacement store. Stalled local profile or application-directory operations can still block refresh and mutations waiting on the reload gate. Client deadlines do not cancel filesystem syscalls.

Scoped session reads refuse whole-profile registry decode failures, such as malformed JSON or a non-array container, rather than returning an empty success. The legacy read-only projection skips individually undecodable rows without rewriting the registry; a registry containing only a row missing its `id` can therefore produce `[]` with exit status 0 for a JSON session list. Successfully decoded rows that violate the runtime-read wire contract degrade that profile's session data.

All-profile listing preserves healthy profiles' rows and warns on stderr for each unavailable profile. Human output exits successfully; JSON remains valid but exits nonzero when the listing is incomplete. Invalid stored groups degrade only that profile's group enumeration; invalid global projects degrade only global metadata. These components remain independent.

A failed profile enumeration retains accepted rows and runtime-only overlays.
Repaired files alone do not restore accepted profile-data health; a reload must
adopt the recovery. Native health clears only after complete canonical adoption,
not a partially successful load.

The CLI projection is not native mutation authority. Complete canonical profile loading can still degrade native health and refuse native mutations with HTTP 503 while healthy CLI reads continue. Snapshot sampling never rewrites the stores.

Newly listed profile stores are read on a cache miss without replacing existing live session rows. A newly listed store reusing a cached profile name or alias is not admitted as a cache miss; the daemon must accept a reload first. This includes deleting and recreating a profile with the same name, preventing retained live rows from being mixed with replacement-store data.

Wire members declared nullable must still be present. CLI JSON is a separate contract; for example, `session show --json` omits an unknown `agent_session_id`. A `systemd_unit` glob in local list JSON describes an expected scope name, not proof that the unit exists; remote snapshots omit it.

Background daemon maintenance can recover missing native session IDs from validated publications after the agent pane exits. Read requests do not perform these writes.

## GET /api/runtime/ws

The native runtime stream carries canonical snapshots and advisory progress.
Protocol 4 reports sandbox store migration progress with this frame:

```json
{
  "kind": "sandbox",
  "data": {
    "epoch": "daemon-epoch",
    "progress": [
      {
        "operation_id": "migration-attempt",
        "session_id": "session-id",
        "profile": "default",
        "activity": "copying an agent store"
      }
    ]
  }
}
```

`epoch` must match the connection's `Hello`. Each initial or updated `progress`
list replaces the previous list, and updates may coalesce. `operation_id`
identifies one migration attempt; concurrent attempts have separate entries.
An empty list clears displayed migration progress.

Activity is bounded display text, not a stable machine-readable phase. It may
contain host paths, so only a Daemon-authorized local-owner stream receives this
frame. TCP bearer clients, including loopback clients, and remote clients do not.
Progress is not a canonical revision, completion receipt, or attachment grant.
Display-update failures must not fail the migration.
A retiring Daemon may close the transport without sending a WebSocket Close
frame. Clients must treat EOF or a transport error as a disconnect.
Use canonical snapshots and mutation receipts to settle the original operation;
a disconnect does not cancel admitted work or authorize replay.

## PATCH /api/sidebar-view

Change the one sidebar grouping and sort the Daemon owns. The body is

```json
{
  "group_by": "project" | "group",
  "sort": "custom" | "newest" | "last_activity" | "name",
  "client": "tui" | "web",
  "web_plugin_sort": "Cost" | null
}
```

An omitted field keeps its value; unknown fields are refused with 422. The
response is the whole value, with the mutation receipt headers, and every Client
receives it as `sidebar_view` in the runtime snapshot and shows it. Refused under
`--read-only` and in CityHall mode.

- `client` names the sending Client's kind. When the patch changes the grouping
  or the sort, the Daemon records it as `changed_by`; a patch that changes
  neither keeps the previous `changed_by`. A Client uses `changed_by` to say why
  its list moved, and stays silent when it names its own kind.
- `web_plugin_sort` is the label (1 to 64 characters, else 400) of a plugin sort
  a web dashboard applies in place of `sort`. Plugin sorts run only in browsers,
  so other Clients keep `sort` and may say a plugin sort is on. `null` clears
  it, and so does a patch with `"client": "web"` that sets `sort` without
  `web_plugin_sort`; an explicit `web_plugin_sort` in the same patch wins. The Daemon
  keeps it in memory only, so a restart clears it; the browser that set it
  clears it when its page unloads, or on its next load if that clear was lost
  and no remembered plugin sort applies.
  With several browsers the marker is the last one set, and any of them can clear it;
  a dashboard still applying its plugin sort sets it again on the next read that
  shows none.

The value as published:

```json
{ "group_by": "project", "sort": "custom", "changed_by": "web", "web_plugin_sort": "Cost" }
```

`changed_by` and `web_plugin_sort` are omitted while unset.

## POST /api/groups

Create a Group. The body is

```json
{ "profile": "default", "path": "work/api", "sessions": ["<session id>"] }
```

With `sessions`, the Group is created and those Sessions, all in `profile`, move
into it in one commit, so it never exists empty. Duplicates are ignored. The
response is `201 {"ok": true}` with the mutation receipt headers.

| Status | `AoE-Error-Code` | Meaning |
| --- | --- | --- |
| `400` | `group_sessions_required` | `sessions` is present but empty. |
| `403` | `read_only` | The Daemon runs `--read-only`. |
| `403` | | CityHall mode and a named Session is not in Structured view. |
| `404` | | The profile, or a named Session in it, does not exist. |
| `409` | `session_trashed` | A named Session is in the Trash. |
| `409` | | The Group already exists, or a named Session is being created or deleted. |

Nothing is written when a request is refused. Without `sessions`, an empty Group
is created; `aoe group create` does this.

## PATCH /api/groups

Move a Group, with every Group and Session under it, to another path or
profile. The body is

```json
{
  "source": { "profile": "default", "path": "work/api" },
  "target": { "profile": "default", "path": "work/backend" },
  "expected_session_ids": ["<session id>"]
}
```

`expected_session_ids` is optional: the ids of every Session in the source
profile whose group path is the source path or under it, trashed, archived and
hidden ones included, not only the ones on screen. When it is present and the
Sessions under that path differ, the move is refused. Whether or not it is sent, the
Daemon reads the Sessions to move once before it takes its locks and again
under them, and refuses a move whose Sessions changed in between. The response
is `200 {"ok": true}` with the mutation receipt headers.

| Status | `AoE-Error-Code` | Meaning |
| --- | --- | --- |
| `400` | | A path is empty, a project header, or not a valid label. |
| `403` | `read_only` | The Daemon runs `--read-only`. |
| `403` | `cityhall_mode` | CityHall mode and the move changes profile. |
| `403` | | CityHall mode and a Session under the Group is not in Structured view. |
| `404` | | A profile does not exist, or, in a move within one profile without a non-empty `expected_session_ids`, the source Group does not exist. |
| `409` | `group_membership_changed` | The Sessions under the source Group are not the ones named (a missing source Group with a non-empty list included), or changed before the move committed. |
| `409` | | The target Group exists, a moved Session would duplicate one in the target profile, a Session is being created or deleted, or, in a move to another profile without a non-empty `expected_session_ids`, the source Group does not exist. |
| `500` | | The move failed after it started, with the runtime still healthy. |
| `503` | | The runtime is not healthy, before the move or after it failed. |

Nothing is written when a request is refused with a `4xx` status. A `500` or
`503` can come after the move was written in full or in part, so read the
Groups again before retrying.

## GET /api/sessions/summary

A read-only summary of live sessions from the same published runtime snapshot as
`GET /api/sessions`. Archived and trashed sessions are always excluded; there
are no query parameters. CityHall mode includes only structured sessions, just
like its sessions list.

```json
{
  "statuses": {"Running": 2, "Waiting": 1},
  "pending_approvals": 1,
  "last_activity": "2026-12-30T10:00:00+00:00",
  "last_error": null,
  "incomplete": false
}
```

| Field | Meaning |
| --- | --- |
| `statuses` | Counts by the observed PascalCase status names, such as `Running`, `Waiting` and `Stopped`. A missing key means zero. |
| `pending_approvals` | Total projected pending approvals, excluding leftover structured requests from stopped workers. Outside CityHall mode, answered terminal approvals remain counted while the provider still reports them and the accepted decision can be retried; this is not strictly a count of unanswered decisions. |
| `last_activity` | Greatest `last_accessed_at` among the live sessions, as an RFC3339 timestamp or `null` when none has one. Viewing and messaging advance it, including automated plugin messages, but agent output alone does not. It does not prove recent human activity. Timestamps are compared by instant, including their offsets. |
| `last_error` | Non-null error from the most recently accessed live session that has one, cut to the first 200 Unicode characters without an ellipsis. Sessions without an access timestamp sort before dated sessions; ties keep the first row in canonical order. `null` when no live session has an error. |
| `incomplete` | `true` when the published runtime health is not healthy. Counts and activity may reflect incomplete data; do not infer deletion or complete absence from them. |

An empty live set returns `{"statuses":{},"pending_approvals":0,"last_activity":null,"last_error":null,"incomplete":false}`
when runtime health is healthy. Health still determines `incomplete` when empty.
The response carries `aoe-runtime-epoch` and `aoe-runtime-revision` for its
snapshot and `Cache-Control: private, no-cache`.

The normal [authentication](#authentication) rules apply, including in
CityHall mode: use `Authorization: Bearer <token>` on a token-authenticated
Daemon. A passphrase-gated Daemon also requires its login session and device
binding; a bearer token does not bypass that wall. Session-scoped MCP and
plugin credentials do not authenticate this REST endpoint.

CityHall permits `GET /api/sessions/status/ws` for prompt status updates, but a
slow poll of this summary is still needed: approvals and user activity can
change without a status move. The WebSocket does not send summary frames.

## GET /api/sessions

List sessions. Returns every session by default, including trashed and
archived ones; pass `state` to filter server-side instead of fetching
everything and filtering client-side.

The response is an object, not a bare array:

```json
{
  "sessions": [ { "id": "…", "status": "Running" } ],
  "workspace_ordering": ["/path/to/repo::main"],
  "repository_order": ["/path/to/repo"],
  "sidebar_view": { "group_by": "project", "sort": "custom" },
  "group_order": { "default": ["work", "work/api"] },
  "hidden_groups": { "default": ["old"] },
  "trashed_count": 0,
  "incomplete": false
}
```

- `sessions`: the session rows, in the daemon's canonical order.
- `trashed_count`: the trashed rows in the whole snapshot, whatever `state`
  filtered out, so a client that lists without the trash can still show its
  size.
- `incomplete`: `true` while the Daemon's last read of the stored Sessions
  failed in part, so rows may be missing. Do not treat a missing Session as
  deleted then.
- `workspace_ordering`: the shared Custom order of workspaces, so a client can
  render them in place without a second request. Workspaces never moved come
  first, newest first, then the persisted order. Each row's `sort_index` is its
  workspace's position in this list.
- `repository_order`: repository paths in the shared Custom order of the
  Repository headers; headers not listed come first, newest first.
- `sidebar_view`: the grouping and sort every Client shows, with who changed
  them last and any web plugin sort (see `PATCH /api/sidebar-view`).
- `group_order`: each profile's Group paths, nested ones included, in the
  Custom order of its Group headers (its `groups.json` order). Siblings keep
  their relative order in the list; `POST /api/reorder` moves one a slot, after
  arranging its siblings as an optional `siblings` list gives them.
- `hidden_groups`: each profile's hidden Groups with no hidden Group above them,
  those without sessions included; a profile with none is absent. A row's
  `hidden_group` names one of them.

`PUT /api/workspace-ordering` takes `{"order": [...], "repositories": [...]}`;
an omitted list keeps its value and an empty one clears it. An optional
`"base": {"order": [...], "repositories": [...]}` names the stored orders the
write was built from; when either no longer matches, the write is refused with
409. Take `base.order` from the runtime snapshot's `placed_workspaces` and
`base.repositories` from its `repository_order`, not from `workspace_ordering`,
which also lists workspaces never placed. An optional `base_sort` and
`base_groups` (profile to Group paths) are refused alike once the sort differs
or the paths both name stand among their siblings in another order.
`PATCH /api/sidebar-view` takes the same `base_sort`, and a Group move on
`POST /api/reorder` an optional `base` list of its profile's Group paths and
`base_sort`, which it answers `stale` on. The response holds the merged `order`
and the stored `repositories`, so its `order` is not the next write's base.

Clients written against the historical bare-array response must be updated to
read `sessions`; the array is never returned unwrapped.

`aoe-runtime-epoch` and `aoe-runtime-revision` identify the exact returned
snapshot. Revisions are decimal unsigned 64-bit integers; clients must preserve
their precision. A stale list must not replace newer canonical rows or ordering.
Notification mutation receipts identify one session: another session
at a higher revision cannot satisfy that receipt.

**Query parameters**

| Name | Default | Notes |
| --- | --- | --- |
| `state` | (unfiltered) | `live` excludes trashed and archived sessions. `untrashed` excludes only trashed sessions. `trashed` returns only trashed sessions. `all` (or omitting the param) is the historical unfiltered behavior. An unrecognized value is rejected with `400` rather than ignored, so a typo surfaces instead of silently returning every session. |

The response carries a strong `ETag` built from the runtime epoch, revision and
`state`, and `Cache-Control: private, no-cache`. A request whose
`If-None-Match` names it (weak comparison, `*` included) gets `304 Not Modified`
with no body and the same `aoe-runtime-*` headers. A snapshot's revision changes
exactly when its contents do, so polling an unchanged list costs headers only.
`GET /api/plugins/ui-state` follows the same scheme, with an `ETag` derived from
the response body.

Each session row includes `context_resume`, the request-invariant availability
of preserving that agent's context across a later lifecycle transition. It is
an object tagged by `state`, with a `reason` on every state but `available`.

| `state` | `reason` values | Meaning |
| --- | --- | --- |
| `available` | (none) | A resume target exists and the launch path will use it. |
| `indeterminate` | `runtime_check_required`, `agent_handshake_required` | The answer needs a runtime probe this endpoint does not perform. Treat it as "ask again at launch", not as a no. |
| `unavailable` | `agent_unsupported`, `sandbox_unsupported`, `command_unsupported`, `forced_fresh`, `invalid_target`, `fork_pending`, `previous_failure`, `no_target` | Context will not be preserved. |

A daemon older than this field omits it entirely. Treat an absent
`context_resume` as unreported rather than as `unavailable`.

Each row carries `agent_profile`, the server-side profile of the agent that
classifies the session's prompts and tool calls (reset and compact aliases,
capability gates, card aliases).
`agent_profile.v` is its shape version; a client must ignore a profile with a
`v` it does not know. The top-level `clear_aliases` and `compact_aliases` are
removed (read `agent_profile.clear_aliases` and `agent_profile.compact_aliases`).

Each row also carries `detect_as`, the session's persisted `detect_as` alias (empty
when unset). A client that reads the session's prompt footer resolves the tool's
detection manifest from `tool`, then from `detect_as`. Rows may carry `agent_name`, the agent the
session was launched as when it names one other than `tool` (an account of the same agent picked
with `--agent`). Rows may also carry `agent_mode`, the
agent's mode as its detection manifest reads it from the mode line under the input box (for
example `"auto mode on"`); it is omitted when the agent has no mode line, none is on screen, or the
screen is not read for the session: a plugin reports its status, it is stopped, archived or
structured, its container isn't running, or the agent has exited to a shell or its pane has died. A
poll that skips an unchanged screen keeps the previous mode, unless the pane has died or is back at
a shell. A command-override session keeps its mode at a shell while its pane lives.

A row of an [unused session](guides/web/dashboard.md#unused-sessions) carries `unused_since`, the
time its unused days count from.

**Example**

```bash
curl -sS \
  -H "Authorization: Bearer $AOE_TOKEN" \
  "http://localhost:8080/api/sessions?state=live"
```

### Shared recovery observations

Session rows and CLI `session show --json` expose nullable `recovery`. It contains
`reason`, a public-safe `diagnostic`, optional historical operation `evidence`,
the independent current `runtime` observation, `work_in_progress`, optional
`uncertainty`, actionable `guidance`, `actions`, and opaque `expected`.
The action keys are `attach`, `retry_operation`, `restart_same`, `stop`, and
`fresh`. Clients render these server grants rather than infer them from `Error`,
a raw Native session ID, a tool label or a historical Ready event.

Terminal recovery also supplies nullable `observe_expected`, an equality token
for the exact observed pane. Connect to `/api/sessions/{id}/live-ws` with
`observe=true`, `expected`, and `observe_expected` to observe without Native
input permission. Missing witnesses return `400`; stale or unavailable
observations return `409`. The stream refuses input, resize and ownership
claims, and closes when its profile, generation, selection or physical pane
changes. It never ensures or replaces a pane.

`evidence` describes the failed operation, not current liveness. Unknown or
absent retryability is not permission to retry. ACP transport readiness is not
proof that the OS process is alive. A stale or partial observation does not
grant mutation permission. WebSocket omission of recovery is not a clear:
an explicit current `null` clears it.

`last_error` and `recovery` are runtime observations, not persisted session
fields or a cross-daemon-restart retention guarantee. See the canonical
[recovery actions and consequences](guides/session-resume.md#diagnosing-and-recovering-an-existing-session).

### Status values

The `status` field on each session is **PascalCase** on the wire, and the same
spelling is used everywhere the HTTP API reports a status: `GET /api/sessions`,
the `POST /api/sessions` response (with or without `?wait=ready`), and the
`callback_url` payload. Note this differs from the lowercase form the CLI and
`[status_hooks]` env vars use (`AOE_NEW_STATUS=waiting`), so a dispatcher
consuming both surfaces must not compare the two directly.

| Value | Meaning |
| --- | --- |
| `Starting` | Session was just created or restarted; activity detection may lag an already-live agent pane. |
| `Running` | Agent is actively working, or its pane is live but its agent cannot report status (a shell, or a custom agent without detection). |
| `Waiting` | Agent has stopped and is waiting for user input. This is the signal a dispatcher should treat as "needs a prompt". |
| `Idle` | The agent's turn has finished with no pending question. This is the signal a dispatcher should treat as "task complete". |
| `Error` | The agent's pane reported an error. |
| `Stopped` | The session's tmux pane is gone (killed, exited, server restart). |
| `Unknown` | Status could not be determined. |
| `Deleting` | Session delete is in progress. |
| `Creating` | Session create is in progress, before `Starting`. |

## GET /api/agents

Lists the agents a new session can use. At most one row carries
`default: true`: the agent a create with no tool launches for the served
profile and no project, and none when that agent is not installed or its plugin
is missing. It is a picker hint. A client preselects that row and sends its
`name` back as `tool`; `POST /api/sessions` without `cli` does not apply it.
A featured agent declared in `provides_agents` whose plugin is not installed
gets a row with an `unavailable` field (`plugin_id`, `install_hint`); clients
must not select it. A create naming such an agent returns `400` with
`aoe-error-code: agent_unavailable` and the install hint in its message.

An agent whose adapter a plugin declares has no `acp_install_command`: aoe
installs that adapter itself, as it does the ones it pins, so a global copy
would never run.

## GET /api/sessions/{id}/acp/install-info and POST /api/sessions/{id}/acp/install-agent

In CityHall mode, both `install-info` and `GET /api/sessions/{id}/acp-default-model`
return `403` with `AoE-Error-Code: cityhall_mode` for any ID that does not name a
structured Session, including an unknown ID.

For a host Session whose adapter is aoe-managed, core-pinned or declared by a
plugin, `install-agent` never runs npm. It returns `400` with
`AoE-Error-Code: not_npm_installable`, and `install-info` reports `managed_by`.
With `acp.auto_install_adapters` off, `doctor_command` is the command that
installs it: `aoe acp doctor --fix --adapter @aoe:<adapter>` for a pinned adapter,
`aoe acp doctor --fix --adapter <plugin>:<agent>` for a plugin's. A prebuilt
`AOE_ACP_ADAPTERS_DIR` replaces core's adapters only, never a plugin's. Whether
a plugin's adapter installs is decided when the Session starts or by `doctor --fix`;
see [Structured view troubleshooting](structured-view/troubleshooting.md).

## POST /api/sessions

Create a session. The web dashboard uses this endpoint for the new-session
dialog, and external orchestrators may call it directly.

Successful creation returns `201`; an idempotent replay returns `200`. Both
include `aoe-runtime-epoch` and `aoe-runtime-revision`, and the response row
comes from that published snapshot. The session and its group hierarchy are
committed before the receipt. A native client must apply a snapshot from the
same epoch at or beyond that revision before acting on the new row.

An omitted `profile` targets the served profile reported by `GET /api/about`, not
the machine-default profile. Load project registries and launch defaults for that
same profile until an explicit profile is selected.
If `/api/about` is unavailable, keep creation disabled until the served profile
is resolved rather than guessing a default. The web wizard provides **Retry
server profile** and preserves choices already edited by the user.

An optional `size` object, such as `{"cols":137,"rows":41}`, sets the initial
terminal dimensions. Both dimensions must be nonzero. Replaying a creation
does not relaunch or resize its existing pane.

An omitted `view` opens the Agent's configured default view:
`acp.structured_view_agents` first, then `acp.structured_view`, with `auto` read
as terminal view here. An Agent that cannot run structured view opens terminal
instead of failing, so the default is never a request. Send `"view": "structured"`
or `"view": "terminal"` to choose the view for that session; a view a client
resolves from the same setting is a request, so it is refused when the Agent
cannot run it. A create that names a `fork_from` or `fork_session_id` keeps the
terminal view an omitted `view` has always meant.

Disconnecting after admission does not cancel creation. Retry with the same
`idempotency_key` to recover its result without creating another session.

While creation is active, daemon requests to rename or delete its profile
return `409`. Hooks can still mutate other profiles; no catalogue lock is
held while they run.

The daemon validates planned resource paths and publishes a reserved `Creating`
row before provisioning directories or Git worktrees. These references protect
borrowed repositories and directories during Git hooks and `on_create`. Failed
provisioning or hooks roll back only the matching creation generation, using
shared-resource guards and the recorded ownership of checkouts and branches.
Cleanup failures retain resources.
Structured rows cannot resume, receive prompts, or replay an unfinished creation
while these hooks are pending. Matching plugin retries wait for finalization.
An orphaned HTTP retry receives `409 create_outcome_unknown`; concurrent keyed
HTTP requests wait for the admitted creation to finish.
Repository hook and MCP approvals are persisted against the source repository
before provisioning begins. Failure to persist approval aborts creation.

The optional `cli` object carries CLI selection intent: `parent`, `projects`,
`command`, `fork_source`, `generated_name`, `no_submodules`, `workspace`, `no_sandbox`, and `worktree_path_id`.
Selectors, project registries, configuration and paths are resolved on the Daemon host.
A `cli.parent` follows `parent_session_id`'s rules and codes: a missing or trashed parent is
`400 parent_not_found`. The parent is checked
before anything is provisioned, so a refusal leaves no worktree, branch or workspace behind.
CLI agent selection also resolves approved plugin agents on the Daemon host.
Nonblank configured custom commands take precedence over plugin commands; blank
custom commands allow built-in or plugin fallback. Plugin `--tool` selections
reject command overrides, matching configured custom-agent selections.
A configured default that names no agent this Daemon can launch is refused
with `400 default_agent_unresolved`; its message names the setting and the fix.
A `--tool` or `--cmd` naming an agent whose dev plugin `--remote` holds is
refused with `400 agent_unavailable` and that cause.
A terminal creation with `cli` runs creation hooks and finishes **Stopped**, without
launching the agent. Launch is a separate epoch-checked request. The CLI client
allows up to 30 minutes for creation and launch, including host hooks. Requests without
`cli` keep the existing lifecycle. `GET /api/runtime` advertises `cli_creation: true`;
clients must require it before sending CLI intent to avoid an older Daemon ignoring it.
`cli_no_sandbox: true` means the Daemon honours `cli.no_sandbox`.
Concurrent CLI requests with the same title and working directory cannot create duplicates.
Interrupting the CLI while launch is pending leaves the created session intact;
inspect Daemon state before retrying launch.
If terminal finalization fails after creation commits, the Daemon returns `409`
with `aoe-error-code: create_outcome_unknown` and does not roll back the session or resources.
The CLI checks canonical state without resubmitting creation. A healthy, finalized
session confirms success; otherwise the CLI reports an unknown outcome.

CLI forks use the latest durable parent binding, including a completed
`aoe session set-session-id`, without waiting for the filesystem watcher.
Parent and requested project paths are compared after canonicalization, so
equivalent symlink paths keep the existing binding.
For a single repository, base selectors accept its principal identity and the
input worktree's path or name. Both aliases target the same repository.

CLI sandbox image selections trim surrounding whitespace. A blank explicit image
uses `sandbox.default_image`; if that configured value is blank too, creation uses
the container runtime's default image.
Deferred CLI terminal creation requires an installed sandbox runtime, but not a
running engine, when no effective `on_create` hooks need a container. Container
creation hooks and later launch still require the engine. Non-CLI creation
retains its existing readiness checks.

`pull_latest_image: true` force-pulls the session's Sandbox image before its
container starts and its `on_create` hooks run, so it requires a running engine.
It applies the dashboard's [pull gate](#sandbox-image), with the same refusals,
and only a configured image may be pulled; an omitted `sandbox_image` pulls the
profile's default. The pull is shared with the dashboard's, so
[`image-pull/cancel`](#post-apisandboximage-pullcancel) also fails a create
waiting on it. An unsandboxed request is refused with `400 validation_failed`.
These refusals come before anything is provisioned. While the pull runs, the
create-progress `stage` is `pulling_image`. A failed pull ends the creation with
`400 sandbox_image_update_failed`, and the session and its resources are rolled
back. Its message says why the pull failed, as the dashboard's sandbox image
banner does.
Only the local owner sees the runtime's output in its message; a replay
of the cached failure does not include it. CityHall creations ignore the field.

With CLI intent, `extra_args` uses shell-style word grouping and each decoded
argument is quoted for literal delivery. Only the authenticated owner on the
Daemon's Unix socket may use shell metacharacters in decoded arguments or
canonical project paths. HTTP callers retain the shared shell-metacharacter
gate, even with `cli`: grouping quotes and empty arguments are accepted, but
quoted substitutions and model values such as `opus[1m]` are rejected.
Project paths are canonicalized on the Daemon host before this check, not
shell-quoted. `cli` expresses selection intent, not authenticated origin.
Requests without `cli` retain their existing input validation.

Host launches and structured creations that need agent-hook approval return `409`
with `aoe-error-code: agent_hooks_not_approved`. Approve with `aoe hooks approve` on the
Daemon host or `POST /api/hooks/approve` (`204`; needs an elevated session when a
passphrase is set); repository creation trust does not grant this approval. The Daemon caches
failed creations. Use a new key after approval; replaying a cached refusal does
not repeat creation hooks.

For `trust_hooks`, omission refuses unapproved repository hooks with
`hooks_need_trust`; `true` approves hooks and project MCP; `false` explicitly
skips untrusted hooks and MCP. Skipping retains global/profile hooks and any
already-trusted repository surfaces without granting or revoking approval.
Plugin creation always refuses unapproved repository hooks.

`skip_on_create: true` creates the session without running any `on_create`
hook, and the response row carries `created_without_setup: true` when there was
one to skip. The `trust_hooks` decision and the other hook types still apply.
A failed creation is cached under its key, so resend with a new
`idempotency_key` to retry or to skip. Plugin and CityHall creations ignore
`skip_on_create`.

`POST /api/sessions/creation-trust` reviews `{path, profile?, scratch?}` without
granting trust or provisioning a session. It returns merged and repository-only
hooks, MCP summaries with environment/header names but not their values,
`hooks_need_trust`, `mcp_need_trust`, and a `fingerprint`. Unknown profiles are
rejected without creating them; read-only and CityHall modes refuse this route.

A project path that is not a directory on the Daemon host returns `400` with
`aoe-error-code: working_dir_missing`, from this review and from creation.
Checking out a worktree branch that exists neither locally nor on a remote fails
creation with `400` and `aoe-error-code: branch_not_found`.

For an interactive generated worktree title, the review may also receive
`generated_worktree_branch` and `create_new_branch`. It returns `suggested_title`
and `worktree_path_id`, computed without provisioning. Pass the accepted title and
`cli.worktree_path_id` to creation so templates containing `{session-id}` use the
same identity. Creation rechecks collisions; the suggestion does not reserve a path.

Pass the returned fingerprint as `trust_review` with the chosen `trust_hooks`
decision in the creation request. A changed source repository, global/profile
hooks, repository hooks, or project MCP produces `409` with
`aoe-error-code: creation_trust_changed`, before approval is persisted or
resources are provisioned. Review again rather than approving unseen changes.
Discarding a review requires no cancellation or cleanup.

`POST /api/sessions/{id}/creation/cancel` requests deferred cancellation while
provisioning, a `pull_latest_image` pull or creation/launch hooks are pending.
`202 Accepted` carries the runtime epoch and revision headers like every other
mutation, so a native caller can fence the acknowledgement against the snapshot
it was applied at. It is not a canonical commit receipt: the current phase
finishes before the daemon rolls back its owned resources, except that an image
pull is stopped. The original creation request then returns `409`
with `aoe-error-code: creation_cancelled`. Cleanup failures retain resources.
Repeated requests remain accepted until finalization; after the hook boundary
or completion, the route returns `409` with `creation_not_pending`. Cancelling
does not revoke trust or undo arbitrary hook effects. A disconnected client
does not implicitly cancel admitted work. Read-only mode refuses cancellation;
CityHall permits only structured targets. Wait for the authoritative snapshot
before treating the row as removed.

On quit, the TUI gives its original authenticated daemon up to two seconds to
resolve that creation's exact request key and acknowledge direct cancellation.
This lane bypasses queued commands but never reconnects, changes epoch, or
replays the cancellation. An acknowledgement still means admission, not
completed rollback; an unconfirmed outcome is logged before the TUI exits.

While a creation is in flight the daemon reports its phase, running hook
command and bounded output tail on the runtime stream
(`/api/runtime/ws`) as a `creation` frame. It is advisory display state, never
canonical state: the row's own status and the cancel route remain the only
sources of truth, and an empty list means no creation is in flight. The frame
goes only to the stream the daemon authorized as the local owner, because hook
output is the documented channel for session environment secrets; a loopback
bearer client and a remote client receive canonical snapshots alone.

`GET /api/sessions/create-progress/{key}` also exposes bounded hook progress.
Browser-created progress remains readable under ordinary HTTP authentication.
Progress created through the owner Unix socket returns `404` to TCP clients,
including loopback bearer clients; the Unix owner still receives it.
This visibility follows creation origin, not secrecy of the public correlation key.
Once the session's row exists, the progress also carries its `session_id`, so a
client can open the session while the create still runs. The row exists as soon as
the create is accepted, before worktree, image pull, hooks or the agent start. A create
without `cli` that needs agent-hook approval is refused before its row, so it never names one. With
`?wait=session_id` the progress holds its answer until it names the session or the create
ends, for at most 10s; an answer without `session_id` means ask again. The key is registered as
soon as the request holds it, but a progress request that arrives first still gets `404`.
A key whose row is still `Creating` with no create behind it, as a Daemon restart leaves an
unfinished create, answers `409` with `aoe-error-code: create_outcome_unknown`.
`GET /api/sessions/{id}/creation` answers the same `409` by Session id, for a create sent
without a key, and `204` otherwise. `DELETE /api/sessions/{id}` on such a row frees the
unfinished create's Launch reservation, so the delete need not wait out its TTL.

**Query parameters**

| Name | Notes |
| --- | --- |
| `wait` | Set to `ready` to block the response until the new session's status leaves `Starting` (or a 10s bound elapses), instead of returning immediately while the agent process is still coming up. The response `status` field reflects whatever the session actually reached, including `Error` if startup failed; a timeout does not mean success. |

**Conversation source**

`fork_session_id` names an existing AoE session row. The daemon resolves its
provider conversation ID; the request must use the same tool, view and resolved
ACP agent. This field is mutually exclusive with `fork_from` (a provider ID)
and `import_acp_session_id`. A missing row returns `404`, an active lifecycle
reservation returns `409`, and a missing conversation or incompatible provider
returns `400`. CityHall mode refuses canonical forks with `403`. An idempotent
replay still succeeds when the parent row has since been removed.

A Structured view fork (`"view": "structured"` with `fork_from` or
`fork_session_id`) runs where its source does. A fork of a sandboxed session is
sandboxed, with the source's image, extra env and hook env, and gets the
source's conversation when its agent first starts. Leave `sandbox`,
`sandbox_image`, `extra_env` and `hook_env` out: `"sandbox": true` is accepted,
while `"sandbox": false` or any of the other three returns `400
fork_unsupported`. So do a `tool` other than the source's, a source whose
sandbox store hasn't moved to its own folder yet or whose conversation is
waiting to be reset, an agent whose integration names no conversation file, and
a plugin's own adapter or adapter arguments without a user `agent_acp_cmd`. A
fork of a host session runs on the host, and `"sandbox": true` on it returns `400 fork_unsupported`. For
`fork_from`, the source is on the host when any session on the host records the
conversation, and otherwise it is the recording session with the lowest ID whose
store is ready. An ID no session records counts as on the host, so the fork is
accepted and fails when the agent starts if the host does not have that
conversation.

A Terminal view fork of a sandboxed Claude session with `"sandbox": true` is
sandboxed, with the source's image, extra env and hook env. Leave
`sandbox_image`, `extra_env` and `hook_env` out: any of them returns `400
fork_unsupported`. So do a `tool` other than the source's, a `path` other than
the source's folder, `worktree_enabled`, `worktree_branch`, `scratch`, and a
source whose sandbox store hasn't moved to its own folder yet, whose
conversation is waiting to be reset or isn't stored on this machine. So does
`"sandbox": true` on a fork of a host Claude session. The conversation is copied
during the create, which returns `400 fork_unsupported` and creates no session
if the copy fails. Without `"sandbox": true` the fork runs on the host.

The `acp_can_fork` field of `GET /api/sessions` says whether a Structured view
session's ACP adapter forks, independently of terminal
fork. A user `agent_acp_cmd` that replaces a plugin's adapter makes it `false`,
unless that tool also sets `agent_config_dir` and an `agent_execution_as` naming
a built-in agent whose adapter forks (Claude). A sandboxed session also needs
the bundled adapter or such a user command, over an agent that names its
conversation file (Claude): a plugin's own `adapter` or `adapter_args`, and an
agent that only a plugin provides, are `false` there.

At creation admission, an `import_acp_session_id` found already owned is refused
with `400 create_failed` and the safe message “Import source is already owned by
an AoE session”. Frozen cleanup ownership covers all tools' current and parked
ACP IDs, even after an ordinary purge removes the visible row. Unrelated failures
remain sanitized rather than exposing their internal causes.

**Initial prompt**

`initial_prompt` is sent to the agent as its first turn, never before the
agent is ready. Structured sessions deliver it once the worker is live and
retry until it lands. A terminal session running an agent with a ready marker
waits up to 60 seconds for that marker, then types it. A terminal session that has not been launched (`aoe add` without
`--launch`, status `stopped`) keeps its prompt until the agent starts. An agent
without a ready marker has none to wait for: it gets a full 5 seconds to start,
then is typed into. Its status rules are still read before typing, so a dialog
they report holds the prompt back, and a markerless agent with no status rules
gets no dialog check. A shell or a command-override session is refused
immediately and surfaces `initial_prompt_error`. On timeout nothing is typed;
a send error can leave partial input in the pane. Either way the session row
carries `initial_prompt_error`. Claude Code's first-run folder-trust dialog and
its one-time Bypass Permissions screen stop the wait within about a second;
nothing is typed and neither screen is ever accepted for the user. The row
then also carries `initial_prompt_error_code`: `agent_folder_not_trusted`
(turn on `session.pre_trust_agent_folders`, or trust the folder once),
`agent_folder_trust_refused` (the same dialog with pre-trust in effect: AoE could not
write the trust record, and the Daemon log may say why; trust the folder in the session),
`agent_bypass_not_accepted` (open the session once and accept it), or
`agent_waiting` (a markerless agent is waiting on a dialog: answer it in the
session). Text a
person typed into Claude Code's or Antigravity CLI's input box and has not sent keeps the wait
going; if it is still there at the end, nothing is typed and the code is
`input_line_busy`. If the agent has an input-line rule and the check cannot read the
box, the wait requires a readable empty box before the deadline. Otherwise nothing
is typed and the code is `input_line_unreadable` (or `input_line_busy` if a draft
was seen). Once the box is readable and empty, send the prompt yourself.
A plugin agent integration that declares
`launch.blocked_markers` can report `agent_blocked` instead, when one of those
markers and not a recognised dialog appears on the screen; answer it in the
terminal and send the prompt yourself. The same code reports an initial prompt
held back because a plugin-owned Session's visible rows could not be read. The code is
absent for every other failure, which has only the message. A failed terminal prompt is not retried, unless
persisting the error fails: the error then lives only in memory and a daemon
restart retries the prompt. A consumed turn whose clear cannot be persisted is suppressed until a daemon restart, which can retype it. A crash between delivery and bookkeeping can
deliver it twice. A blank or over-64 KiB (65536 bytes) value returns `400`.

`issue_text` is optional. When not blank, it is appended to `initial_prompt` inside an
`<issue_text>` block, and a literal `</issue_text>` in it is escaped. The 64 KiB
limit applies to the composed prompt: one over the limit returns `400`, never
truncated. A blank `issue_text` is ignored.

**Worktree fields**

| Field | Notes |
| --- | --- |
| `worktree_enabled` | Set `true` to create a managed git worktree even when no explicit branch name is supplied. |
| `worktree_branch` | Optional explicit branch or worktree name. If omitted while `worktree_enabled` is true, AoE derives a safe branch name from the resolved session title. |
| `create_new_branch` | `true` creates a new branch; `false` attaches to an existing branch. |

For compatibility, callers that only send `worktree_branch` still opt into
worktree mode. To get title-derived branch names, send `worktree_enabled` as
`true` and omit `worktree_branch`.

Workspace creation validates every repository before creating its directory.
An existing workspace target is refused rather than adopted or removed during
rollback.

**Dispatcher fields**

| Field | Notes |
| --- | --- |
| `callback_url` | An HTTP POST fires here when the session transitions to `Waiting`, `Idle`, or `Error`, so a dispatcher can react to completion without polling. Must be `http`/`https` and must not resolve to a loopback, private, or link-local address (rejected at create time, and re-resolved and re-checked before every dispatch; the approved address is then pinned for the request, so a DNS answer that changes in between cannot redirect it). Delivery is fire-and-forget: failures are logged server-side, not retried. The POST body is `{"session_id", "old_status", "new_status", "at", "seq"}`; `seq` is a per-process monotonic counter (resets on daemon restart) a dispatcher can use to discard an out-of-order delivery. |
| `parent_session_id` | Make the new session a sub-session of this one. The parent must be a live (not trashed) session in the profile the new session is created in, as `aoe add --parent` resolves it; it may itself be a sub-session. A sandboxed parent takes only sandboxed children (`400 parent_sandboxed`), so no host session runs under a sandboxed one. The new session joins the parent's group unless the request names a `group`. Otherwise the request is refused with `400 parent_not_found` (no such session, another profile's, or a trashed one). In CityHall mode a Terminal view parent is answered with `parent_not_found` too, so the mode doesn't reveal which ids exist. These checks apply to a new creation; a replay of a known `idempotency_key` returns its session as before. |
| `mcp_access` | The new session's own `mcp.access` level: `tree`, `profile` or `full`. Absent means `inherit`, so its project, profile and the global setting decide. A non-`inherit` value needs a recent passphrase on a login-gated server (`403 elevation_required`). |
| `idempotency_key` | A retry using the same key (even across a daemon restart, since the key is persisted on the created session) returns the existing session as `200` instead of creating a duplicate. Max 200 characters. If the originally-created session was later hard-deleted (not just trashed), the key is no longer found and a fresh session is created. |

`callback_url` is persisted with the session in the session store on disk, so
it survives a daemon restart. It is never echoed back in any API response, but
it is stored as given: prefer a URL that carries no credentials, and
authenticate deliveries by another means (for example a rotatable secret in the
path, or checking the `session_id` against the create you issued) rather than
embedding a bearer token in the query string.

**Example**

When `profile` is omitted, creation uses the server's selected profile or the configured default. An explicitly empty `profile` is rejected.

```json
{
  "path": "/path/to/repo",
  "tool": "claude",
  "title": "Fix Login Flow",
  "worktree_enabled": true,
  "create_new_branch": true
}
```

## Sandbox image

These endpoints back the dashboard's sandbox image banner and the TUI's pull
line (see [Available images](guides/sandbox.md#available-images)). They act only
on a configured image: the global or a profile's `sandbox.default_image`. Any
other image is refused with `400 unknown_image`, and an omitted one means the
global `sandbox.default_image`. `unknown_image`, `pull_replaced` and the pull
gate's three refusals set `AoE-Error-Code` to their code, so a client tells them
apart without reading the body. Images are checked and pulled with the configured
`container_runtime`. When the configuration can't be read, every endpoint except
`image-dismiss` answers `500 config_unreadable` rather than fall back to defaults.

**The pull gate.** `image-pull` and `image-pull/cancel` are refused in read-only
mode (`403 read_only`), in CityHall mode (`403 cityhall_mode`), and with
`403 pull_disabled` when `sandbox.allow_image_pull` is off (see
[Configuration](guides/sandbox.md#configuration)). The gate is checked before the
body. `POST /api/sessions` applies the same gate to
[`pull_latest_image`](#post-apisessions).

Both take an optional body: none for the global default image, or JSON
`{"image": "<configured image>"}` sent as `application/json`. A cancel may also
send `flight`, with or without `image`. Any other body, including `{}`, gets
`400 invalid_body`. A JSON body naming an image that isn't
configured gets `400 unknown_image`.

### GET /api/sandbox/image-status

`?image=<ref>&fresh=true`, both optional. Reports whether the registry has a
newer image, and the state of the image's pull. Registry answers are cached for
15 minutes per image and runtime; `fresh=true` waits for a check that starts
after the request. The cached answer is dropped when a pull started by
`image-pull` ends, or when a create's `pull_latest_image` pull succeeds. Other
pulls, such as a missing image pulled when a session starts, leave it until it
expires.

```json
{
  "image": "ghcr.io/acme/sandbox:latest",
  "state": "available",
  "remote_digest": "sha256:9f2c4e6a8b0d1f3e5a7c9b1d3f5e7a9c1b3d5f7e9a1c3b5d7f9e1a3c5b7d9f1e",
  "dismissed": false,
  "checks_enabled": true,
  "sandbox_in_use": true,
  "pull": { "state": "running", "phase": "downloading", "layers_done": 2, "layers_known": 5 },
  "flight": 1764006000000000,
  "pull_blocked": null,
  "pull_command": "docker pull ghcr.io/acme/sandbox:latest",
  "runtime": "Docker"
}
```

| Field | Meaning |
| --- | --- |
| `state` | `available` (with `remote_digest`, the registry's newer digest), `current`, `unknown` (with `reason`) or `check_failed` (with `error`: `registry_unreachable`, `registry_auth` or `registry_bad_response`) |
| `reason` | `unparseable`, `pinned` (the reference names a digest), `not_pulled`, `no_local_digest`, `runtime_unavailable` or `checks_off` |
| `dismissed` | `true` when `state` is `available` and `remote_digest` is the dismissed digest |
| `checks_enabled` | `false` when `[updates] update_check_mode` is `off`. `state` is then `unknown` with `checks_off`, and no registry is asked |
| `sandbox_in_use` | `sandbox.enabled_by_default` or `sandbox.required` is on, or a sandboxed session exists |
| `pull` | The image's pull, below |
| `flight` | Only while `pull` is `running`: that pull's id, read with `pull`, for a cancel to name. A Daemon restart doesn't reuse an id |
| `outcome_flight` | Only while `pull` is `done`, `cancelled` or `failed`: the id of the pull that outcome is of, the one its `flight` was while it ran, so a client can tell its pull's outcome from a later pull's |
| `pull_blocked` | `read_only`, `cityhall` or `disabled` when the pull gate refuses, otherwise `null` |
| `pull_command` | Always present: the runtime's pull command for the image, to run on the host when `pull_blocked` is set |
| `runtime` | `Docker`, `Podman` or `Apple Container` |

`pull.state` is one of:

- `idle`: no pull of the image has run since the Daemon started, or the last one
  ended because its last waiter left.
- `running`: once the runtime prints a layer line, it also carries `phase`
  (`downloading`, then `unpacking`), `layers_done` and `layers_known`. Only
  Docker reports them; Podman and Apple Container report a bare
  `{"state": "running"}`.
- `done`, with `digest` when the runtime reports one: the image's repo digest
  after the pull, comparable with `remote_digest`, so a client can tell which
  update it installed. Apple Container reports none.
- `cancelled`: ended by `image-pull/cancel`.
- `failed`, with `reason` (`timeout`, `network`, `disk_space`, `auth` or
  `other`), `message` (the wording both clients show) and `error` (the
  runtime's output). Every runtime's failure is classified: `timeout` when the
  10-minute limit kills the pull, otherwise a match on the runtime's output. The
  phrases matched come from Docker's output, so another runtime's failure can
  read `other` where Docker's would be named.

A finished state stays until the image's next pull starts.

### POST /api/sandbox/image-pull

Starts a pull of the image, or joins the one already running, so at most one
pull runs per image. It answers `202` straight away, and progress is read from
`image-status`:

```json
{ "image": "ghcr.io/acme/sandbox:latest", "pull": { "state": "running" }, "flight": 1764006000000000 }
```

`flight` is the id of the pull it started or joined, as in `image-status`.

A pull started here keeps running when the page closes or a create waiting on it
leaves. It ends when it finishes, is cancelled, or reaches the runtime's
10-minute timeout (`failed` with `reason: timeout`).

### POST /api/sandbox/image-pull/cancel

Same body and gate as `image-pull`. Cancels the image's running pull for every
waiter, waits up to 5 s for it to end, then answers `200`:

```json
{ "image": "ghcr.io/acme/sandbox:latest", "pull": { "state": "cancelled" }, "outcome_flight": 1764006000000000 }
```

`pull` is normally `cancelled`; it is `done` or `failed`
if the pull ended another way first, and `running` if it hasn't ended within
5 s. With no pull running it answers the current state, so a repeat is
harmless. The pull it answers for is named as in `image-status`: `flight`
while `pull` is `running`, `outcome_flight` once it ended, and neither for
`idle`.

With `"flight": <id>` from `image-status` or `image-pull`, only that pull is
cancelled. If another pull of the image is running instead, nothing is
cancelled and the answer is `409 pull_replaced`. Without `flight`, whatever pull
is running is cancelled.

A create waiting on the cancelled pull fails with `400`:
`sandbox_image_update_failed` for a `pull_latest_image` pull, or
`sandbox_image_pull_failed` for a missing image's pull. The failure isn't kept
under its `idempotency_key`, so a retry with the same key runs again. A create
that was itself cancelled gets its own cancellation's `409 creation_cancelled`
instead.

### POST /api/sandbox/image-dismiss

Body `{"digest": "sha256:<64 lowercase hex>"}`; anything else gets
`400 invalid_digest`. Saves the digest as `app_state.dismissed_image_digest`,
which the TUI shares, and answers:

```json
{ "dismissed_image_digest": "sha256:9f2c4e6a8b0d1f3e5a7c9b1d3f5e7a9c1b3d5f7e9a1c3b5d7f9e1a3c5b7d9f1e" }
```

The dismissal holds only while the registry still serves that digest: a newer
one shows again.
It is refused in read-only mode (`403 read_only`) and CityHall mode
(`403 cityhall_mode`), but not by `sandbox.allow_image_pull`. A failed save answers `500 save_failed`.

## POST /api/daemon/restart

Restart the Daemon through the newer aoe binary that a refused CLI reported. The
Daemon runs `<reported binary> serve --restart` detached from itself and answers
without waiting for it. The body is `{"report_id": <u64>}`, the `report_id` of
the report the Client showed.

The request needs an elevated session or a local peer. It is refused in
read-only and CityHall mode.

Each refusal carries its code in `AoE-Error-Code` and the body's `error`.

- `202` with `{}`: the restart was started.
- `409` with `report_changed`: another binary was reported, or the reported file
  changed on disk, since the Client read `report_id`. Show the new report before
  asking again. A changed file also clears the report.
- `409` with `daemon_restart_unavailable`: no replaced binary was reported, a
  restart is already running, the Daemon was not started by aoe, or the
  reported binary is gone. A gone binary also clears the report.
- `500` with `daemon_restart_failed`: the restart could not be spawned. The
  report is kept.

A restart that refuses before stopping the Daemon leaves it running with the
report kept and `restart_failure` set.

`GET /api/about` carries `replaced_binary` once a CLI reported a newer binary,
and `null` before. It has:

- `report_id`, which changes when a different binary is reported or the reported
  file is rebuilt in place. Ids do not repeat across Daemon restarts.
- `exe`, the reported binary's path, left out on a read-only Daemon.
- The reported `app_version`, `build_version` and `schema_version`, and the
  Daemon's `daemon_build_version` and `daemon_schema_version`.
- `restarting`, true while a restart runs.
- `restart_failure`, the exit status of the last restart that refused, or
  `null`. The log file has its reason unless `[logging].output` is `"stdout"`.
- `can_restart`, which is false on a read-only Daemon, on one aoe did not start,
  while a restart runs, and once the reported binary is gone or changed on disk.
  A Client offers the restart only when `can_restart` is true.

## POST /api/sessions/restart-all

Restarts the eligible Terminal sessions in one profile. Omit `profile` to use
the Daemon default. The request requires `aoe-runtime-epoch`. It accepts a
`parallel` cap clamped to 1–16 and an optional terminal `size`. An optional
`caller` with `context` (`TMUX`) and `pane` (`TMUX_PANE`) is accepted only from
a local Unix socket peer and validated on the Daemon's tmux server. The
calling agent session is excluded. A caller on a different tmux server is
refused. Read-only and CityHall Daemons refuse the lot.

The Daemon admits one lot at a time, bounds each `on_launch` hook to 30
seconds, and returns a receipt with one outcome per selected target. A hook
timeout fails that target without starting a replacement pane.
Disconnecting does not cancel the accepted lot. A confirmed restart refers
to the published launch generation and a live pane. A failed target can report
a [managed-resume cause](#native-mutation-completion) as its code.
A session changed before admission is skipped.
A target refused because its lifecycle is busy has a definite failure, not
an unconfirmed result. A lost receipt is not evidence that no sessions
restarted. Inspect the same Daemon and profile before issuing another restart.

## POST /api/sessions/import/plan and /apply

`aoe session import` uses both, on the Daemon's Unix socket only. The plan lists
what can be imported and changes nothing:

- `candidates`: one `{session_id, title, cwd}` per session. `title` can be `null`.
- `already_imported` and `missing_cwd`: how many sessions were left out because
  AoE has them, or because their directory is gone.
- `limit`: the largest number of candidates, when there were more, else `null`.
- `partial_from`: the display name of the plugin that listed the sessions, when
  it returned only part of its list, else `null`.
- `plan_id`: sent when `prepare_apply` was true and there are candidates, else
  `null`. Post it as `{"plan_id": "..."}` to apply.

Apply lists the sessions again and imports the candidates that are still offered:

- `created_ids`: the new AoE sessions.
- `skipped_paths`: directories that are gone or being deleted.
- `unlisted`: how many candidates the new list no longer offers. They are not
  imported.
- `launch_selection`: the sessions to start, or `null` when there is nothing to start: the plan asked for no launch or for structured sessions, nothing was imported, or `reconciliation_required` is true.
- `reconciliation_required`: true when the import was saved but the Daemon could
  not take it over yet.

Both endpoints return `503` with `AoE-Error-Code: maintenance_unavailable` when
native-session listing fails or its provider or store changes during validation.
Nothing is imported. Retry the command; a failed provider call is not an empty
list and does not fall back to AoE's on-disk listing.

## POST /api/sessions/archive-unused

Archives the unused sessions in `{"ids": [...]}` and stops what runs in them. The Daemon checks each one
again right before. Returns `{"archived": [...], "failed": [...], "automatic": false}`. `failed` has those
that aren't archived, or not known to be; a session that is gone, or no longer unused, is in neither list.
`automatic` is true when the Daemon archives unused sessions by itself.
Read-only and CityHall Daemons refuse with `403`.

## POST /api/acp/prune/plan and /api/acp/prune/apply

Deletes old structured view history on request, behind `aoe acp prune`. Both take
`{"before_ms"}`, a required integer: milliseconds since the Unix epoch, not in the
future. Both require `aoe-runtime-epoch` and are only for the Daemon's owner on its local Unix socket. CityHall Daemons
refuse both. A read-only Daemon answers `plan` and refuses `apply`.

`plan` returns `{events, sessions, store_bytes, unused_bytes}`. `events` is
approximate and `unused_bytes` is what shrinking the file could give back. `apply`
deletes the events recorded before `before_ms`, in every profile, then shrinks the
file. Each session keeps its last two turns and at least its last 1,000 events; a
session AoE never ran a turn in keeps everything. It returns `{events, sessions,
bytes_before, bytes_after, result}`, where `result` is `shrunk`, `not_shrunk` or
`delete_failed`.
Disconnecting does not cancel it. A lost reply means the result is unknown, and
sending the request again is safe.

## POST /api/sessions/{id}/restart

Explicitly relaunch a session, including a running agent. Unlike `/start`, which
leaves an already-running session alone, `/restart` performs the restart lifecycle.
Optional `profile`, `tool`, `command_override`, and `extra_args` replace the
authoritative launch settings within the daemon's admitted operation. Omitted
settings remain unchanged; a refused operation does not persist these edits.
Structured sessions replace their ACP worker without creating a tmux session.
The outgoing worker must exit before its replacement is admitted.

`expected_terminal_profile` guards a plain restart: the request must carry
`aoe-runtime-epoch`, and the session must still be a Terminal session in that
source profile. A worker Session has no terminal surface, so a guarded restart
refuses it with `400` and `aoe-error-code: surface_unavailable` without changing
the session. The guard does not move the session.

A previous resume failure can refuse restart with `409 managed_resume_refused`
and cause `previous_probe_failed` or `previous_probe_failed_in_sandbox_transcript`;
see [session recovery policy](guides/session-resume.md#pinning-or-resetting-a-conversation).

```json
{ "command_override": "my-agent", "extra_args": "--verbose", "unsnooze": true }
```

The response includes the session and an `outcome` containing
`lifecycle_generation`, `profile`, and the prepared terminal `target` (`null` for
structured sessions). The receipt cursor is carried in `aoe-runtime-epoch` and
`aoe-runtime-revision` response headers, not in the JSON body. Native clients
attach only after applying a snapshot at or beyond that receipt in the same
epoch, with matching lifecycle generation, profile, and live terminal identity.
A successful terminal restart can still have canonical status `Starting`.
Clients must not wait for `Idle` as an additional attachment grant.

An unproved terminal launch or readiness check can return HTTP `409` with
`aoe-error-code: launch_indeterminate` and a finite `cause`: `command_timed_out`,
`observation_failed`, `stabilization_expired`, `ownership_unproven`, or
`non_exclusive_pane`. For `non_exclusive_pane`, inspect the extra panes or linked
window. Use Stop, then Start if you intend to stop the session. A refusal is
not a ready target or a confirmed Agent exit. The response retains a mutation
receipt when launch state was committed; no wake message or pending send is
delivered. Clients validate any committed receipt before classifying this refusal,
without requiring a response body. See
[Native Session Resume](guides/session-resume.md#pinning-or-resetting-a-conversation)
for preservation and inspection guidance.

An explicit recovery uses the current row's `expected` selection witness:

```json
{ "recovery": { "action": "same", "expected": "<current opaque value>" } }
```

`action` is `same` or `fresh`. This cannot also change execution settings or
send a nonempty wake message. The server rechecks the current selection and
admission before committing; an unknown, withdrawn or changed selection refuses
without substituting Fresh. `expected` is only a concurrency witness, not Native
identity or authority. Do not decode it or construct it from a saved ID.

Same preserves the exact qualified target and sends no previous input. Fresh
abandons pending AoE input and attachments without replay and retains native
and transcript history. Omitting AoE restore flags cannot prevent an undeclared
wrapper from restoring its own history. The
[canonical recovery workflow](guides/session-resume.md#diagnosing-and-recovering-an-existing-session)
describes CLI and interactive consent.

## GET and PUT /api/sessions/{id}/file

GET accepts `?path=<relative-or-absolute-path>` and returns `content`, `is_binary`, `truncated`, `version`, `edit_disabled_reason`, and `tree_path`: the file's path from the session root with symlinks resolved, as the [Files tree](#apisessionsidfiles) names it, or null outside that root. Add `editing=true` to request a version and edit-eligibility checks. `version_only=true` requests those checks without the content payload or an atomic-exchange probe. Reads may include out-of-project files proven by the Session's transcript; that provenance never grants writes. `version_only` polls may be served from a short-lived server cache, while PUT always rechecks content and Sandbox policy.

PUT accepts `{ "path", "version", "content" }` for an existing project UTF-8 text file up to 5 MB. Send the opened GET version. A successful verified atomic exchange returns 204.

- The server rechecks the opened version before exchanging the complete stage with the target, then verifies the displaced file's full version against the original canonical path. Conflicts return 409 and retain the browser draft.
- If the displaced version changed, the server checks that the target is still its staged inode before undoing the exchange. If another writer intervenes, displaced versions that cannot be safely removed are retained beside the file as `<filename>.aoe-conflict[.N]`, without replacing an existing recovery file. Unverified `.aoe-copy-*` staging entries can also remain; inspect recovery files before deleting them.
- Filesystems without atomic exchange support are read-only in the editor, with an `edit_disabled_reason`; PUT returns 403. Support is probed with scratch files when opening the editor, never the real target. Successful probes are cached per filesystem for the process lifetime; polls and save checks do not probe. After a successful probe on the same filesystem, a writable file in a read-only directory opens as editable; its save fails with 500 and keeps the draft. There is no optimistic-rename fallback.
- A writer holding an old open file handle can still write after final verification. Path-level exchange does not cover that case.
- A failure after publication, such as a directory-sync error, returns 500 with an uncertain-save message. The write may already be applied; check the disk file before retrying.

Read-only and CityHall modes return 403, and archived or trashed sessions return 409 `session_archived` or `session_trashed`. Escaping paths, binary files, git data (as [the Files tree](#apisessionsidfiles) defines it), and unverified or separate Sandbox volumes cannot be edited. The browser's opt-in setting and workflow are described in [Editing project files](guides/web/dashboard.md#editing-project-files).

## /api/sessions/{id}/files

The dashboard's Files tree. Every path is relative to the session's project directory, and none may be absolute or contain `..`. Unlike `/file`, the transcript never widens what these routes reach.

- `GET ?path=<folder>` lists one folder (`""` for the root) as `{ "entries": [{ "name", "kind": "dir" | "file" | "symlink" }], "truncated" }`, folders first and capped at 5,000 entries. Hidden and ignored entries are included; names that are not valid UTF-8 are left out.
- `POST { "path", "kind": "file" | "dir" }` creates an empty file or folder and returns 201. An existing entry returns 409.
- `POST /files/move { "from", "to" }` renames or moves an entry without replacing an existing target (409) and returns 204. Moving a folder into itself returns 400.
- `DELETE ?path=<entry>&kind=dir|file|symlink` deletes a file, a symlink (not its target) or a folder with its contents, and returns 204. `kind` is the entry the user confirmed, as the listing reported it; when the entry is now of another kind, the delete returns 409 and keeps it. A folder delete can fail after removing part of the folder; its error message says so.

An empty write path, which names the session root, returns 400. Writes return 403 for:

- a workspace's repo folders and the folders holding them;
- git data: a path with a `.git` component in any letter case, a path inside a git directory (any folder holding `HEAD` with `objects` and `refs`, such as a `.bare` layout, or with `commondir`, as a linked worktree's admin folder has), and a folder that is or holds a git directory or a `.git` file anywhere below it, such as a nested clone or another session's worktree;
- Sandbox folders the container does not share, folders holding a separate Sandbox mount, and a new name the Sandbox mounts separately.

Folders are opened without following symlinks and checked through the opened handles. A missing parent folder or entry returns 404, and a write returns 409 when a folder on its path changed between the checks and the change. Archived and trashed sessions return 409 `session_archived` or `session_trashed`, as `PUT /file` does. Read-only and CityHall modes return 403; CityHall also refuses the listing.

## GET /api/sessions/{id}/diff/files and /diff/file

Both take `?scope=` for what the working tree is compared against: `branch` (the default) is the merge-base with the session's diff base branch, and `uncommitted` is HEAD. Any other value is a `400`. `/diff/file` also takes `?path=` and, for a workspace session, `?repo=`.

## POST /api/sessions/{id}/send

Type a message into the agent and press Enter, the same way the TUI's
send-message dialog and the `aoe send` CLI do. Honors the per-agent
paste-burst delay (e.g. Codex needs ~150 ms between text and Enter so
its burst-detection window expires before Enter arrives).

**Request body** (JSON)

```json
{ "message": "review the diff and pick the smallest fix" }
```

Before delivery, the HTTP endpoint removes bracketed-paste delimiters and remaining ESC bytes, then removes only trailing CR/LF characters. Internal line breaks, spaces, and tabs remain. The terminal transport adapts pasted LF to CR and adds a final Enter. An empty or whitespace-only result is rejected.

**Responses**

| Status | Body | When |
| --- | --- | --- |
| `200` | `{"sent": true}` | Keys delivered to the tmux pane |
| `400` | `{"error": "message_empty"}` | `message` is empty or whitespace-only |
| `400` | `{"error": "surface_unavailable", "message": "..."}` | Session is structured-view/ACP mode and has no tmux pane |
| `403` | `{"error": "read_only"}` | Server is in read-only mode |
| `404` | `{"error": "not_found"}` | No session with that id |
| `409` | `{"error": "session_not_running"}` | Session exists but the tmux pane is gone |
| `409` | `{"error": "resume_failed", "message": "...", "resume_session_id": "..."}` | Auto-revive attempted the stored conversation, but the pane exited during the probe. The ID, binding, and durable failure marker are preserved. The exit does not prove that native history was missing or never loaded. |
| `409` | `{"error": "managed_resume_refused", "message": "..."}` | A retained failed probe prevents revival. No new native invocation occurs, and no input is sent to another conversation. |
| `409` | `{"error": "restored_shell_collision", "message": "..."}` | Automatic recovery could not safely free the managed tmux name. No input was sent. |
| `409` | `{"error": "session_transient", "status": "..."}` | Session is mid-lifecycle and cannot accept input yet |
| `409` | `{"error": "input_line_busy", "message": "..."}` | Claude Code's or Antigravity CLI's input box held text a person typed and had not sent for the whole 3 s wait, so nothing was typed. See below. |
| `409` | `{"error": "input_line_unreadable", "message": "..."}` | The agent has an input-line rule but AoE could not read its input box, so nothing was typed. Retry once it can be read. |
| `409` | `{"error": "agent_blocked", "message": "..."}` | The agent's plugin integration declares a blocked marker and its screen matched one, so nothing was typed. Answer the dialog in the terminal, then send the prompt. |
| `409` | `{"error": "agent_folder_not_trusted" \| "agent_folder_trust_refused" \| "agent_bypass_not_accepted", "message": "..."}` | Claude Code is asking whether to trust the folder or to accept Bypass Permissions mode, so nothing was typed. Answer it in the terminal, then send the prompt. |
| `409` | `{"error": "session_archived" \| "session_trashed", "message": "..."}` | Session is archived or trashed, even with a live pane or `revive: false`; unarchive or restore it first. `/start`, `/ensure`, `/container-terminal` and structured-view prompts refuse the same way. |
| `409` | `{"error": "sandbox_login_required", "message", "tool", "profile"?, "command"?}` | Reviving a sandbox needs the sandbox login of its agent (`sandbox.shared_credential = "separate_login"`); `tool` is the one to log in. `profile` is the profile the session runs under (pass it as `-p <profile>`, or in the login request's `profile`); `command` only when the session runs its own command for the tool and `aoe sandbox login --tool <tool>` alone would log in another file than the launch waits for (pass it as `--command <command>`). Terminal sessions have no queue, so the message is not kept; send it again after `aoe sandbox login --tool <tool>` |
| `500` | `{"error": "tmux_error"}` or `{"error": "internal"}` | Unexpected failure (logged server-side) |

After a failed resume probe, default start or restart, automatic recovery (including `/ensure`), and send-driven revival preserve the conversation rather than implicitly starting fresh. Retrying the same history requires a qualified identity assertion, except for manual retry of a persistent pin. Manual start or restart can honor `session.auto_resume_on_restart = false`; that setting does not authorize an automatic wake or send to substitute a fresh conversation. Choosing fresh does not replay a blocked message. See [session recovery policy](guides/session-resume.md#pinning-or-resetting-a-conversation).

A structured-view prompt (`POST /api/sessions/{id}/acp/prompt`) that would revive a sandbox needing the login answers `409` with `{"error": "sandbox_login_required", "message", "tool", "profile"?, "command"?, "queued_id"}` instead (`profile` and `command` as in the `409` above): the prompt is kept in the session's queue under `queued_id` and delivered after the login, so do not send it again. The session also shows the instruction as its startup error until the login exists.

If the session's `host_hooks.before_start` hook fails while that launch is admitted, the prompt is kept the same way and the answer is `502` with `{"error": "before_start_hook_failed", "message", "queued_id"}`. Nothing is held: the next launch that works delivers the queue. `message` is fixed text and never carries the hook's command or output.

`/start`, `/ensure`, `/restart`, `/recreate-container` and `/acp/spawn` refuse a launch that needs the login the same way (`409` `sandbox_login_required`, or `502` `before_start_hook_failed`), without `queued_id`. A restart or recreate is refused before the running agent is stopped or its container is discarded. With Apple Container, which cannot run the login helper, they answer `409` `{"error": "sandbox_login_unsupported", "message"}` instead, and nothing is held. Any other launch (a prompt that revives the session, the reconciler, a terminal send) reports the same message as a launch error, such as the session's startup error, whose `cause` is `{"kind": "sandbox_login_unsupported"}`.

While [`sandbox.required`](guides/sandbox.md#requiring-a-sandbox) is on, creating a session without a sandbox answers `409` `{"error": "sandbox_required", "message"}`, and so do the endpoints above, the view, agent and provider switches when they would launch an existing host session, a project attachment or session edit that would restart one, and a structured-view prompt, `POST /queue` message or scheduled-prompt change other than `cancel` for one whose agent isn't running or can't be reached. The message is not kept. A `config.toml` that cannot be read refuses those messages with `409` `sandbox_config_unreadable` instead, since it may hold the setting. Nothing is stopped or changed, unless the setting is turned on while the request is running. `POST /api/sessions` treats an omitted `sandbox` as `false`, so it needs `"sandbox": true`, except for a Structured view fork of a sandboxed session, which follows its source.

A message typed after a person's unsent text would merge with it and be
submitted together, so the send first waits up to 3 seconds for Claude Code's
or Antigravity CLI's input box to clear, then refuses with `input_line_busy`. If a declared
input-line rule cannot read the box, the send refuses with `input_line_unreadable` unless a
readable empty box is established within the wait. A recognized dialog on any
readable capture still refuses immediately; an agent without an input-line rule
and with a dialog check still refuses an unreadable screen. A box showing only
Claude Code's dimmed suggestion counts as empty, including when the cursor
highlights its first letter. Typing replaces the suggestion,
so even one typed character is a draft. Other agents, text in a
colour the check cannot place, and a box not drawn in the agent's usual
layout are typed into as before. The light theme's
suggestion styling has not been measured, so there it can only fail open.
MCP `send` refuses a draft at once with the same code, and the TUI's send
dialog refuses it without waiting. A plugin agent integration that declares
`launch.blocked_markers` is likewise refused with `agent_blocked`, without
waiting, when its screen matches one of them.

Concurrent POSTs to the same `id` are serialized server-side, so two
orchestrators racing on the same session won't interleave keystrokes
inside the pane. Concurrent POSTs to *different* ids run in parallel.

**Example**

```bash
curl -sS -X POST \
  -H "Authorization: Bearer $AOE_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"message":"summarize the failing test"}' \
  "http://localhost:8080/api/sessions/abc123/send"
```

### Restored shells on Start, Ensure Agent and Send

With tmux 3.4 or later, the Daemon can rename a detached session whose only
pane has a shell in the foreground, then continue normal conversation resume
and readiness checks. The shell keeps its process, background jobs and scrollback.
A stored command with literal environment assignments before the agent's own
bare executable can qualify. This environment-prefix rule does not apply to
launchers, shell expressions, or assignments that change executable lookup.
Send with `revive: false` does not request recovery.

Sandboxed sessions are excluded. An idle host shell cannot prove that the
agent inside a running container exited. Launching again could start a second
agent in the same container.

On `409` with `aoe-error-code: restored_shell_collision`, ask the user to
inspect the pane before choosing Restart. Never restart automatically.

## GET /api/sessions/{id}/output

Snapshot of the session's tmux pane. Use this after `send` to read
what the agent printed back, or as a polling read-only view.

**Query parameters**

| Name | Default | Notes |
| --- | --- | --- |
| `lines` | `200` | Number of trailing lines to capture. Clamped to `1..=2000`. |
| `format` | `text` | `text` strips ANSI escape sequences. `ansi` returns the raw pane bytes (use this if your client renders color). |

**Responses**

| Status | Body | When |
| --- | --- | --- |
| `200` | `{"id": "...", "lines": N, "format": "text", "content": "..."}` | Pane captured |
| `400` | `{"error": "format_invalid", "allowed": ["text", "ansi"]}` | `format` was something other than `text` or `ansi` |
| `404` | `{"error": "not_found"}` | No session with that id |
| `409` | `{"error": "session_not_running"}` | Session exists but the tmux pane is gone |
| `500` | `{"error": "tmux_error"}` or `{"error": "internal"}` | Unexpected failure |

`output` does not require write access, so it works under
`--read-only`.

**Example**

```bash
curl -sS \
  -H "Authorization: Bearer $AOE_TOKEN" \
  "http://localhost:8080/api/sessions/abc123/output?lines=80&format=text"
```

## GET /api/sessions/{id}/surfaces

What this Session's runtime can serve each Client, so a Client attaches to a
surface that exists instead of inferring one from the view. Every value comes
from the runtime, the agent's `[[agent_integrations]]` declaration and the
session's configuration, and the read touches no instance directory.

**Response fields**

| Field | Notes |
| --- | --- |
| `runtime` | `pane` or `worker`. One of them owns the agent process. |
| `terminal` | `{keys, live_send, attachment}` on a `pane` runtime, and `null` on a `worker` runtime, whose agent is a piped adapter with no terminal. |
| `structured` | `{transcript, prompt, plan, approvals, keys}`. |

`terminal.keys` is true because raw keys reach the agent's own program.
`live_send` and `attachment` are `single` and `many` today: they are constants
until the attachment record exists, which is a later change.

`structured.transcript` is `worker` on a `worker` runtime, `plugin` on a `pane`
runtime whose agent integration declares `session.transcript.provide`, and
`none` where nothing feeds one. `prompt` and `plan` name `worker` where the
Daemon's event log and ACP dispatch carry them, and `none` where nothing does.
`approvals` is `control` on a `worker` runtime, `plugin` on a `pane` runtime
whose agent integration declares `replies = true`, and `none` where nothing
answers one. A `plugin` approval is published on the Session row's
`pending_approvals` under a nonce, and answered with
`POST /api/sessions/{id}/acp/approvals/{nonce}`: the Daemon writes the plugin's
reply file and sends its declared keys into the pane. That answer is `204` when
the reply is published and the plugin's wake keys reach the pane, `404` with `pending_target_gone` when nothing is pending
under the nonce, `409` when the prompt cannot take that answer or the Session
is archived or trashed (`session_archived`, `session_trashed`), and `503` when
the plugin's report cannot be read, which writes nothing and can be retried.
A prompt takes one answer: the Daemon records the decision it published and
refuses a second one under the same nonce with `409 approval_refused`, naming the
decision already taken, so two attached Clients cannot replace each other's reply
before the provider reads it. That record is kept in the app directory
(`pane_approvals.json`), so a Daemon restart while the provider still awaits its
reply keeps the accepted decision instead of taking the opposite one; if saving
that record failed, a restarted Daemon recovers the choice from the durable reply
before admitting another answer. Delivery is acknowledged when the plugin's report stops naming the
prompt, not when the wake keys reach the pane. While the report still names the
prompt, the Session row keeps publishing it with `accepted_decision` set to the
accepted decision and `retry` true, so a Client offers a retry for that choice
only. Repeating the accepted choice publishes a fresh reply with a new response
id and sends the keys again, so a provider that rejected an earlier delivery can
accept the retry. A delivery that fails answers `503 approval_wake_failed`: the
decision stands, and repeating the same decision retries it without accepting a
different one. Once the report stops naming the prompt, the row stops publishing
the approval.
`keys` is false, because a structured surface carries no raw keys.

**Responses**

| Status | Body | When |
| --- | --- | --- |
| `200` | the document above | Session found |
| `403` | CityHall refusal | CityHall mode, and the id is not a structured Session; this includes an id that matches no Session |
| `404` | `{"error": "not_found", "message": "Session not found"}` with `AoE-Error-Code: session_not_found` | Outside CityHall mode, and no session has that id |

`surfaces` does not require write access, so it works under `--read-only`.

**Example**

```bash
curl -sS \
  -H "Authorization: Bearer $AOE_TOKEN" \
  "http://localhost:8080/api/sessions/abc123/surfaces"
```

## GET /api/sessions/{id}/acp/replay?view=retained

Read durable ACP history without starting a worker or preparing a pane. Missing
events remain missing; this endpoint does not import native agent histories.

Retained responses include an opaque `history_identity` for that session's stored
content. The identity changes on inserts, replacements, deletion, and backfill,
even when sequence bounds stay unchanged. Unrelated sessions do not change it.

For a consistent multi-page read, pass the first page's `history_identity` on
subsequent requests, alongside the usual `since`, `before`, and `limit` parameters.
Each page binds its events, coverage, and identity to one database snapshot.
A mismatched identity returns `409`: discard the staged pages and restart the
read. Keep the previous complete transcript visible if the replacement read fails.

Raw retained pages preserve the scanned rows and cursor; backward pages need not
start at a turn boundary. Keep reducer state across forward retained pages.
Ordinary backward replay, including `view=rows`, still trims a leading partial
turn when older rows remain.

## Native session freshness and disconnection

The Daemon owns native session status. The experimental TUI consumes its
published snapshots and does not run a second local status poller.
Status sampling starts at 500 ms while a native stream has subscribers,
and runs every two seconds otherwise. Consecutive slow sampling ticks (over
200 ms of sampling work, excluding session-store load and reload-gate waits)
back the subscribed period up toward a 1,500 ms cap and decay back to 500 ms
once sampling drops to 120 ms or below. Under healthy local filesystem and
tmux conditions, the steady-state target is an observed status change within
two seconds in the TUI. Under sustained slow sampling, the 1,500 ms cap plus
sampling duration can exceed that target. This target excludes startup grace
and does not bound stalled filesystem or tmux operations.

For a committed launch, the Daemon retains `Starting` for up to three
seconds from persisted pane creation time. Active lifecycle reservations
retain their separate ownership timeout. Missing or future-dated pane
births do not extend presentation grace.

After connection loss, the TUI hides session rows and refuses local
mutation or input fallback until explicit reconnection supplies a fresh
snapshot. Retained state serves reconciliation fences, not stale display.
An independent native tmux client attached before connection loss remains
attached; stopping the Daemon does not revoke that client's tmux access.

## Native mutation completion

Each receipt belongs to its original HTTP request. The TUI routes that response
through the command's dedicated oneshot channel and permits only one pending
mutation per session row; concurrent creations retain separate caller tokens.
The epoch/revision cursor is a snapshot-application fence, not a request identifier.
A snapshot alone cannot settle a command whose HTTP response has not arrived.

The TUI settles a mutation only after applying a same-epoch snapshot at
or beyond its receipt. If profile storage cannot be loaded, the TUI retains the
unapplied snapshot and creation receipt and retries the load without resubmitting
the mutation or rerunning creation hooks.

Cancelling an attachment or input continuation does not revoke daemon authority.
A confirmed mutation still settles behind its receipt, but no cancelled input or
attachment is delivered. Genuine authority loss or an unknown outcome remains
blocked until reconciled. For a lost last-used or read stamp the TUI only stops
waiting and blocks nothing; a stamp the daemon already committed stays. An
attachment that waited behind the stamp is refused, not sent later.

A failed launch can still commit a lifecycle generation. The finite
`aoe-error-code` values `start_failed`, `resume_failed`, `launch_indeterminate`, and
`managed_resume_refused`, with valid same-epoch runtime receipt headers,
acknowledge that preparation commit, not a successful
launch. Clients must apply its snapshot before retrying. A later send or target
probe failure can likewise retain a preparation cursor; it does not acknowledge
message delivery. Transport loss, local request-task failure, or malformed
mutation receipts remain unknown; effect-free daemon refusals do not acknowledge
a commit.

A `launch_indeterminate` response with a valid committed receipt is a known
refusal, not an unknown RPC outcome. It stays fenced until its snapshot is
applied. The TUI then displays the refusal without quarantining the row or
automatically attaching, sending, or replaying input; a new operation requires
explicit user submission. Readiness itself remains unconfirmed.

`409 managed_resume_refused` preserves the managed conversation. Its finite
`aoe-managed-resume-cause` header supplies an application-owned recovery reason.
`previous_probe_failed` identifies a retained failed target that was not retried.
`previous_probe_failed_in_sandbox_transcript` identifies the same refusal for a
sandboxed Pi or OMP transcript that cannot be rebound through AoE.
`automatic_resume_disabled` identifies automatic recovery refused because
`session.auto_resume_on_restart` is off.
When `unsupported_managed_arguments` comes from a native session selector, the
`aoe-managed-resume-argument` header names it, never its value, and the recovery
message says to remove it. A missing, unknown, or repeated argument header keeps
the general message for that cause.
The `omp_transcript_binding_required` cause identifies an absent OMP conversation
binding or exact transcript path. `pi_transcript_binding_required` identifies
the refusal when a matching Pi binding lacks the required transcript path
after permitted discovery. Neither cause identifies a missing file on disk or
another failed attestation. `codex_conversation_unverified` identifies a Codex
context AoE cannot attest whose conversation could not be verified from its
local rollout either. `fork_parent_missing` identifies a fork with no
conversation of its own whose parent conversation is gone. Missing, unknown, or ambiguous cause metadata keeps
the refusal generic; native clients do not read response bodies to derive that
reason. See
[managed resume recovery](guides/session-resume.md#common-managed-resume-and-fork-refusals).

Sandbox preparation failures use `409 sandbox_migration_deferred` or
`500 sandbox_migration_failed`, with the finite code header and canonical receipt.
Clients apply that snapshot before offering an explicit retry. These known
failures do not quarantine mutation authority. Missing or invalid receipt headers
remain an unknown outcome. Public messages omit migration paths and underlying
filesystem errors. Daemon logs retain the full cause and session ID.

A failed purge can commit a retained-row failure marker. `409 purge_failed`
includes the finite code header and its canonical receipt; clients wait for that
snapshot before retrying or escalating. Unlike an unknown outcome, this committed
cleanup failure does not require an operator to resolve mutation authority.

With an active local daemon, CLI profile renames and deletions go through its
namespace epoch. Deleting its served profile returns `409 served_profile` and
preserves the profile; renaming it retargets the live identity. A daemon refusal
never falls back to editing the profile directory directly.
Retained purge owners also refuse rename or delete with `409 pending_purge`.
This includes supported `sessions.json` or `groups.json` file aliases sharing
the retained owner's physical registry, even when the owner uses another profile name.
Complete purge recovery before retrying; this busy refusal does not degrade runtime health.

Purge refuses unresolved runner ownership before committing deletion. The row
and its resources remain available for repair and retry.

Delete, purge and restore share one Busy contract. Busy means another lifecycle
operation holds the session, nothing changed, and the caller may retry once it
finishes. It is not `KeptRestored` (restored mid-purge), already gone, or a
cleanup failure. Over HTTP it is `409` with the `lifecycle_locked` code header
and `{"error":"lifecycle_busy","operation":"<holder>"}`; a selection that
changed after it was made is `409` with its own `lifecycle_superseded` code
header; it may already be partly processed, so refresh and check before retrying. A batch delete that skips Busy sessions lists them under `busy` and
reports `partial`; when nothing else completed it answers `409 lifecycle_busy`.
`aoe rm --purge` and `aoe session restore` exit non-zero for Busy. `aoe session
empty-trash` purges the rest, lists each skipped session on stderr, then exits
non-zero.

`POST /api/sessions/empty-trash` with `{"profile"}` is the bulk purge behind it: the
daemon selects the profile's trashed rows, purges each with its configured cleanup,
and returns per-session outcomes plus `failures` (`lifecycle_busy`, `superseded`,
`purge_failed`).

Selected-trash actions include `expected_trashed_at`, `expected_generation` and
`expected_trash_lifecycle_id`. The durable identity distinguishes restore/retrash
even when timestamps coincide.
`force_failed` permits escalation only after a recorded failure for that exact
selection. `drop_failed` removes the row only after a forced failure for the same
selection; it retains worktree files. Restore or a new lifecycle generation
invalidates the failure marker.

## POST /api/sessions/{id}/trash

Move a session to Trash. Optional JSON fields:

| Field | Default | Meaning |
| --- | --- | --- |
| `kill_pane` | `true` | Stop the session's terminal panes during the transition. |
| `expected_generation` | omitted | Require the selected session's `lifecycle_generation`; a mismatch returns `409 lifecycle_superseded` without mutation. |
| `expected_profile` | omitted | Require the selected profile as well as the generation; a mismatch returns `409 lifecycle_superseded` without mutation. |

Repeating a completed request for an already-trashed session succeeds without
repeating teardown or relocation. A fresh lifecycle reservation returns
`409 lifecycle_locked` rather than acknowledging an unfinished transition.
Generation preconditions are checked before the already-trashed state.
Restore and Purge return `409 trash_incomplete` while a Trash outcome remains
unconfirmed. Retry `POST /api/sessions/{id}/trash`, or use `aoe rm <id>`, before
another lifecycle action.
For an unfinished Trash transition, `aoe rm <id>` retries Trash even when
`session.delete_to_trash` is disabled. `--purge` never performs this recovery.
A terminal teardown or relocation failure leaves the session in Trash without
preventing explicit Restore or Purge. A retry also settles the transition when
all known worktree paths are proven absent. Unverified existing paths, unknown
original locations, and filesystem lookup errors keep the transition protected.

Unfinished Trash exposes Retry and read-only inspection, not record-only removal.
Retry retains existing lifecycle, native ownership, and filesystem checks. An
unverified checkout stays visible in Trash until those checks can settle it.
UI requests capture their original profile, generation, and runtime epoch;
replacement state requires fresh consent.


## PATCH /api/sessions/{id}/mcp-access

Set the session's own `mcp.access` layer, which decides how far its `aoe` tools reach (see the [session credential](#mcp-server) scope). JSON field:

| Field | Meaning |
| --- | --- |
| `mcp_access` | `inherit`, `tree`, `profile` or `full`. `inherit` defers to the session's project, profile and the global setting. |

The session response carries the stored value as `mcp_access`, omitted while it is `inherit`. On a login-gated server the write needs a recent passphrase, like every other write of that setting (`403 elevation_required`); the TUI and CLI reach the daemon with owner authority and need none. The same change is the MCP tool `set_mcp_access`, limited for a session credential to what its own level reaches and covers.

## POST /api/sessions/{id}/access-request

Answer what the session asked for through `request_access`, `request_link`, `request_adopt` or `find_session`; the session response carries it as `access_request` (`kind` `escalate` with `level`, `link` with `peer`, `adopt` with `child`, or `find` with `keywords`, plus `reason` and `created_at`) while it waits. JSON fields:

| Field | Default | Meaning |
| --- | --- | --- |
| `request_id` | required | The `id` of the `access_request` shown. A request the session replaced meanwhile is refused with `409 request_changed`. |
| `accept` | required | `true` applies the request, `false` drops it. |
| `level` | the asked level | For an escalation: grant this level instead, at most the asked one and never `inherit`. |

Accepting an escalation stores the level as the session's own `mcp.access`; accepting a link stores it on both sessions (`mcp_links`), and refuses with `409 link_unavailable` when either is trashed, archived, sandboxed or in another profile. Accepting needs a recent passphrase on a login-gated server (`403 elevation_required`); denying does not. `404` when nothing is pending or the session is trashed or archived. Writing the session's `mcp.access` by any route settles a pending escalation that level covers as accepted; a link, adoption, search or wider escalation stays pending.

## POST /api/sessions/{id}/plugin-prompts/{prompt_id}

Answer a plugin prompt: what a plugin's MCP tool asked the session's user from inside a tool call ([plugin API](plugin-api.md#asking-the-user-from-a-tool-call-api_version--53)). The session response lists open ones as `plugin_prompts`, oldest first, each `{id, plugin_id, plugin_name, tool, title, summary?, details?, verbatim?, sessions?, created_at, expires_at}`; every text field is plugin text, so render it as plain text. The JSON body is `{ "accept": bool }`. The Daemon only passes the answer to the plugin, which applies an allowed request itself. Allowing needs a recent passphrase on a login-gated server (`403 elevation_required`); denying does not. `404` when the prompt has already ended (answered, timed out or withdrawn) or the session is trashed or archived.

## DELETE /api/sessions/{id}/mcp-links/{peer}

End the link between two sessions, from either side. It only narrows reach, so it needs no passphrase.

## PATCH /api/sessions/{id}

Edit a Session's `title`, `group` (empty string to ungroup), or `profile`. Omitted fields are left unchanged. For a tied worktree, `rename_branch: true` also renames the branch to match the title. See [Worktree naming](guides/worktrees.md#naming).

If a prompt submission or another operation holds the Session, the Daemon
allows up to 250 ms to retry admission without holding the Profile namespace
between attempts. If the Session is only saving a prompt's receipt, the edit
waits for that save first. If the Session stays busy, it returns `409` with
`AoE-Error-Code: lifecycle_locked`; the edit changes nothing.

When `GET /api/runtime` advertises `cli_rename`, a CLI may send `cli: {"expected_profile":"work","branch":"team/task"}` with the runtime epoch header. `expected_profile` fences the edit to that Profile. Optional `branch` names the exact branch and suppresses a title-derived checkout move. `cli` cannot be combined with `profile`, nor `cli.branch` with `rename_branch`.

A successful response includes the published Session, its runtime cursor headers, and `outcome.warnings`. For a CLI request `outcome.cli` records `old_title` and `title`. It includes `new_branch` if the request renamed the branch and `new_path` only if the request moved the directory. Use the published Session's `project_path` for the recorded path, including when the Daemon recovers a checkout moved outside AoE. Do not retry after an unconfirmed response without inspecting the Session and checkout.

## PATCH /api/sessions/{id}/diff-base

Set or clear the diff base override of a session or one of its workspace repos. JSON fields:

| Field | Default | Meaning |
| --- | --- | --- |
| `base_branch` | `null` | The ref to diff against. `null` or an empty string clears the override. |
| `repo` | omitted | Workspace repo name. Optional for a session without workspace repos or with exactly one; required otherwise. |
| `expected_generation` | omitted | Require the target's `diff_base_generation`; a mismatch returns `409 diff_base_superseded` without mutation. Omitted writes unconditionally. |

Read the override and its generation as `base_branch_override` and `diff_base_generation` in the session response, and in each `workspace_repos` entry. `aoe session show --json` returns the same fields. The generation belongs to the target: the top-level value for a session without workspace repos, the repo's value for a workspace session. It starts at 0 and increases on every accepted write, including a clear and a repeat of the current value, so a client holding a token cannot overwrite a change that was made and reverted. `aoe session set-base --expected-generation <n>` applies the same rule, and both paths bump the same counter. A session in trash refuses the write with `409 session_trashed`.

`GET /api/runtime/set-base-selection` resolves the original `identifier` within
`profile` (the Daemon default if omitted) and selects the optional `repo`. The
request requires the runtime epoch. The response's epoch and revision headers
identify the snapshot used; its body contains only `profile`, `session_id`, `repo`,
and `generation`. An unresolved session or profile returns `422 set_base_selection_refused`.

`aoe session set-base` uses `POST /api/sessions/{id}/diff-base`. This route requires the
runtime epoch, the selected `profile`, the original session `identifier`, and explicit
`selected_repo` and `base_branch` fields. The identifier must still resolve to `{id}`.
Set `selected_repo` to the resolved repo name, or `null` for the session-level
override. A non-null `base_branch` must resolve on the Daemon's target checkout.
Explicit `null` clears without consulting Git.
In a multi-repo workspace, `repo` selects the member and `selected_repo` confirms
the member selected in the snapshot. For example:

```json
{"profile":"main","identifier":"My session","repo":"api","selected_repo":"api","base_branch":"upstream/main","expected_generation":3}
```

Omit `repo` for implicit selection of a single member or a session without a workspace.

The Daemon advertises support as `cli_set_base_selection` in its runtime info. The successful
response carries an epoch and revision plus the committed session ID, title, repo,
override and target generation. Repo selection refusals return `400 set_base_repo_refused`;
an identity mismatch, a selected session that moved to another profile, an implicit
selection that became ambiguous, or a stale generation returns `409 diff_base_superseded`.
Both codes include a typed `reason`. The PATCH route does not validate Git refs.
The POST rejects unknown fields. Its receipt must advance the selected target's
generation, even when `expected_generation` is omitted.

## Explicit structured worker stop

`DELETE /api/sessions/:id/acp` is a durable user stop, not a daemon detach. It commits the native stopped/dormant generation before retiring the captured original worker and returns `204` only after retirement is proven. Generic `POST /api/sessions/:id/stop` uses the same structured-worker stop boundary.

Admitted stop work survives HTTP cancellation; its committed native fence survives daemon reconstruction. Automatic reconciliation does not resume a committed stop. A later explicit spawn, start, restart, backend/provider switch or accepted prompt proves original retirement before consuming only its observed stop generation and token; a newer stop wins. A `no_revive` prompt cannot clear the stop.

A cancelled structured worker start on `POST /api/sessions/{id}/acp/spawn` or
`POST /api/sessions/{id}/acp/restart` returns `409` with `AoE-Error-Code: spawn_cancelled`.
If another restart is already in progress, the code is `restart_in_progress` instead.
Use the status and header, not the diagnostic text, to distinguish these refusals.

A new prompt sent from the dashboard, TUI or CLI to a stopped session (`POST /api/sessions/{id}/acp/prompt` without `no_revive` or a queued prompt id) starts it. If a newer stop wins that start, the answer is `409` with header `aoe-error-code: resume_failed` and a `stop_fenced: ...` body. The prompt is not queued, so do not retry it automatically. Prompts from other origins stay queued behind the stop until an explicit start.

A prompt whose worker does not come up, or is lost, answers `503` with header `aoe-error-code: worker_not_ready` and a body that starts with `worker_not_ready`. The prompt may already be recorded. A transcript row proves only that, not that the agent received it. A resend counts as a new prompt and can be recorded twice; keep the same `prompt_id` so the transcript shows one row. If the worker limit prevents the start, the body starts with `worker_capacity_full` and the header is missing.

A prompt that needed no start, because the worker was running when the Daemon checked, but finds no worker when it is forwarded answers `404` with the body `session has no running structured view` and no `aoe-error-code` header. As with `worker_not_ready`, the prompt may already be recorded; resend it with the same `prompt_id`. A session that does not exist answers `404` with the body `session not found`.

If a write commits but canonical publication fails, the stop remains durable and the response reports an unconfirmed outcome. Unproven retirement remains pending rather than reporting success. Daemon detach, idle shutdown and internal provider teardown do not independently create user-stop intent. Reversible stop preserves native transcript history.

`POST /api/sessions/{id}/acp/stop-worker` selects the exact Worker. The request
requires JSON with `timeout_secs`, a nonnegative integer. It sets the grace
period after SIGTERM before escalation to SIGKILL, not the HTTP timeout. Set
it to `0` to skip the grace period. Set `worker_only: true` to preserve the
Session's pinned sandbox container and any staged ACP restart continuation.
The Session still enters Stopped state. `worker_only` defaults to `false`.
Older Daemons reject requests that include this field before changing state.

Success returns `200` with one of these JSON receipts:

- `{"outcome":"absent","session_id":"…"}`: the Daemon proved no Worker was present and changed nothing.
- `{"outcome":"stopped","session_id":"…","pid":1234}`: the Daemon proved the selected Worker retired.

`409 acp_worker_retirement_pending` confirms a durable stop but not retirement,
even if publishing the new Session state also failed. While the Daemon settles
that Worker, renaming or deleting its Profile waits on that Profile's retirement
guard, not the global namespace. Check the original Worker's state before retrying.

If a Profile rename or delete already holds or is waiting for that guard, a
new exact stop returns `409 lifecycle_locked` before changing anything. When a
retiring Worker uses a linked Session or group data file, renaming or deleting
another Profile can also return `409 lifecycle_locked` until retirement is
proven. These refusals do not block sends to other Profiles.

## Held and scheduled structured prompts

`GET /api/sessions/{id}/acp/scheduled-prompts` lists a session's saved text prompts.
Each row has an `id`, `text` and `due_at` (an RFC 3339 timestamp or `null` for a
message held indefinitely). A row with `delivery_started: true` has an unconfirmed
delivery and requires a manual decision before retrying. Its `delivery_attempt`
identifies the specific handoff being reviewed.

`POST` to the same path changes the list and returns the updated rows. Send
`{"action":"create","id":"…","text":"…","due_at":null}` with a client-minted
ID of 1–80 ASCII letters, digits or hyphens. Repeating a `create` for an
unchanged row with the same ID, text and `due_at` succeeds without adding a row.
A receipt acknowledges any reuse of a settled ID without creating a row.
The Daemon retains the newest 1,000 settled scheduled IDs per session. When
retrying a save with no confirmed response, send the original fields with
`"retry":true`. The Daemon returns `409` without creating a row if it can
no longer find the original row or a receipt.

`edit` takes the same fields as the original `create`. `cancel` and
`send_now` take `action` and `id`. Both `edit` and `send_now` require
`expected_text` and the original `expected_due_at` (`null` for a held
message) to act on the row you saw. `retry_send` also takes the row's
`delivery_attempt`, when present. Both send actions make the prompt eligible
for immediate delivery, wait for an idle session and respect a durable Stop.
`send_now` preserves the priority of an already-due prompt. A send or edit
that conflicts with the current delivery state or attempt answers `409` with
`aoe-error-code: stale_target`.
While [`sandbox.required`](guides/sandbox.md#requiring-a-sandbox) is on, every
action except `cancel` can answer `409` `sandbox_required`, as plain text.
A due message can resume a session after a usage-limit reset even when
automatic replay of interrupted turns is off. After five failed launches for a
scheduled prompt during the same park, the API sets `automatic_wake_paused`
when the session needs a manual start. With automatic replay
enabled, the interrupted turn goes first unless an ordinary prompt queued
after the rate limit supersedes it. Saved text goes to the session's active
agent and provider at delivery time.

Saved prompts live in the session store. Builds that predate the feature can
drop them when rewriting that store. See [Downgrading](upgrading.md#downgrading).

## CLI Terminal session attach

`aoe session attach` requires a local Daemon that advertises
`cli_terminal_attach: true`. `GET /api/sessions/terminal-attach` takes
`identifier` and `profile` (empty for the Daemon's default) and requires the
current `AoE-Runtime-Epoch` header. The Daemon resolves the selector and
returns an epoch-bound target for an existing, running Terminal pane. It
does not start a Session, run launch hooks or attach a tmux client.
`409 attach_selection_busy` means no Session has been selected yet. The
CLI briefly retries only that refusal, on the same Daemon and epoch.
Once a Session is selected, the Daemon tries again for up to one second
while a lock it needs is taken, and checks the Session anew each time. If
the lock stays taken, it answers `409 lifecycle_locked`. The CLI does not
retry that.

The Daemon checks the profile and runtime epoch at admission. The CLI asks
tmux to check the server PID and the session and pane IDs on the admitted
socket in the same command queue as the attach. It never falls back to a
pane or session name. Attach refuses a stopped Session, a dead pane, an
unconfirmed launch, an ambiguous selector, a remote or unreachable Daemon,
and read-only or CityHall mode. It does not read Sessions from disk.
A Terminal Session left running by `archive --no-kill` stays archived.
A live pane can be attached even if its agent has returned to a shell.

Inside tmux, attach switches the selected source session's most recently
active client, including in session groups. If that client has a private
active pane, run attach from outside tmux. Attach refuses when a modal
pane prevents selecting the admitted pane.

Tmux refreshes the session environment, including `SSH_AUTH_SOCK` when
configured, if it can show that `update-environment` contains only literal
names outside `AOE_*`. Patterns, AoE metadata names, and older tmux
versions that cannot display the full list skip the refresh. This protects
the hidden environment used to identify the pane and capture conversations.

This guarantees the exact pane, not a particular process incarnation inside
it. Process birth is checked before the native command. At the handoff,
tmux checks liveness and PID, but cannot distinguish a same-pane respawn
that reuses the same PID. A foreground command change alone does not
replace the pane. The Daemon owns conversation capture; detaching the
client does not stop it.

## CLI Terminal session stop

`aoe session stop` selects a Terminal session in the requested profile, or
the Daemon's default profile if no profile was specified. If `/api/runtime`
does not advertise `cli_terminal_stop: true`, the CLI asks the user to upgrade
the Daemon instead of sending a stop request. Otherwise it sends `POST
/api/sessions/{id}/stop-terminal` with the runtime epoch and
`{"expected_profile": "<profile>"}`. The Daemon refuses a changed epoch,
profile or view. The CLI does not fall back to a local stop or an unguarded
request. On a local connection it also refuses a different tmux socket.

The route delegates to the same Terminal stop operation as `POST
/api/sessions/{id}/stop`. The response adds `outcome: "stopped"` when the
operation ran, or `"already_stopped"` for the existing no-op on a row marked
`Stopped`. A no-op does not inspect resources. The Daemon preserves the
owned final Hook or Prime conversation before teardown and reads Pi
after a successful teardown. Use `aoe acp stop` for Structured sessions.

## Turn-conditioned cancel and stop

`POST /api/sessions/{id}/acp/cancel` and `POST /api/sessions/{id}/stop` take an optional JSON body `{"if_turn_seq": n}`; `POST /api/sessions/{id}/acp/cancel/{n}` is the same conditional cancel as its own route, which the CLI uses so a daemon that predates it answers `404` instead of cancelling unconditionally. Only that route fails closed: a daemon that predates this change ignores the body on the other two routes and the query on `DELETE`, and acts unconditionally, so send a condition there only to a daemon that has this change. `DELETE /api/sessions/{id}/acp` takes it as `?if_turn_seq=n`. `n` is the seq of the `TurnStarted` event of the turn the caller saw. The action runs only while that turn is still the live one. Otherwise the answer is `409` with header `aoe-error-code: stale_target` and `{"error":"stale_target","turn_seq":null,"highest_seq":42,"message":"That turn is no longer running; nothing was changed"}` (`turn_seq` is the live turn's seq or `null`), and nothing was sent or stopped. A 409 can also mean the daemon has not yet folded an event the client already saw from the stream; retry the same target once if the turn still shows as running. Without the body the action is unconditional, as before.

A cancel answers `202` with `{"disposition": "requested"}`. A conditional cancel answers `{"disposition": "cancelling"}` instead when the turn was already being cancelled or stopped and nothing more was sent; an unconditional cancel always sends.

A stop is session-wide, so a turn that begins while the stop is committing is not covered by `if_turn_seq`. A conditional cancel is checked in the Daemon before its control write reaches the runner; a turn that ends and is replaced during that write can receive the cancel ([#6293](https://github.com/agent-of-empires/agent-of-empires/issues/6293)).

For a Structured session, `POST /api/sessions/{id}/stop` also accepts `{"if_highest_seq": n, "initiator": "caller-token"}`. It commits the stop only if the stored history still ends at `n` and no newer sequence has been allocated. A mismatch returns `409 stale_target`; success includes `outcome.stopped_at_seq`. An unreadable history returns `503`. Combining `if_highest_seq` and `if_turn_seq`, using `if_highest_seq` for a Terminal session, or supplying a blank `initiator` returns `400 invalid_body`. When Structured teardown emits a `Stopped` event, its reason remains `user_stopped` and it includes the optional nonblank `initiator`. A stop with no owned worker or pending completion can succeed without emitting an event. Terminal stops do not record `initiator`.

## POST /api/sessions/{id}/acp/subagents/{child_id}/cancel

Stops one Claude subagent session without ending the root turn. `202` when `session/cancel` was sent to the child, `409` when the child is unknown or did not announce the `cancel` capability (`SubagentRecord.cancel_capable`). `POST /api/sessions/{id}/acp/cancel` still cancels the whole turn.

## DELETE /api/workspaces

Permanently purge an explicit `session_ids` selection. Capture the IDs and trash consent when opening confirmation; do not rebuild the selection from a later list. Duplicate IDs are processed once. The server identifies the managed worktree owner and removes selected siblings before it.

For a trash-only selection, send `expected_trash: true` and one original consent per selected ID:

```json
{
  "session_ids": ["example-session"],
  "expected_trash": true,
  "trash_consents": {
    "example-session": {
      "expected_trashed_at": "2026-10-11T00:00:00Z",
      "expected_trash_lifecycle_id": "11111111-1111-4111-8111-111111111111",
      "expected_generation": 7
    }
  }
}
```

Use values from the confirmed rows, not the illustrative values above. Consent keys must belong to `session_ids`; a trash-only request must cover every selected ID. Malformed UUIDs, extra keys or incomplete coverage return `400 invalid_trash_consent` before reservation or teardown. Restore, retrash or a changed generation invalidates that row's original consent.

For mixed live/trash selections, omit `expected_trash` or set it to `false`, and include consent for each selected trashed row. A consent still makes that row trash-specific; it does not authorize deleting a restored row.

Optional cleanup flags are `delete_worktree`, `delete_branch`, `delete_sandbox`, `force_delete` and `keep_scratch`, all defaulting to `false`. Worktree and branch cleanup apply to the selected owner; resources still referenced by unselected sessions remain protected. A dirty shared worktree returns `409 dirty_worktree` unless forced.

A successful HTTP response reports `status` (`deleted`, `kept` or `partial`), `deleted` and `kept` ID arrays, `failed` entries containing `id` and `error`, and `messages`. Processing can stop at the first retained or failed row, leaving later IDs unprocessed and absent from these arrays. A response with no confirmed deletion and a failure returns `500 deletion_failed`; publication uncertainty can return `503`.

Only IDs explicitly reported in `deleted` authorize removing local drafts, cached settings, selection or navigation state. Preserve `kept`, failed and omitted IDs. A 2xx response alone does not confirm the entire selection; a missing `deleted` array or transport failure requires reconciliation, not a replay of the old confirmation.


## Retrying a Structured view prompt

Give each new submission a fresh `prompt_id` in `POST /api/sessions/{id}/acp/prompt`.
Keep that ID when retrying a lost reply, including when falling back to
`POST /api/sessions/{id}/queue`, whose field is named `id`. New IDs must be
1 to 256 bytes. The Daemon remembers accepted IDs across restart and transcript
pruning. Per Session it keeps the newest 1,000 IDs whose outcome is `delivered`
or `cleared`. A retry with an older ID is admitted as a new prompt. IDs still
`delivery_unknown` are always kept. A request refused before admission can retry
with the same ID.
Existing queue rows keep their IDs on upgrade. Outcomes are recorded from
the upgrade onward.

Once the worker accepts the prompt, the Daemon returns `202` and saves the
receipt in the background, retrying if the write fails. A retry with the
same ID can still report `delivered` while the write is pending. If the Daemon
stops unexpectedly before the write succeeds, the ID stays reserved as `delivery_unknown`.
If a handoff write returns `500`, retry with the same ID.

An ACP replay returns `202` with `disposition: "replayed"` and an `outcome`:

- `queued` includes `queued_id`. Read the current queue for the row.
- `delivered` means the Daemon submitted the prompt to its worker command queue,
  or confirmed a driven session reset. The worker may still be processing the command.
- `cleared` means the ID was cancelled before delivery, even if the cancellation arrived before the enqueue.
- `delivery_unknown` means the Daemon could not confirm a worker handoff.
  The Daemon keeps the ID reserved. If the prompt came from the queue, its row
  holds the queue until the row is removed.

`GET /api/sessions/{id}/queue` omits rows while the Daemon hands them to
the worker. If delivery remains unconfirmed after the handoff ends, the
row reappears with `"held": true`.
Remove held rows with `DELETE /api/sessions/{id}/queue/{promptId}` to let
following prompts drain. An ID whose delivery is still unconfirmed replays
as `delivery_unknown` after removal.

A removal that gets no answer can be withdrawn. Name it with
`?removal=<token>` (1 to 64 bytes) on the `DELETE`, then send
`POST /api/sessions/{id}/queue/{promptId}/keep` with `{"removals": [token, ...]}`
(1 to 16 tokens). A count or length outside these limits answers `422` on either
route and changes nothing. Once `keep` answers `200` with `{"queued": bool, "cleared": bool}`,
none of those removals can take the row while it is queued: one that arrives
later answers `409` with `AoE-Error-Code: queue_removal_withdrawn`. A row takes at
most 1,024 withdrawn tokens; more answer `503` with `outcome_unconfirmed` and change
nothing. `queued` says whether the row is in
the queue at that point; `cleared` says it is not because a removal cleared it.
A prompt the Daemon has no record of is removed too, since its enqueue may still
arrive, and counts as `cleared`. With both `false`, the row left the queue
another way, such as delivery.
A repeated `DELETE` whose token already removed its row answers `204` again and
changes nothing. Beside the withdrawn tokens of queued rows, the Daemon remembers
the last 4,096 tokens across Sessions. All are in memory until it restarts, each
for the Session it was sent to.

A queue replay returns `200` with the current row or with its ID and one of
`delivered: true`, `cleared: true`, or `delivery_unknown: true`.
`PATCH /api/sessions/{id}/queue/{promptId}` returns `204` once the edit is saved.
An edit to a row with unconfirmed delivery returns `409`. Remove the row and
submit the edit under a fresh ID.
To send a queued row now, pass its ID as `queued_prompt_id` and its current text as
`text` on the ACP prompt endpoint. Use the row ID as `prompt_id` for retry.
Promoting another row returns `409` while a row with unconfirmed delivery holds the queue.
Refetch the row on `409 queued_prompt_changed`.

## Driving a session as a subagent

Together, `send` and `output` are the minimum primitive needed to run
an aoe session as a controlled subagent. A typical loop:

1. `POST /api/sessions/{id}/send` with the prompt.
2. Poll `GET /api/sessions/{id}/output` until the pane content
   stabilizes (no change between two reads spaced ~1 s apart) or the
   session list shows the session's `status` back at `Idle`.
3. Capture the trailing region of `content` as the agent's reply.

This loop works for terminal-view sessions only. A structured-view
session answers `send` with `400 surface_unavailable`; drive it with
`POST /api/sessions/{id}/acp/prompt`.

For long-running prompts in a terminal-view session, prefer polling status via
`GET /api/sessions` over polling `output`, then read `output` once
when status returns to `Idle`. Status transitions are also broadcast
to push subscribers if the dashboard's push notifications are
configured.
