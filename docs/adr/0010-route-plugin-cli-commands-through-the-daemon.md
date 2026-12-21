# Route plugin-grafted CLI commands through the selected Daemon

Status: proposed. Decides CLI command discovery and invocation for [#4507](https://github.com/agent-of-empires/agent-of-empires/issues/4507), part of [#2734](https://github.com/agent-of-empires/agent-of-empires/issues/2734). Terms follow [CONTEXT.md](../../CONTEXT.md).

## Context

The CLI grafts flat and grouped plugin verbs from its local registry. Invoking a grafted verb prints an unavailable message and exits successfully without running the command. The graft does not consult the selected Daemon. A Client-only build must work without the Daemon's plugins, config or runtime on the Client machine.

The Daemon already serves `GET /api/plugins/commands` and `POST /api/plugins/commands/{fqid}/invoke` for UI Clients. The catalog describes active manifest contributions, not CLI groups or execution readiness. The POST requires an existing Session and queues a `plugin.command.invoke` notification for a command without a client action. `202 Accepted` acknowledges queuing, not execution. The notification has no arguments or result. `aoe plugin call` is a separate, result-bearing interface for declared provider methods, not for [grafted commands](../plugin-api.md#commands).

[ADR 0001](0001-crate-and-binary-shape-for-daemon-and-client-builds.md) defines the portable Client boundary. [ADR 0007](0007-session-tmux-and-agent-hook-placement.md) leaves plugin placement open. This ADR does not move plugin code or decide placement, UI slots, release packaging, or agent integration ports.

## Decision

### Discovery and CLI behavior

- **The selected Daemon owns the command catalog.** Extend the existing GET with the CLI spellings, group help and supported invocation mode for each applicable contribution. Advertise the result-bearing CLI mode only when the Daemon and the active plugin declaration support it. Listing a command does not promise a running worker.
- **The CLI owns parsing and presentation.** Keep core help and generated shell completions offline. Point users to explicit plugin listing and plugin-specific help from the selected Daemon. Graft flat and grouped spellings from that catalog only. Keep core names, aliases and generated `help` ahead of plugin claims, and groups ahead of flat plugin verbs. Use one deterministic alias-to-command mapping for help, parsing and dispatch.
- **Select one endpoint for discovery and invocation.** Use the existing endpoint and credential selection. A local invocation can auto-start the local Daemon when supported, subject to `--no-autostart`. Help never starts a Daemon. An explicit remote or a Client-only build never starts a local Daemon or falls back to one. No local registry, persistent catalog, or plugin installation is required on the Client. Keep only the wire types and transport calls in `aoe-daemon-client`.

### Invocation and authorization

- **Invoke a declaration, not a shell command.** The stable identity is `(plugin_id, command_id)`. The path spelling is an alias. Keep the existing FQID in the route for compatibility, but resolve the CLI request by the structured identity and verify it matches the route. An ungrouped command ID can contain dots, so a concatenated FQID alone can match two contributions. Revalidate the identity and CLI support against the active registry before dispatch. A stale alias may fail, but must never retarget the request to another plugin.
- **Reuse the existing POST with a distinct CLI request form.** The first contract requires an explicit Session on the selected Daemon. Pass the plugin's arguments after `--` as an ordered array of UTF-8 strings. Do not join or reparse them in a shell, accept a caller-selected worker method, or forward the Client's working directory or environment. The plugin explicitly opts in to a result-bearing invocation. Use the existing tracked worker-call interface against the matching active declaration and worker. Do not reinterpret the existing notification or route client actions to workers.
- **Keep access policy unchanged.** Use the shared [local and remote transports](0003-local-transport-uds-service-and-disk-fallback.md): verified Unix peers locally and the configured TCP authentication remotely. Apply the existing route rules: read-only allows listing but not invocation; CityHall mode blocks both; invocation has no extra elevation requirement. The Daemon still validates the active plugin, its existing grants and the Session. Worker access to host APIs comes from plugin grants, not the caller's [Principal](0002-single-user-daemon-multi-user-in-cityhall.md). Do not delegate credentials or add permissions.

### Results, interruption and version skew

- **Return one bounded result.** A completed command returns logical `stdout`, `stderr` and a portable exit code. The CLI writes the two text fields to their matching streams and exits with the reported code. Keep worker JSON-RPC traffic and logs out of both streams. The first contract has no stdin, PTY, live streaming, or interleaving guarantee across streams. A nonzero command exit is a command result, not a transport failure.
- **Distinguish failures and uncertain outcomes.** Use HTTP status and `AoE-Error-Code` for API failures, not prose matching. Distinguish auth and policy refusal, unsupported invocation, inactive or stale command, invalid Session or arguments, unavailable worker, invalid reply and timeout. Ctrl-C ends the Client's wait with exit code 130. Neither interruption nor connection loss proves the worker stopped. Report an unknown outcome when dispatch cannot be ruled out. Never retry automatically, kill the shared worker, or claim rollback.
- **Fail closed on an older Daemon.** A missing catalog is different from an empty catalog or a denied request. A catalog without advertised CLI support can still describe legacy commands but cannot authorize a result-bearing call. Require advertised support before sending the new form. That form must also fail against a legacy handler before it queues a notification. In particular, do not add `argv` to the old body with a top-level `session_id`: an old handler can ignore the new field and accept the old request. Preserve the existing UI request and response unchanged.

### Worker placement

The selected Daemon routes only to workers it can already reach. This does not require every future worker to run on the Daemon's host. A laptop-local worker that holds a hardware key or forge credentials is a distinct topology, raised in the [#4507 discussion](https://github.com/agent-of-empires/agent-of-empires/issues/4507#issuecomment-7623866840) and [#4508](https://github.com/agent-of-empires/agent-of-empires/issues/4508). A local install grant is not consent for remote-triggered execution. Until there is an explicit routing and delegation contract, refuse unavailable placement rather than running locally or moving secrets. This topology is a blocker only if required for the first delivery.

## Considered options

- **Keep the local graft and registry.** Offline plugin help stays available, but a Client without the plugin cannot discover it. A local install can also disagree with the remote Daemon's active set and policy.
- **Merge local and remote catalogs or fall back to local execution.** This makes identical syntax choose different code or hosts based on reachability and collisions. Keep local parsing, not local authority.
- **Add a separate command service or stream worker stdio.** The existing command API and tracked worker calls cover the bounded contract. Worker stdio is a protocol and log channel, not an invocation's output streams. A second service, job registry or terminal transport is not needed.

## Open questions

- Is an explicit Session enough for the first commands, or is a Session-independent invocation a release requirement? If required, define its context and authorization before allowing it.
- What argument and output limits, deadlines, and portable exit-code range fit the first commands? Require a concrete use case before adding streamed output or cooperative remote cancellation.
- Does the first delivery need the laptop-local worker topology? If so, settle placement and delegation separately before enabling it.

## Acceptance criteria

- The same command runs over a local Unix socket and from a remote Client-only CLI with no plugin registry or install. Core help and generated completions work offline. An unreachable explicit remote never starts or contacts a local Daemon.
- Core aliases and `help` retain precedence. Flat and grouped plugin help resolve to the invoked identity. A colliding FQID, changed catalog, or disabled plugin cannot dispatch a different command.
- Arguments containing spaces, empty strings, Unicode and leading dashes arrive unchanged. Separate outputs and a nonzero command exit are preserved. Oversized requests or invalid replies fail without being presented as command results.
- Denied credentials, read-only invocation, CityHall mode, and an invalid Session reach no worker. Existing grants remain in force. Legacy UI notifications and client actions behave as before.
- Missing catalog, empty catalog, denied catalog, and a legacy catalog without CLI support remain distinguishable. Sending the new request form to an old Daemon never queues the legacy notification.
- Ctrl-C and a connection drop after dispatch never submit a second invocation. The CLI never reports remote cancellation without evidence.
