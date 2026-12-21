# Route plugin-grafted CLI commands through the selected Daemon

Status: proposed. Decides CLI command discovery and invocation for [#4507](https://github.com/agent-of-empires/agent-of-empires/issues/4507), part of [#2734](https://github.com/agent-of-empires/agent-of-empires/issues/2734). Terms follow [CONTEXT.md](../../CONTEXT.md).

## Context

The CLI grafts flat and grouped plugin verbs from its local registry. Invoking a grafted verb prints an unavailable message and exits successfully without running the command. The graft does not consult the selected Daemon. A Client-only build must work without the Daemon's plugins, config or runtime on the Client machine.

The Daemon already serves `GET /api/plugins/commands` and `POST /api/plugins/commands/{fqid}/invoke` for UI Clients. The catalog describes active manifest contributions, not CLI groups or execution readiness. The POST requires an existing Session and queues a `plugin.command.invoke` notification for a command without a client action. `202 Accepted` acknowledges queuing, not execution. The notification has no arguments or result. `aoe plugin call` is a separate, result-bearing interface for declared provider methods, not for [grafted commands](../plugin-api.md#commands).

[ADR 0001](0001-crate-and-binary-shape-for-daemon-and-client-builds.md) defines the portable Client boundary. [ADR 0007](0007-session-tmux-and-agent-hook-placement.md) leaves plugin placement open. This ADR does not move plugin code or decide placement, UI slots, release packaging, or agent integration ports.

## Decision

### Discovery and CLI behavior

- **The selected Daemon owns the command catalog.** Extend the existing GET with CLI spellings, group help, and the supported CLI invocation version and context. Advertise that support only for an active contribution that opts in. Keep legacy contributions in the catalog for UI Clients, but do not graft them as CLI verbs. Listing a command does not promise a running worker.
- **The CLI owns parsing and presentation.** Keep core help and generated shell completions offline. Point users to explicit plugin listing and plugin-specific help from the selected Daemon. Graft flat and grouped spellings from that catalog only. Keep core names, aliases and generated `help` ahead of plugin claims, and groups ahead of flat plugin verbs. Use one deterministic alias-to-command mapping for help, parsing and dispatch.
- **Select one endpoint for discovery and invocation.** Use existing endpoint and credential selection. Fetch the catalog for explicit plugin listing or help, or when the first verb is not a core command. Do not fetch it to recover from bad arguments to a known core command. Discovery never starts a Daemon. If an unknown verb cannot be checked because the Daemon is unreachable, keep the core unknown-command diagnostic and add that plugin commands could not be checked on the selected Daemon. If the catalog answers and no verb matches, report an unknown command. Report auth and policy refusals as such.
- **Only explicit plugin invocation can auto-start.** `aoe plugin run <plugin-id> <command-id>` is the fixed CLI entry point for scripts and a stopped local Daemon. It uses the same catalog and invoke routes as grafted verbs. It can start the local Daemon when supported, subject to [ADR 0004](0004-cli-writes-through-the-daemon.md) and `--no-autostart`. An explicit remote or a Client-only build never starts a local Daemon or falls back to one. Keep only wire types and transport calls in `aoe-daemon-client`; the Client needs no local plugin install or catalog cache.

### Invocation and authorization

- **Invoke a declaration, not a shell command.** The stable identity is `(plugin_id, command_id)`. The path spelling is an alias. Keep the existing FQID in the route for compatibility, but resolve the CLI request by the structured identity and verify it matches the route. An ungrouped command ID can contain dots, so a concatenated FQID alone can match two contributions. Revalidate the identity and CLI support against the active registry before dispatch. A stale alias may fail, but must never retarget the request to another plugin.
- **Add a versioned plugin API opt-in.** Add a `cli` field to `[[commands]]` in `aoe-plugin-api` at the next manifest schema version. `cli = "daemon"` declares a command that runs without a Session. `cli = "session"` requires `--session <id>` on either CLI form, before `--`. A daemon-context command rejects `--session`. The Daemon validates the declaration and any Session ID against the selected Daemon before dispatch. Neither side infers a Session or Project from the Client's environment or working directory. A command with a client action cannot opt in.
- **Reuse the existing POST with a distinct CLI request form.** Pass the validated `session_id` in the worker call for a session-context command. Omit `session_id` for a daemon-context command. Forward args after `--` as ordered UTF-8 tokens. Do not join them into a shell command, accept a caller-selected worker method, or forward the Client's working directory or environment. Use the existing tracked worker-call interface against the matching active declaration and worker. Do not reinterpret the existing notification.
- **No extra elevation for the opted-in CLI form.** Use the shared [local and remote transports](0003-local-transport-uds-service-and-disk-fallback.md). Read-only allows listing but not invocation; CityHall mode blocks both. Argv and results expand what an authenticated caller can do compared with the notification. The plugin explicitly chooses which commands expose that interface. Authors must treat argv as untrusted and return only output suitable for an authenticated Client. The caller cannot select a worker method or gain install, grant, or owner authority. The worker keeps its existing grants and receives no caller credentials or [Principal](0002-single-user-daemon-multi-user-in-cityhall.md). This follows the authorization model of declared provider calls; plugin grants are not an OS sandbox.

### Results, interruption and version skew

- **Return one bounded result.** V1 allows at most 128 arguments totaling 16 KiB of UTF-8 bytes. Reject excess before dispatch. The Daemon allows 30 seconds from admission, including queueing and waiting for the worker. The Client allows transport headroom beyond that deadline. A completed command returns logical `stdout` and `stderr` totaling at most 64 KiB of UTF-8 bytes, and an exit code from 0 to 124. Reject an oversized or invalid reply rather than truncating it. The CLI writes each output field to its own stream and exits with the returned code unchanged. Worker protocol traffic and logs are not command output. There is no stdin, PTY, live streaming, or cross-stream ordering guarantee.
- **Distinguish failures and uncertain outcomes.** For plugin invocations, reserve exit code 125 for CLI, API and transport failures, and 130 for Ctrl-C. A command's nonzero exit is still a command result. Classify API failures by HTTP status and `AoE-Error-Code`, not prose. Distinguish auth and policy refusal, unsupported invocation, inactive or stale command, invalid context or arguments, unavailable worker, invalid reply, and timeout. Neither interruption nor connection loss proves the worker stopped. Report an unknown outcome when dispatch cannot be ruled out. Never retry automatically, kill the shared worker, or claim rollback.
- **Fail closed on an older Daemon.** A missing catalog is different from an empty catalog or a denied request. A catalog without advertised CLI support can still describe legacy commands but cannot authorize a result-bearing call. Require advertised support before sending the new form. That form must also fail against a legacy handler before it queues a notification. In particular, do not add `argv` to the old body with a top-level `session_id`: an old handler can ignore the new field and accept the old request. Preserve the existing UI request and response unchanged.

### Worker placement

The selected Daemon routes only to workers it can already reach. This does not require every future worker to run on the Daemon's host. A laptop-local worker that holds a hardware key or forge credentials is a distinct topology, raised in the [#4507 discussion](https://github.com/agent-of-empires/agent-of-empires/issues/4507#issuecomment-7623866840) and [#4508](https://github.com/agent-of-empires/agent-of-empires/issues/4508). A local install grant is not consent for remote-triggered execution. Until there is an explicit routing and delegation contract, refuse unavailable placement rather than running locally or moving secrets. This topology is a blocker only if required for the first delivery.

## Considered options

- **Keep the local graft and registry.** Offline plugin help stays available, but a Client without the plugin cannot discover it. A local install can also disagree with the remote Daemon's active set and policy.
- **Merge local and remote catalogs or fall back to local execution.** This makes identical syntax choose different code or hosts based on reachability and collisions. Keep local parsing, not local authority.
- **Add a separate command service or stream worker stdio.** The existing command API and tracked worker calls cover the bounded contract. Worker stdio is a protocol and log channel, not an invocation's output streams. A second service, job registry or terminal transport is not needed.

## Open questions

- Does the first delivery need the laptop-local worker topology? If so, settle placement and delegation separately before enabling it.

## Acceptance criteria

- The same command runs over a local Unix socket and from a remote Client-only CLI with no plugin registry or install. Core help and completion work offline. A typo, plugin listing, or help cannot start a Daemon. Only the fixed invocation can start an eligible local Daemon; `--no-autostart` and explicit remote selection prevent it.
- Core aliases and `help` retain precedence. Flat and grouped plugin help resolve to the invoked identity. A colliding FQID, changed catalog, or disabled plugin cannot dispatch a different command. Legacy contributions remain visible to UI Clients but provide no CLI verb.
- A daemon-context command runs from a plain shell and the worker call omits `session_id`. A session-context call carries the validated `session_id` unchanged. An omitted or unknown ID for session context, or `--session` for daemon context, reaches no worker.
- Arguments containing spaces, empty strings, Unicode and leading dashes arrive unchanged. Test exact and exceeded argument and output limits.
- For every command result code from 0 to 124, the CLI exits with that exact code. A refused request, invalid result (including code 125 or 130), or deadline returns 125; Ctrl-C returns 130.
- An authenticated read-write caller can invoke an opted-in command without elevation. Denied credentials, read-only invocation and CityHall mode reach no worker. Existing grants, legacy UI notifications and client actions remain in force.
- Missing catalog, empty catalog, denied catalog, and a legacy catalog without CLI support remain distinguishable. Sending the new request form to an old Daemon never queues the legacy notification.
- Ctrl-C and a connection drop after dispatch never submit a second invocation. The CLI never reports remote cancellation without evidence.
