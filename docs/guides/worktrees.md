# Worktrees Reference

A managed worktree session gets a branch and checkout, created when the session is created and cleaned up when it is deleted.

## Creating one

```bash
aoe add . -w feat/my-feature -b                          # new branch off the repo default
aoe add . -w hotfix-1 -b --base-branch release-1.2       # new branch off a specific base
aoe add . -w feat/my-feature                             # attach: re-use or check out that branch
aoe worktree list                                        # every worktree
aoe worktree info <session>
aoe worktree cleanup                                     # find orphaned worktrees
aoe remove <session> [--delete-worktree]
```

`-b` is what switches between creating a branch and attaching to an existing one. `--base-branch` only matters with `-b`, and is resolved against the remotes first, then a local branch, so a teammate's not-yet-fetched branch works without a manual `git fetch`. Remote selection scores every configured remote, not just `origin`: in a fork plus `upstream` layout where `upstream/main` is ahead, aoe fetches and branches from there even when you typed `main`. Ties break toward `origin`. Without `--base-branch`, the branch starts from the repo's default.

In the TUI, enable the Worktree checkbox under **More options** in the new-session dialog (`n`); the directory is derived from the session title. `Ctrl+P` on the Worktree field sets an explicit name, attaches to an existing branch, picks a base branch, or configures extra repos, and `Ctrl+P` on the Base field opens a branch picker over local and remote-tracking branches. The web wizard's **Worktree** switch, under **More options**, enables its row of controls, including branch and directory name, a base-branch typeahead, and **Attach to existing branch**. Attaching reuses an existing worktree for that branch, or checks it out into a new worktree.

## Naming

By default, a managed worktree session's title and directory stay tied (`session.tie_workdir_to_name = true`). Scratch, plain tmux and externally attached worktrees are excluded.

- Changing the title of a tied session moves the directory to the title's path-safe slug before committing the title. A failed move leaves the title unchanged.
- The git branch is never renamed by default, since it may carry an upstream or an open PR. Opt in with the TUI rename dialog's "Also rename git branch", `--rename-branch`, or `rename_branch: true`. The TUI warns when the branch tracks a remote, because the remote branch and any open PR do not follow.
- A tied rename that would relocate the checkout or rename its branch needs a stopped session. A title-only rename whose slug leaves the directory unchanged is allowed on a running session from the CLI and REST (the TUI still asks for a stopped session).
- `aoe session rename <session> --branch team/task` renames an AoE-managed branch to that exact name without moving the checkout, even while the Session runs. It can be combined with `--title` and `--group`, but not with `--rename-branch`. On a tied Session, combining `--branch` and `--title` leaves the directory at its old name. Shared worktrees and default branches are protected.

The CLI sends `session rename` to the Daemon. It uses the Daemon's default Profile unless you specify `--profile`. You can omit `<session>` only from a local AoE agent pane. If the command reports an unconfirmed outcome, inspect the Session and worktree before retrying.

`aoe add -w <branch>` names the session and directory after the branch. Pass `--generated-name` to get a generated name instead (as the TUI and web do without a branch, except that a Structured session created with a first message takes its title and worktree name from that message): the title is a civilization name unused by any session, and it fills `{branch}` in the worktree path template, choosing a name whose resulting path is free. The git branch stays exactly as given. A template without `{branch}`, such as `../wt/{session-id}`, never contains the name.

```bash
aoe add . -w feat/my-feature -b --generated-name
```

It conflicts with `--title`. When attaching to a branch that already has a worktree, that directory is kept and only the title is generated. It is refused with `--repo`/`--project`, whose workspace directory comes from `workspace_path_template`. With `session.tie_workdir_to_name` off, the new directory still uses the generated name.

Disable `session.tie_workdir_to_name` in settings or configuration to relabel running sessions freely and edit the directory name independently.

## Editing the Workdir Name After Creation

With `session.tie_workdir_to_name` off, `git worktree move` changes only the final directory component to a path-safe slug. Only AoE-managed worktrees of stopped sessions qualify. A conflict leaves Git and the session record unchanged, but the Daemon may already have stopped a structured worker or discarded a stopped sandbox. The title is unchanged, branch rename is opt-in, and successful changes persist across reload and restart.

| Surface | How |
|---------|-----|
| CLI | `aoe session set-worktree-name <session> --name <new-name> [--rename-branch]` |
| TUI | Select the session and press `W`, or use **Edit worktree workdir name** in the command palette |
| Web | Right-click the row and choose **More > Rename workdir** |
| REST | `PATCH /api/sessions/{id}/worktree-name` with `{ "name": "<new-name>", "rename_branch": false }` |

Use `--profile` to select the session's profile. If omitted, the CLI uses the Daemon's default profile. You can omit `<session>` only from a local AoE agent pane; remote Daemons require a session ID or title.

