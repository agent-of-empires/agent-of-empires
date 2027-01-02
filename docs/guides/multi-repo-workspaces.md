# Multi-Repo Workspaces

Run one session across several git repositories. Each repo gets its own worktree on a shared branch name, all rooted under one workspace directory, attached to one tmux session. Use it when a unit of work touches more than one repo and you want one agent driving all of them.

For fixed sibling repos that rarely change, an [`on_create` hook](repo-config.md) is simpler than a workspace.

## Quick start

Register repos once, then start a session:

```bash
aoe project add /path/to/backend
aoe project add /path/to/frontend
aoe project add /path/to/shared-lib

aoe add /path/to/backend --project frontend --project shared-lib \
  -w feat/auth-rewrite -b
```

TUI: in the new-session dialog (`n`), press `Ctrl+P` on **Worktree** under **More options**, focus **Extra Repos**, press `Ctrl+R`, and select registered projects. Web: select a primary repo and use **Extra repos**, or enter a path.

### Per-repo base branches

Each repo forks from `--base-branch` by default. Override one with `--repo-base <repo>=<branch>`:

```bash
aoe add /path/to/backend --project frontend \
  -w feat/auth-rewrite -b --base-branch develop --repo-base frontend=epic/checkout
```

`<repo>` is the repo directory name or a `--repo` path; unmatched names fail rather than falling back. The web wizard exposes the same per-repo field. Each recorded base becomes its repo's diff comparison ref, changeable with `aoe session set-base --repo <name>`; see [Base override](diff-view.md#base-override).

