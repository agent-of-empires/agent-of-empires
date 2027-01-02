# Live mode

Live mode is a "feels attached" alternative to a full tmux attach: the home view stays on screen (session list, preview, status bar) while every keystroke is relayed to the selected session's pane, so you can watch other sessions' states while you work.

## Entering and leaving

`Enter` or a click on a runnable session drops straight into live mode, and so does creating one. `Tab` attaches its tmux pane instead. To swap the two keys, set both under [`[keybinds]`](configuration.md#keybinds):

```toml
[keybinds]
activate = ["Tab"]
activate-alt = ["Enter"]
```

Leave with `Ctrl+Q`, in a single press, independent of the leader below, or by clicking anywhere outside the live preview. A click on another session moves live mode there, and a click on the live session's own row leaves it. Drags and links inside the preview keep you live, and so does dragging the divider. The status bar shows a `● LIVE → <session>` banner with the exit chord while you are relayed.

A left click in a running terminal gives that pane the keys: the agent, a tool, a plugin page, or either half of the paired terminal split, in or out of live mode. That click is not sent to the program, and what you type while the pane gets ready is held for it, unless you click another pane first. A click never starts anything: in a stopped or read-only pane it does nothing, and if the program ended just before the click, AoE says so and drops what you typed. Dragging selects text without going live; in a split, only in the half that isn't dimmed, so click the dimmed half first.

Outside live mode, resting the pointer on a session's row shows its preview without selecting the session, marking it read, or starting or resizing its pane. A structured session shows a note instead of its transcript. Leaving the list or pressing a key brings the selected session back.

**Terminal** in the command palette is the [home terminal](web/terminal.md#home-terminal): a shell on this computer that belongs to no session. It starts the shell, or finds the one that runs, and goes live. Its row is the last one in the session list and leaves with the selection; **Terminal row** in Settings keeps it there. `Enter` or a click on the row goes live, `Tab` attaches it full screen. It is the shell the dashboard shows first under **This computer**. Both are missing while the Daemon is read-only or in CityHall mode.

Control chords reach the agent: `Ctrl+C` interrupts it rather than quitting AoE, and the banner flashes a brief reminder on each press. To quit AoE, leave live mode first.

Live send works for the Terminal and Tool views too, not just the agent pane: whichever pane is on screen is what your keystrokes reach.

A worker-runtime Session (Structured view) has no agent pane to relay into. With Structured view on screen, `Enter` and `Tab` on such a row offer **Switch to terminal** instead of going live, naming the Web dashboard as the other way, when its agent can run in a terminal. A Web-only Session that cannot only points to the Web dashboard, an archived Session asks to be unarchived, a read-only or City Hall Daemon offers no switch, and a fork still being prepared holds the offer; a fork that failed says so and tells you to restart it. A single click only selects such a row while Structured view is on screen, where there is no pane to relay into. Archived and trashed rows are only selected too. To drive a worker Session from the TUI without switching it to a terminal, open the full Structured view with `aoe acp attach` or the remote picker under `AOE_DAEMON_URL`. The selected row's preview is read-only: it shows Home's approval key (by default `a`, or `A` in strict hotkeys), keeps no view key hints, and sends choice requests and questions to the Web dashboard, or to `aoe acp attach <id>` when the Web dashboard is unavailable in this build or disabled.

If another window takes live control of the session, from the Web dashboard or another TUI, AoE leaves live mode and the shortcut bar names who took it, followed by the key that takes it back (`Enter`). A structured session's agent pane has no live mode, so there the line names no key. With the shortcut bar hidden, a one-time status flash says the same.

If a shell replaces the agent in its pane, AoE leaves live mode within a few seconds, so what you type until then still reaches that shell. It does not notice a shell inside a container, or one that replaced the agent before live mode had seen it running.

A foreground pane preparation may wait behind that session's accepted access
stamp or unread clearing. It is submitted once after the write is acknowledged
and current canonical state is applied. Changing context or authority cancels
the continuation. Other pending lifecycle changes still refuse preparation;
failed or unknown writes are not retried.

If an agent reports a request error but is still running, Live Send can reopen
that same agent without restarting it. The status bar shows **Pinned**:
the preview and input stay on that one pane, even in a split window.
Agent clipboard writes are not forwarded until you leave pinned Live Send.

If tmux restores a shell in place of the agent, **Open**, **Start**, and
**Send** can recover automatically on tmux 3.4 or later. When the shell owns
the foreground of the only pane and no client is attached, AoE can rename
the tmux session and resume the agent. Background helpers keep running.
[Sandboxed sessions are excluded](../api.md#restored-shells-on-start-ensure-agent-and-send).
Find the preserved shell with `tmux list-sessions` on the
same socket under `restored-shell-<server-pid>-<shell-pid>`. If AoE refuses,
inspect the pane before choosing **Restart**. Restart can discard work in it.

Mouse input is forwarded when the pane on screen is a full-screen app that asked for it, so clicks and drags in the pane that has the keys reach tools like lazygit and yazi, and an agent that tracks the pointer receives hover motion. The wheel reaches them outside live mode too; in a split it goes to the half that isn't dimmed. Hold `Shift` to bypass forwarding and use AoE's own selection and copy.

Links in the preview are underlined, and a plain click opens one in your browser, ahead of that forwarding, whenever the preview is on screen. Both a marked-up hyperlink and a bare URL count. Only web links open unless you allow more with [`preview_link_prefixes`](configuration.md#session): with `vscode://file/` allowed, a marked-up hyperlink to `vscode://file/<absolute path>` (optionally `:line` or `:line:column`) opens that file in VS Code. Resting the pointer on one shows its target in the status bar, which is worth a glance: a link's visible text is chosen by whatever is running in the pane. AoE also passes the link to your terminal, so hovering highlights it and your terminal's own gesture still works (and emulators that claim shifted clicks, such as WezTerm and iTerm2, take those before AoE sees them).

When AoE cannot reach a browser you would actually see (SSH, a headless host) it copies the address to your clipboard instead and says so. Set `BROWSER` to override that check, on platforms whose launcher reads it; macOS opens through the system and ignores it.

## The leader menu

Almost every key goes to the agent, so AoE reserves one **leader** chord, tmux-style. The default is `Ctrl+B`.

| Keys | Action |
| --- | --- |
| `Ctrl+B` then `k` | Open the command palette |
| `Ctrl+B` then `b` | Hide or show the sidebar, giving the preview full width |
| `Ctrl+B` then `t` | Switch between the agent and its paired terminal, starting the terminal if needed |
| `Ctrl+B` then `\|` | Split the preview: agent above its paired terminal |
| `Ctrl+B` then `q` | Exit live mode |
| `Ctrl+B` then `Ctrl+B` | Send a literal `Ctrl+B` to the agent |
| `Esc` or any other key | Cancel the menu, send nothing |

While the leader is armed the status bar becomes a which-key menu. Only the leader itself is taken from the agent, and pressing it twice still delivers it downstream, so every other chord, `Ctrl+K` included, passes through untouched. The command palette layers over live mode: `Esc` drops back into the relay, while choosing a command leaves live mode first, so the preview never shows one session while your keystrokes go to another. The sidebar stays as you left it when you exit live mode; click the collapsed strip to bring it back.

The paired terminal split also toggles with `|` outside live mode. In `[session]`,
`split_terminal_height_percent` sets its share of the preview (1 to 99, default 50).
`split_terminal_min_width` and `split_terminal_min_height` set the minimum whole
window size (0 to 1000, defaults 100 columns and 30 rows). Below either threshold
the split is hidden without changing the toggle; Terminal view remains available.
The unfocused split pane is observed without resizing its shared tmux pane.
In Terminal view, scrolling to the newest output keeps the preview at the tail
until the preview target changes.

`Shift+PageUp` and `Shift+PageDown` scroll the preview through the agent's history without leaving live mode; bare `PageUp` and `PageDown` still pass through for agents that page their own UI.

`Shift+Enter` inserts a newline into the agent's input box on kitty-protocol-capable terminals (Ghostty, Kitty, WezTerm, foot, Konsole 24+, Alacritty 0.13+, recent xterm). Elsewhere it submits like bare `Enter`, so use `Alt+Enter` (`Option+Enter` on macOS), which sends `ESC+CR` natively on many terminals, or configure your terminal to send `ESC+CR` for `Shift+Enter`.

## Split windows

If the session's tmux window is split, by hand or by an agent that spawns a pane per teammate, the preview composites every pane onto the window grid with borders in the gaps, so nothing is hidden. Two things change while it is split: scrolling history is unavailable, because panes keep independent scrollbacks with no coherent way to stack them, and input still goes to the first pane, so a click or wheel aimed at a neighbouring pane does nothing. Attach to the session to interact with the other panes.

## The VT live transport

The TUI's agent preview and the dashboard's agent terminal render through a persistent VT channel by default. `tmux pipe-pane` streams the agent's raw output into an in-process terminal grid instead of polling `capture-pane`. Agent clipboard writes (OSC 52) reach your clipboard, and synchronized output keeps partial repaints off screen. Managed terminal input uses separate tmux commands that check the original pane identity before delivering keys or paste.

The channel needs tmux 3.4 or newer. A pane that cannot arm one, a grid that could not be seeded or is catching up with a resize, an older tmux, or a non-Unix host falls back to polling automatically: everything still works, with more latency and no synchronized-output hold. A split window is composited from `capture-pane` snapshots, with the TUI preview keeping pane 0 on its VT grid. The paired host and container shells always render from `capture-pane` snapshots, which avoids prompt-paint races. On Unix they arm a raw `pipe-pane` observer that wakes the capture loop on pane output and forwards OSC 52, so an idle shell is not captured repeatedly. If the observer cannot arm, dies, or the pane already has a `pipe-pane` of your own, or the window is split into several panes, they poll on a timer instead.

To rule the transport in or out while troubleshooting, toggle **Live terminal stream** under Settings (Tmux tab, Advanced) or set `[tmux] vt_live = false`. The TUI applies a change on its next capture cycle; web connections pick it up when they reconnect.

Without native access, the TUI agent preview falls back to `capture-pane` and
does not re-arm pane input. This also applies to output-only VT channels on
tmux 3.4 through 3.7. After a disconnect, press `r` to reconnect. If the Daemon
grants native access again, the TUI can arm a fresh channel. It never resumes
a pending arm from the old connection.

This restriction applies to Live Send and new native attaches. If you already
attached with `Tab`, the native tmux client stays attached and can still send
input when the Daemon stops or loses its connection to the TUI. A read-only
Daemon can refuse a new attach, but it does not revoke an existing one.
To return to the TUI, use the tmux prefix followed by `L` if you switched
sessions inside tmux, or the prefix followed by `d` if you attached from
outside tmux. Reconnect in the TUI with `r`.

## Configuration

Both chords are editable under Settings > Global > Defaults and in `config.toml`:

```toml
[session]
# Leader (prefix) chord for live-mode commands, tmux-style.
# Empty disables the leader, passing Ctrl+B straight to the agent.
live_send_leader = "C-b"

# Comma-separated chords that exit live mode, single press.
live_send_exit_chord = "C-q"
```

Specs are tmux-style (`C-b`, `C-a`, `M-x`, `F12`). A typo in the leader falls back to the default.

`Ctrl+B` is the default because a prefix steals exactly one chord from the agent, and it is the one tmux users already know, leaving candidates like `Ctrl+K` free for the shell. If you run AoE inside your own tmux session that also uses `Ctrl+B`, the outer tmux claims it first: rebind `live_send_leader` (to `C-a` or `F1`, say), and remember that `Ctrl+Q` always exits.