### When the Directory Moves Outside aoe

AoE records a worktree's path and reconciles it against `git worktree list` by branch. The Daemon owns canonical session rows and can find a moved checkout during a workdir edit. Exactly one matching live worktree permits repair; multiple matches leave the recorded path unchanged rather than guessing. A snapshot may briefly retain the old path.

- aoe locks the worktrees it creates, so an out-of-band `git worktree move` needs `git worktree unlock <path>` first.
- A plain `mv` is not recoverable on its own. It leaves git's record naming the old path, which is indistinguishable from a deleted checkout, so aoe reports the worktree as missing and changes nothing. Run `git worktree repair <new-path>` from the repo to bring git's record up to date, and aoe will then find it.

Reconciliation is point-in-time, not a filesystem watcher. A directory moved after reconciliation can stay stale until a later reconciliation or restart.

## Configuration

In the web dashboard these settings are under **Settings › New Sessions › Worktrees**, with `session.tie_workdir_to_name` and `session.pre_trust_agent_folders`; the bare-repo, workspace and submodule options sit under its Advanced fold. Under the path template a preview shows where a worktree would land for a sample repository and branch as you type. It fills in the template variables only, not `~` or `$VAR`.

```toml
[worktree]
enabled = false
path_template = "../{repo-name}-worktrees/{branch}"
bare_repo_path_template = "./{branch}"
auto_cleanup = true
delete_branch_on_cleanup = false
init_submodules = true
```

Template variables are `{repo-name}` (repository folder name), `{branch}` (slashes become hyphens), and `{session-id}` (the first 8 characters of the session UUID), so `../wt/{branch}-{session-id}` or `./worktrees/{branch}` both work. Use `[session] row_tag = "branch"` to show branch tags in the TUI list.

`path_template`, `bare_repo_path_template` and `workspace_path_template` also expand a leading `~` and `$VAR` / `${VAR}` before anything else, so `$XDG_CACHE_HOME/aoe-worktrees/{repo-name}/{branch}` is an absolute path. An unset or empty variable fails session creation with an error naming it, except `$XDG_CACHE_HOME`, `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME` and `$XDG_STATE_HOME`, which fall back to their XDG defaults under your home directory when unset, empty or relative. Write `$$` for a literal `$`. Only these three settings expand variables, and repo-level config cannot set them.

Variables are read from the process that creates the worktree. For sessions created in the web dashboard that is the `aoe serve` daemon, whose environment under systemd or launchd often differs from your shell, so a template can work from the TUI and fail on the web.

### Bare repos

Bare repos are auto-detected and use `bare_repo_path_template` instead, so worktrees land as siblings inside the project directory.

### Submodules

After `git worktree add`, a checkout with a `.gitmodules` file gets `git submodule update --init --recursive`. Set `init_submodules = false` (or pass `--no-submodules`) for repos vendoring deep submodule trees, where every new session would otherwise sit in `Creating…` for minutes. On delete, AoE runs `git worktree remove`. If Git refuses because of submodules, AoE removes `<main>/.git/worktrees/<name>/modules/` and the checkout, then prunes the stale entry.

## Cleanup

Deleting a session prompts to remove an AoE-managed worktree, or pass
`--delete-worktree`. Manual worktrees and non-worktree sessions are left alone.

`aoe worktree cleanup` asks the Daemon to preview orphaned Sessions in the selected profile
and unused checkouts in the repository at the current directory. Full cleanup
requires the local Unix socket. Use `--sessions-only` to clean up eligible Session
records on a remote Daemon without touching checkouts. Use `--force` to confirm removal.
Cleanup keeps checkouts with uncommitted changes or unreadable status and prints the Git
command to remove them manually. Ignored files do not count as changes.

### Trashing relocates the worktree

Trashing a managed worktree session moves its checkout into a sibling `.aoe-trash/<session-id>` holding directory via `git worktree move`. On the first Trash, aoe marks the registered checkout at the session's recorded path. Retry Trash and automatic reconciliation do not mark a replacement. Purge keeps unverified checkouts and only deletes a branch after removing the session's checkout in that attempt. If relocation fails, the session remains in the trash and its recorded path is unchanged. The default branch is protected as described below. A worktree that another session also uses stays where it is.

Restore can reopen a session on an unverified checkout at its original path without taking ownership. It warns that Delete will keep the checkout and branch. A checkout still at its saved holding path needs the session's ownership mark before Restore can move or claim it. Older Trash has no mark, so one-click Restore is blocked for those rows, too. The files, branch and managed state stay unchanged on refusal. Inspect and recover the files with Git; permanent deletion of that trashed session keeps the unverified checkout and branch. There is no automatic takeover or migration for older Trash.