Worktree creation runs concurrently. A non-fatal failure such as a stale fetch surfaces a warning rather than aborting the workspace. Repo `post-checkout` hooks do not run: see [Repo hooks do not run](worktrees.md#repo-hooks-do-not-run).

### Workspace layout

The session starts in the workspace root with all the worktrees as siblings:

```
~/aoe-workspaces/feat-auth-rewrite/
├── backend/      ← branch feat/auth-rewrite
├── frontend/     ← branch feat/auth-rewrite
└── shared-lib/   ← branch feat/auth-rewrite
```

The agent navigates between them with ordinary `cd` and git commands; AoE imposes no cross-repo orchestration.

### Starting as a single-repo workspace

A workspace can hold just one repo. Starting that way puts the session in the workspace root from the first turn, so a later **Add project** joins the existing workspace without moving the session or its conversation.

```bash
aoe add /path/to/backend -w feat/auth-rewrite -b --workspace
```

TUI: in the worktree configuration (`Ctrl+P` on **Worktree**), tick **Workspace**. Web: turn on **Workspace directory** in the wizard's Worktree panel. Either way it is on and locked whenever extra repos are listed. To make this the default for new worktree sessions, set `workspace_by_default = true` under `[worktree]` (Settings, Worktrees); `aoe add --no-workspace` opts one session out. The default only applies when the session creates its branch: attaching to an existing branch stays a plain worktree.

### Adding a repo to an existing session

Add a repository without recreating the session:

```bash
aoe session add-project <session> frontend
```

With a local Daemon, an existing path in the current directory takes precedence over a registered project name. If both are named `frontend`, pass the registered repository's absolute path to select it. With a remote Daemon, use a registered name or an absolute path on its host. The Daemon resolves registered names in the session's profile.

If the command reports an unconfirmed outcome, inspect `aoe session show --json <session>` on the same Daemon and profile before trying again.

Web and TUI: choose **Add project** on the session's context menu, or use the command palette. The result is the same workspace shape as `--project`, reported in `aoe list --json` as `workspace_repos`.

What that means for the session depends on the shape it started in:

| Session was | What happens | Working directory |
|---|---|---|
| A workspace (one repo or more) | The new repo's worktree joins the existing workspace | Unchanged |
| A worktree session | A workspace is created and the session's worktree moves into it, so uncommitted work travels | Moves |
| An in-place session | A workspace is created with a *fresh* worktree of the session's repo | Moves |

That last row is why AoE never touches your own checkout: it creates a worktree rather than adopting the directory you work in. Uncommitted work there would be left behind, so attaching to an in-place session with a dirty checkout is refused. Commit or stash first.

If attaching would move a worktree that another session also works in, it is refused. The dashboard and the terminal app name the other session.

The session's branch name is a suggestion: if the added repo lacks that branch, AoE creates it from that repo's own base. If it already exists the attach is refused, since a same-named branch elsewhere can hold unrelated commits; pass `--attach-existing-branch` (or tick the box in the web modal) to check it out as-is, and AoE then leaves that branch alone when the session is deleted.

AoE creates new branches only after the checkouts are ready. If a later step fails, AoE keeps any branch it has already published because another checkout may have started using it. Inspect the branch before opting to reuse it.

On filesystems without exclusive rename, AoE places both checkouts inside a uniquely named private workspace. Moving an existing primary checkout preserves its files without duplicating them. The original checkout and workspace must be on the same filesystem. If exclusive rename is unavailable and the filesystem cannot provide an owner-only directory, AoE refuses before stopping the agent. This can affect some WSL2 and CIFS configurations.

Before moving the primary checkout on the portable path, AoE records both paths and the checkout identity. If the attachment is refused after the move, AoE repairs the original single-repo session at the verified new path. It leaves the old name untouched and does not start the agent automatically at the changed path. If the store is unwritable, the Daemon retries that repair once it can write again. It does not retry the attachment or roll back an unconfirmed store write. Check the session and the Daemon log before retrying. Do not remove a retained checkout that contains work you need.

If neither checkout can be verified and you no longer need the session record or transcript, use `aoe rm --purge --keep-container <session>` without `--delete-worktree` or `--delete-branch`. This abandons the pending attachment without running repository cleanup or hooks. It leaves the Git checkouts and branches in place and includes both recorded checkout paths in the removal result.

To discard an unused checkout left by a failed attachment, inspect the reported path, unlock it if AoE locked it (`git -C <main-repo> worktree unlock <checkout>`), then remove it with `git -C <main-repo> worktree remove <checkout>` without force. If the branch was already published, inspect it before opting to reuse it.

Unless the session is already a workspace, its directory moves, so it is stopped for the move and restarted. A known conversation bound to the old directory blocks the move; other sessions may attempt to resume their stored ID, but continuity is not guaranteed. Attaching is refused mid-turn. AoE checks the planned placement before stopping the worker. If conversion later fails, AoE attempts to restore the worker only when the original checkout is still verified at its old path.

For CLI attachment that restarts a Terminal session, AoE requires a fresh idle reading or a confirmed stopped terminal. Close any transcript viewer or model picker, or stop the Session, before attaching: a displayed Idle alone does not establish that it is safe.

Scratch sessions cannot accept attached repositories; they have no repository of their own.

A sandboxed session has its container recreated, since bind mounts are fixed at creation and the container mounts the common ancestor of the workspace and every repo. Build caches go with the container under the default [volume ignores strategy](sandbox.md#volume-ignores-strategy); under `"named"` they are keyed on their container path and survive an attach that leaves that path alone. Attaching a repo from outside the current common ancestor moves every mount, so those caches start cold and the volumes they leave behind need removing by hand.

### Kept workspace directories

Deleting a workspace session removes its worktrees and then the workspace directory. The directory stays when it still holds something AoE did not create (for example a file you wrote at the workspace root), or a worktree that purge preserved (a default branch, or one another session uses). The session is still purged. So the path is not lost, AoE writes `<app_dir>/kept-workspaces/<session-id>.json` with `version`, `session_id`, `workspace_dir` and `kept_at`. It is written only when the purge finishes without errors (a refused purge keeps the session, so nothing is recorded), and deleted when a later purge removes the directory. Nothing else reads it. The purge message names the file, but an automatic purge (the trash retention sweep) discards that message, so look in `kept-workspaces/` for leftovers. See [File Locations](configuration.md#file-locations) for `<app_dir>`.

## The project registry

Saved repo paths the pickers draw from, in two scopes:

| Scope | File | Visibility |
|---|---|---|
| Global | `<app_dir>/projects.json` | Every profile |
| Profile | `<app_dir>/profiles/{profile}/projects.json` | Only that profile |

See [File Locations](configuration.md#file-locations) for `<app_dir>`. `aoe project add` defaults to global, or to the selected profile with `-p <profile>`; `--scope global` or `--scope profile` overrides that choice. A path already registered in another scope is refused unless `--allow-override` lets a profile entry shadow the global one.

Registered Projects appear in pickers even without sessions. **Pinning** keeps a project header visible when empty; unpinning leaves the registration intact. Only **Remove** or `aoe project remove` deletes the entry.

Pin from the TUI project view (`g`, Repository grouping, then `p` on a header or its context menu), or the web project header's actions menu. Pinning registers an unregistered repo globally and marks it with `◆`. Empty pinned web projects sort below active repositories and retain their **New session** action. Pins live in the registry and appear on the other surface when refreshed.

## CLI

Use `aoe project list`, `aoe project add <path>`, `aoe project edit <name-or-path> --default-tool <tool>` and `aoe project remove <name-or-path>` to manage registrations. See the [CLI Reference](../cli/reference.md) for scope, naming, override and JSON flags.

`--repo` accepts literal paths and can be mixed with registered `--project` names. Duplicate repo names, including the same repo reached through two paths, are refused. `aoe list --json` reports `workspace_repos`, empty for single-repo sessions.

## TUI

From the home view, press `b` (or `B` with strict hotkeys) to open a filterable picker over the merged registry. Selecting a project opens the new-session dialog pre-filled with that project's path. The same action is available from the `Ctrl+K` command palette ("New session from saved project"). With no registered projects, the picker is replaced by a "No Projects" prompt pointing at `aoe project add`.

## Web Dashboard

While a registered Project has no session, the sidebar's **Projects, no sessions** section lists it; use the section to add another Project, edit its default base branch, or remove its registration. Unpin a project first if it is displayed as a persistent repository header. Changing a registration's name, path, or scope requires removing and adding it again. Read-only servers hide mutation controls.

Remove targets the registrations represented by that project row, using the profile captured when the action starts. It does not request deletion from unrelated profiles. Global registrations are shared, so removing one changes every profile's merged view.

Registered Project suggestions in the new-session wizard follow the selected profile. An open project form keeps its original profile even if the daemon's default profile changes. The picker for adding a repository to an existing session uses that session's profile. Unregistered paths can still be entered directly.

Multi-repo sessions are bucketed into a single **Multi-repo** group at the bottom of the sidebar, regardless of which repo was chosen as the primary. Each session row shows a chip per repo under the title.

## Limitations

- **One branch name per workspace**: every repo gets the same `-w <branch>` value.
- **No agent-driven repo pull-in**: the agent cannot add a repo to its own session; attaching may restart the agent without resuming its conversation.
- **No saved workspace templates**: each session picks the repo set fresh.
- **No per-repo PR tracking**: coordinated PR workflow happens outside AoE.
- **First repo's settings only**: a workspace uses repo config, hooks and project MCP servers from its first repo. Other repos' settings are ignored.

## Related

- [Worktrees Reference](worktrees.md): how the per-repo worktrees are created.
- [Repository Configuration & Hooks](repo-config.md): `on_create` hooks for fixed sibling repos that don't need a registry entry.
- [CLI Reference](../cli/reference.md): full `aoe project` and `aoe add --project` flag listing.
