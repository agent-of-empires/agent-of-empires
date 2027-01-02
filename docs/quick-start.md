# Quick Start

Assemble the [building blocks](index.md#the-building-blocks) one at a time: a session, then a worktree, a sandbox, suggestions and the dashboard. Each step works without the next.

## Launch the TUI

```bash
aoe
```

`aoe` starts or reuses the local Daemon, which keeps running when you quit; `aoe serve --stop` stops it. If no Daemon can be reached or started, `aoe` exits with the error. If the connection drops later, or a Daemon left over from an upgrade shows as **Outdated**, the TUI says why and `r` retries. Startup and recovery are covered in [Starting the server](guides/web-dashboard.md#starting-the-server).

The first `aoe` opens a welcome screen that asks one thing: whether to work here or in the browser. Here, the new-session form opens next. The browser starts the dashboard and opens its [New Session form](guides/web/dashboard.md#first-run-onboarding) there. Answering or skipping on either surface ends first run on both.

| Key | Action |
|-----|--------|
| `n` | New session |
| `b` | New session from a saved project |
| `p` | Manage saved projects (on a project header, pins it instead) |
| `Enter` | [Live mode](guides/live-mode.md): type to the agent with the list still visible |
| `Tab` | Attach to the session's tmux pane |
| `d` | Delete a session |
| `t` | Toggle Agent / Terminal view |
| `T` | Attach to the session's paired terminal |
| `\|` | Split the preview: agent above its paired terminal |
| `D` | Open the [diff view](guides/diff-view.md) |
| `S` | Open [suggested sessions](guides/suggested-sessions.md) |
| `/` | Search sessions |
| `?` | Full keymap |
| `q` | Quit |
| `Ctrl+b d` | Detach from the tmux session |

These are the defaults. To swap `Enter` and `Tab`, set both under [`[keybinds]`](guides/configuration.md#keybinds).

## Your first session

Press `n`, or run `aoe add /path/to/project`. The path starts on the current directory when it is in a git repo, otherwise on the last project you launched, and empty on a first run outside a repo: type or paste a folder, press `Ctrl+P` for recent projects (`Tab` there browses directories), or `Ctrl+T` for a scratch folder. A terminal session stays **Stopped** until you pass `--launch` or select it and press `Enter`. `Ctrl+b d` detaches back to the TUI (`Ctrl+b L` when aoe itself runs inside tmux), and `t` toggles to a paired shell for builds and git commands. To create sessions on another machine's Daemon, see `--daemon-url` in the [CLI reference](cli/reference.md).

A **project** is a saved path for starting sessions without retyping it: `aoe project add /path/to/repo`, or `p` then `a`, and `b` starts from it. A **group** is a label for sorting existing sessions, set from the rename dialog or with `aoe group move`. See [Multi-repo workspaces](guides/multi-repo-workspaces.md#the-project-registry) and the [sidebar groupings](guides/web/dashboard.md#sidebar-grouping-and-sort). In the TUI, `g` opens Group By and `o` the sort.

## System Health and cost

The TUI's bottom readout and the web sidebar footer show CPU, memory, the
aggregate cost and the running Agent count when **System health strip** is on
in Settings. The TUI's **Open System Health** view (command palette, or clicking
the strip) and the web strip's drill-down show the cost and its window. The
cost covers the stored usage rows in the selected window: **24h**, **7d**
(default) or **30d**.

In the TUI's System Health view, press `1`, `2` or `3` to choose 24h, 7d or 30d.
The choice is saved in `state.toml` and survives restarts. In the web
dashboard, open the strip's drill-down and choose the window beside the Cost
row; each browser remembers its own choice. Amounts in different currencies
are shown separately, never added together. See the
[API reference](api.md#system-health-and-usage) for the health endpoint fields.

## Worktrees

```bash
aoe add . -w feat/my-feature -b
```

Each session gets its own branch and directory. In the TUI, enable Worktree under **More options** in the `n` dialog. Omit `-b` to attach to an existing branch. Deleting the session offers to remove worktrees AoE created. See [Worktrees](guides/worktrees.md).

## Sandboxes, agents and the structured view

```bash
aoe add --sandbox .              # run the agent in a container
aoe add -c opencode .            # use a different agent
aoe add --structured-view .      # turns and approvals instead of a terminal
```

See the [container sandbox guide](guides/sandbox.md), the [structured view](structured-view.md), and [Session resume](guides/session-resume.md) for picking up an earlier conversation.

## Suggested sessions

Ask any agent to "suggest up to three sessions worth starting next", or install a plugin such as GitHub's, and AoE lists the work it proposes. Start one with a single key, or turn on auto start for a plugin's suggestions. See [Suggested sessions](guides/suggested-sessions.md).

## The web dashboard

```bash
aoe serve                  # localhost only
aoe serve --remote         # reachable from your phone over HTTPS
```

`aoe serve` opens the dashboard in your browser, with the same sessions, live terminals and controls; with `--remote`, open the printed URL on your other device. See the [web dashboard guide](guides/web-dashboard.md).

## Next steps

- [Repo config & hooks](guides/repo-config.md): per-project settings
- [Configuration reference](guides/configuration.md): every setting
- [CLI reference](cli/reference.md): every command and flag
