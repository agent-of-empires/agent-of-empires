# Upgrades and Recovery

What to do when an upgrade stops at a schema or Daemon check, how to back up before one, and how to recover ownership records. Installing and `aoe update` are in [Installation](installation.md#updating).

## Schema upgrades and the Daemon

A schema upgrade refuses to run while a daemon is still writing the old data layout. The TUI and ordinary commands stop before migration and tell you how to continue. With the new binary installed, run `aoe serve --restart` to retain the managed daemon's launch settings and authentication, stop its original process, migrate under exclusion, and start its replacement. Alternatively, run `aoe serve --stop`, then reopen the TUI. Stop a service-supervised daemon through its service manager before migrating and restart it there afterwards. Do not remove PID files or schema markers to bypass this gate.

If Docker does not answer within 10 seconds, or the import of agent logins from the old `aoe-*-auth` Docker volumes does not finish within 60 seconds, misses a volume, cannot tell whether a volume exists, or `docker` cannot be run or is not installed, the import is deferred, and stays owed until Docker confirms there is nothing to import or the import completes. A retry keeps the files already imported and adds the missing ones. The next 2 daemon starts retry it (3 attempts counting the first). After that, stop the daemon with `aoe serve --stop`, then run `aoe migrate` once Docker responds. `aoe migrate` fails while the import is still deferred. These retries apply once an attempt has been deferred and recorded in the marker. On a first upgrade, a Docker that is missing, cannot start or fails `docker info` records nothing, because there is no sign of volumes to import, so no retry follows and `aoe migrate` has nothing to retry; a `docker info` timeout does record a marker. To never import, stop the daemon and delete the marker file `.v002_volume_import_pending` in the app directory. That ends the retries for good, since v002 does not run again, and takes effect at the next attempt.

A daemon from an older build may not expose the local Unix runtime transport, even when a previous attempt already advanced the schema marker. The TUI asks you to restart that daemon rather than trying to use an incompatible transport. Stop and restart capture the original process incarnation before signaling; an exited but unreaped daemon does not require unsafe PID-based escalation.

## Daemon directory permissions

Local Unix transport requires a current-user-owned `daemon/` directory with mode
`0700` and trusted ancestors. AoE creates missing application ancestors without
group-write bits, including under umask `002`; it does not change existing
`~/.config` permissions. On each daemon start, AoE removes group and other write
permissions from an existing application directory owned by the current user.
Permission refusals name the highest unsafe ancestor unless a higher ancestor
cannot be verified.
Repair unsafe ancestors from the highest down, or select a location with trusted
ancestors, then retry before changing the refused directory. Once the parent
chain is trusted, follow the recovery advice:
set `daemon/` to mode `0700`, or remove both group and other write permissions
from another refused ancestor. A directory owned by another user also requires
ownership recovery; changing its mode alone is not sufficient.

Daemon directory refusals report escaped paths and recovery guidance. Paths with
an unsafe or unverified parent chain, non-UTF-8 bytes, control characters,
bidirectional formatting characters, or backticks receive manual instructions
instead of a shell command.

## Downgrading

Downgrades are unsupported. An older build refuses a newer `.schema_version`; preserve that refusal. Never lower or delete the marker to force startup. Older commands and clients are not safe readability probes against current application data.

Before upgrading, stop the daemon normally and quiesce clients and other publishers. Keep a consistent backup of the complete [application directory](guides/configuration.md#file-locations), including the schema marker, every profile, ownership journals, worker and launch records, credentials and conversation bindings. Include external registry targets, native conversation stores and other referenced data that the application directory does not contain. Restoring only session rows can separate resources from their original authority.

Per-file `sessions.json.pre-migration-<stamp>` backups preserve bytes before individual rewrites, not a complete installation snapshot. Retention is bounded and later rewrites can evict the old shape. Quarantine files preserve damaged evidence, not a downgrade backup or proof of readability. Do not combine older rows with newer journals or manufacture missing receipts. Keep the current release unless a consistent pre-upgrade installation and its referenced data can be restored; such restoration is not a supported in-place downgrade.

## Ownership recovery

Stop the daemon with `aoe serve --stop` and quiesce every publisher before recovery. Resolve ambiguous daemon identity first. Do not delete PID records, locks, rows, tokens or credentials to force admission. Future schemas remain refused. Recovery uses serve, lifetime and state exclusion; a torn inactive historical launch record can be quarantined without removing a healthy peer record or its credentials.

### Restore an ownership journal

A missing or corrupt `pending-purge-owners.json` or `tool-retirements.json` fences cleanup. Restore only a complete original journal from a consistent backup of this application namespace. It must contain every outstanding original owner, frozen request, protection path, process birth and scope receipt. Valid JSON alone does not prove completeness.

```sh
aoe migrate --restore-purge-journal /backup/pending-purge-owners.json --confirm-complete-original-authority
# Alternatively, restore original tool retirement receipts:
aoe migrate --restore-tool-journal /backup/tool-retirements.json --confirm-complete-original-authority
```

Run only the matching restore command. Restore modes are mutually exclusive and require explicit confirmation. They restore authority only: no startup, process stop, cleanup, row removal or schema-marker update. Healthy or unsupported destinations are refused. Corrupt destination bytes remain in private quarantine files. A durability error can occur after publication; inspect the result rather than overwriting a now-healthy journal. Without a complete original backup, retain the fence. Never initialize an empty journal or manufacture missing proof.

### Recover the first-start approval journal

An unreadable or missing `initial-launch-admissions.json`, or a leftover
`.initial-launch-admissions.rollback` in the application directory, blocks new
agent launches even for Sessions without a saved approval. Start, Restart, and
`aoe migrate` do not repair the journal.

Stop the Daemon and quiesce all publishers as described above. Keep separate,
owner-only copies of both files if present before changing either one. AoE
creates the rollback file with mode `0600`; keep the recovered file and your
copies owned by the Daemon user with owner-only permissions.

App directories written by an unreleased first-start approval preview are not
supported upgrade sources. Keep their journals and backups intact; do not remove
approval evidence to make an upgrade proceed.

A complete rollback copy does not establish whether the canonical change was
committed. In particular, an older or smaller approvals map is not safer to
restore: it can remove approval bindings. Do not choose a copy using completeness,
timestamps, current Session status, or a readback after a failed sync. An old
unlabelled pair from an earlier release is deliberately ambiguous.

- Restore a preimage only with independent evidence proving its durable authority,
  not merely a complete rollback copy.
- A proven cleanup-only leftover can be removed only after establishing that the
  canonical change was durable. Sync the containing directory through the same
  anchored directory handle after removing the name.
- A positively identified partial prepare that never touched canonical can be
  cleaned only with intact canonical data and proof of that interruption point.
  The rollback file and its directory are synced before canonical replacement;
  file length alone is not proof of which steps completed.

If you cannot establish the history, keep the launch block in place until
consistent authoritative backup evidence can be restored. Do not automatically
select a backup, union approvals, reset an unreadable journal, delete uncertain
rollback evidence, or create an empty journal to make launches proceed.

### Resolve legacy unknown scopes

Stop, remove, purge and start resolve a pre-upgrade terminal session's scopes themselves. Units in the naming format earlier releases used, `aoe-session-<id>-<start_ms>.scope`, are adopted and stopped as those releases did. Any other live unknown unit is retained, not adopted or stopped. For worker and journal-held debt, repair unreadable components, restore required journals and run `aoe migrate`; a current schema marker is not proof.

On Linux with a local systemd user manager, scope recovery authenticates that manager through its kernel-identified private socket. It binds the manager's reported cgroup root to its reader-relative procfs path and verifies the same physical manager in that directory's kernel membership. Recovery scans the complete manager subtree on a root-mounted cgroup2 filesystem without descendant overmounts. It does not require access to root's or the manager's protected namespace links. Unreadable or partial evidence, a changing manager, and live unknown units still refuse recovery. The runtime namespace comes from the effective user, not a caller-selected recovery identity.

Managerless Linux operation resolves legacy rows to no scopes when `/run/user` or `/run/user/<euid>` is positively absent beneath validated canonical ancestors. If the canonical runtime exists but its `systemd/` directory is absent, recovery additionally requires a complete physical cgroup2 hierarchy with no populated scope matching that session. This supports elogind-style hosts without trusting missing user-owned sockets alone.

The kernel-only proof checks the cgroup2 filesystem, complete mount boundary, physical-root interfaces and namespace stability, then scans the full hierarchy without exempting captured units. A populated matching scope, unreadable or partial inventory, symlink, or changing boundary retains unresolved authority and resources. Existing `systemd/` with an unavailable private socket still refuses recovery. Kernel discovery never grants retirement authority or changes original captured receipts. Caller-selected `XDG_RUNTIME_DIR`, disabling scope creation and a failed capability probe are not absence proof.

Disappearance reported by a child-directory open does not block the scan. Missing or unreadable population evidence for an opened scope still blocks recovery. Names are matched by bytes: unrelated non-UTF8 cgroups do not block recovery, but a non-UTF8 name matching the session's scope pattern does.

Unsupported or incomplete evidence remains protected: cgroup v1, hybrid layouts without the required root-mounted cgroup2 view, and views exposing only a subtree, such as inside a cgroup namespace or container, do not establish absence. Pre-upgrade rows record no namespace, so a subtree scan cannot prove a scope outside it is gone. Retry from the original host and context exposing the complete original hierarchy. Do not reboot, switch cgroup modes or manufacture receipts to make unknown authority disappear. Without supported original evidence, retain the resources; automatic v1 recovery and operator-attestation overrides are not provided.

On macOS, recovery verifies the native Darwin kernel, which cannot host Linux systemd cgroups. This resolves only missing Linux-scope evidence. Explicit captured Linux unit receipts remain refused on macOS; recover those original resources on their Linux host. Worker PID, birth, generation, native runtime, producer and tmux authority are not adopted or replaced. Their own stop and cleanup guards still apply.

Explicit recovery preserves original worker records and opaque fields, changing only an unresolved scope to proven unscoped status. A missing ownership journal must be restored from complete original authority, never recreated empty.

If a live unknown unit blocks recovery:

1. Keep a consistent original backup and keep all candidate-unit publishers quiescent. Discover units without changing them:
   ```sh
   systemctl --user list-units --all --plain --no-legend --full --type=scope
   ```
2. Select one literal candidate name as `UNIT` and inspect its identity:
   ```sh
   systemctl --user show --property=Id --property=InvocationID --property=ActiveState --property=ControlGroup -- "$UNIT"
   ```
   Inspect surviving original launch evidence and the complete cgroup and process-birth inventory. A matching session ID, pane PID, absent pane or current configuration alone does not prove ownership.
3. Independently establish that this exact current unit incarnation is the original intended cohort. If original ownership or incarnation cannot be proved, or another application may own or recreate it, stop here. Do not retire it or clear unknown debt.
4. Only after establishing that authority, retire that literal original unit:
   ```sh
   systemctl --user stop -- "$UNIT"
   systemctl --user show --property=ActiveState --property=ControlGroup -- "$UNIT"
   ```
   Require inactive or failed state and an empty cgroup. Command success alone is not proof. Never use a glob or a destructive list derived only from session-ID matching.
5. Run `aoe migrate` again for fresh complete manager and kernel proof. Only proven absence resolves unknown scope debt. Captured owned units and all process-birth, native-runtime, producer and filesystem authority remain unchanged.

If complete absence or original ownership cannot be established, recovery remains fenced. Do not remove evidence to make it pass.