Restore moves the worktree back to its original path. If you already moved the checkout back there yourself, restore uses it where it is. When a readable submodule `.git` link no longer names its expected Git directory at either location, Restore repairs the parent checkout but leaves that link unchanged and warns with its path so you can inspect and repair it; unreadable or malformed links and failures to write repairs keep the session in Trash. If Trash left the checkout in place and you moved it with `git worktree move`, the session follows it. If other files occupy that path, the session stays in the trash and nothing is overwritten; clear the conflict and retry. If git still records the checkout in the holding directory and another worktree is at the original path, restore refuses that worktree too, and the error says what to do first. The same holds while one of the repository's worktree records cannot be read and aoe finds no record for this session: Trash and restore refuse, and a purge keeps the files and the branch. Restoring leaves the agent stopped. Start it explicitly when ready to resume. Purging a trashed session removes the worktree from the holding directory. If you moved the checkout out of there without git, for example with `mv` and also back to its original path, purge removes only the session: the files, git's worktree record and the branch stay, and the result gives the git commands to finish. For a purge after the retention period, they are in the Daemon log. If other files or another worktree are now in that holding directory, purge keeps them and the branch too, and restore refuses to use them if git records the session's checkout somewhere else. Purge also keeps the checkout and the branch of a session that an older version of aoe trashed, because that version did not mark the checkout as the session's; `aoe worktree cleanup` lists such a checkout once the session is gone. The same holds if git pruned its record of the checkout, but then `aoe worktree cleanup` does not list it: the purge result gives the path. The Daemon reconciles interrupted relocations and publishes the resulting rows to the TUI.

Without Force, purge refuses to remove a dirty owned worktree and retains its session for retry. A checkout that aoe cannot verify is kept regardless of dirtiness; deleting that trashed session removes its record, not the checkout or branch. This is the same for single and workspace deletion. A workspace purge also stops when a sibling was restored, preserving the owner and its shared worktree.

Native daemon clients can abandon a stuck purge using its current reservation generation. Abandon removes the session record and schedules runtime cleanup; it does not cancel a hook or cleanup already underway, and does not start another worktree or branch removal.

**Purging first moves the worktree** to a sibling `.aoe-purge-<session-id>`, marked by an `aoe-purge` file in its git admin directory, which `git worktree list` still shows but aoe hides from sessions, then removes it. A failed removal moves it back. A purge interrupted by a crash is finished on the next purge attempt while its session still exists; otherwise (web deletes remove the session first) `aoe worktree cleanup` lists the `.aoe-purge-<session-id>` checkout as orphaned once no process is still purging it, and can remove it. For a trashed session, a retry keeps any files that git no longer records as its checkout, for example after a removal that failed halfway, and the result names them. Restoring a trashed session also takes its checkout back from an interrupted purge, whether it is still in the trash folder or already in the `.aoe-purge-<session-id>` sibling, and is refused while that purge still runs.

**The default branch's checkout is never removed.** A bare-repo layout keeps
that checkout available to other tooling. AoE refuses to remove it or delete
its branch, reports the refusal, and deletes the session record instead.
Force does not bypass this protection. Detection uses the bare repository's
`HEAD` and every remote's `refs/remotes/<remote>/HEAD`, falling back to `main`
and `master` only when neither identifies a default. Use git explicitly if
you intend to remove a protected checkout.

An external `git worktree lock` is not a deletion guard: AoE unlocks worktrees before intentional removal or moving, including external locks. AoE attempts to lock new worktrees; a lock failure warns without aborting creation.

## Warnings during create

Non-fatal failures surface through one channel instead of aborting the session: a `⚠` line on stderr for `aoe add`, a **Worktree warnings** dialog in the TUI, and a toast plus `warnings: string[]` on the `POST /api/sessions` response for the web.

### Repo hooks do not run

AoE never runs the repo's git hooks when it creates a worktree, because a sandboxed session could have written them. That includes `post-checkout` hooks such as `uv-sync`, `npm install` or LFS smudge installed by pre-commit. Run that setup by hand in the new worktree, or from an [`on_create` hook](repo-config.md#hooks). See [Git config and hooks](sandbox.md#git-config-and-hooks).

### Fetch failures

AoE fetches the selected branch before checkout. Network errors, missing
remotes, SSH failures and timeouts surface as `git fetch <remote> <branch>
failed for <repo>: <stderr>`. If a usable ref remains, creation can continue
from it, although it may be stale. An explicit base with no usable ref fails
with `BranchNotFound`. Multi-repo workspaces report each failed repo.
A single create always fetches fresh. The creates of one batch start
(`POST /api/suggestions/start-batch`) share one fetch of the base per repo.

## File Locations

Configuration and session data live under the app directory; see [File Locations](configuration.md#file-locations).
