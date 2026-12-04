# Live mode

Live mode is a "feels attached" alternative to a full tmux attach: the home view stays on screen (session list, preview, status bar) while every keystroke is relayed to the selected session's pane, so you can watch other sessions' states while you work.

## Entering and leaving

Press `Tab` on a runnable session, or set live mode as your default so `Enter` and a click drop straight into it. **Open a new Session with** makes new sessions open in live mode without changing what `Enter` does. `Ctrl+Q` always leaves, in a single press, independent of the leader below. The status bar shows a `● LIVE → <session>` banner with the exit chord while you are relayed.

Control chords reach the agent: `Ctrl+C` interrupts it rather than quitting AoE, and the banner flashes a brief reminder on each press. To quit AoE, leave live mode first.

Live send works for the Terminal and Tool views too, not just the agent pane: whichever pane is on screen is what your keystrokes reach. Turning on **Live-send when switching view** (Interaction settings, off by default) starts the relay as soon as you switch views.

A structured session has no agent pane to relay into, so its live form is the native structured view: `Tab` opens that view instead of relaying keystrokes, and so does `Enter` when live mode is your default. Its Terminal and Tool views are still relayed, since those panes are real tmux targets. A single click only selects such a row while Structured view is on screen, where there is no pane to relay into; every other row or view starts the relay as usual.

If another window takes live control of the session, from the Web dashboard or another TUI, AoE leaves live mode and the shortcut bar names who took it, followed by the key that takes it back (`Tab`, or `Enter` when live mode is your default). A structured session's agent pane has no live mode, so there the line names no key. With the shortcut bar hidden, a one-time status flash says the same.

A foreground pane preparation may wait behind that session's accepted access
stamp or unread clearing. It is submitted once after the write is acknowledged
and current canonical state is applied. Changing context or authority cancels
the continuation. Other pending lifecycle changes still refuse preparation;
failed or unknown writes are not retried.

Mouse input is forwarded when the pane on screen is a full-screen app that asked for it, so clicks, drags, and the wheel reach tools like lazygit and yazi, and an agent that tracks the pointer receives hover motion. Hold `Shift` to bypass forwarding and use AoE's own selection and copy.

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

## Captured input scope

An error banner is not evidence that a native agent died. Opening or sending to an already-live pane preserves that runtime; an uncertain pane observation refuses the operation rather than choosing Restart. Confirmed missing or dead panes use the governed launch path. Dead-pane cleanup removes the exact owned corpse directly, without briefly respawning a shell or traversing a defunct process tree.

A dead observation can legitimately report an empty PID after a live birth. Cleanup carries that freshly validated dead snapshot forward, correlated to the birth's server incarnation, session and pane; the native removal command still checks the exact current PID/dead state. It never treats an arbitrary missing PID as permission to remove a pane.

Live input is bound when it enters the queue: the native instance's creation and generation, physical profile, original tmux server and pane, and captured transport. Each input batch checks current native authority under lifecycle exclusion. Body, paste and a delayed Enter keep that same target and are checked separately. A failed socket write is not replayed through another channel or a freshly looked-up name. Native effect acknowledgement means transport acceptance, not that the application has read or acted on the bytes.

Preparation also retains its original row and physical profile before it waits. An already-live Agent keeps that physical owner; a missing/dead Agent can use only the selected context captured for that preparation, checked again after launch hooks. The returned target is that operation's own result, never a replacement found by looking up the row after the wait. Unknown or changed preconditions refuse the old action; a new explicit action can capture the current scope. These equality checks do not grant fresh-conversation or retry permission.

The original selected-context digest and physical profile are captured before a send waits for admission. A title or tmux-name change alone does not revoke an otherwise unchanged live physical owner: captured input and Agent readiness query the original server/session/pane IDs, not a newly resolved name. A transport that actually closes still refuses delivery without replay.

An applied live target must still publish a non-empty tmux label together with its physical observation. A renamed label can retain the same physical owner; an absent or empty label is an unqualified target and refuses the waiting preparation, even when an older snapshot carried the physical observation.

After launch exclusions are reacquired, the internal Created receipt retains its own physical observation and is checked against durable creation/generation, never a replacement seen through a stale daemon cache. Created is not a public `/ensure` status: HTTP returns `restarted` after launch and `alive` when reusing the captured runtime.

If required conversation publication is known to have been refused after a new native birth, cleanup is limited to that owned birth under its current reservation and creation/generation fences; peer conversation pins are preserved. An uncertain commit is different: the exact bound store must be reconciled, and a possibly applied or unreadable publication does not authorize destroying the native runtime or replaying the request.

Successful input bookkeeping only updates recency for the captured creation, generation and physical profile. It is not the explicit Access gesture: it does not clear archive, snooze, dormancy, a newer error, or a newer lifecycle state. Restart completion likewise does not merge an old lifecycle snapshot over a peer's newer state.

A native generation can change while the Agent PTY survives, for example when another session-owned terminal is launched or stopped. A stale view therefore stops accepting input even if its output remains live; a freshly captured action can use the surviving runtime. Already accepted bytes are not retracted. The raw `pipe-pane -I` transport and its native mode behavior remain unchanged; fallback sends retain their original physical target.

These fences cover AoE-managed replacement and queued actions. They do not promise protection against arbitrary external `respawn-pane`, external hooks that redirect input, or every externally linked window surviving `kill-session`.

## Captured input scope

An error banner is not evidence that a native agent died. Opening or sending to an already-live pane preserves that runtime; an uncertain pane observation refuses the operation rather than choosing Restart. Confirmed missing or dead panes use the governed launch path. Dead-pane cleanup removes the exact owned corpse directly, without briefly respawning a shell or traversing a defunct process tree.

A dead observation can legitimately report an empty PID after a live birth. Cleanup carries that freshly validated dead snapshot forward, correlated to the birth's server incarnation, session and pane; the native removal command still checks the exact current PID/dead state. It never treats an arbitrary missing PID as permission to remove a pane.

Live input is bound when it enters the queue: the native instance's creation and generation, physical profile, original tmux server and pane, and captured transport. Each input batch checks current native authority under lifecycle exclusion. Body, paste and a delayed Enter keep that same target and are checked separately. A failed socket write is not replayed through another channel or a freshly looked-up name. Native effect acknowledgement means transport acceptance, not that the application has read or acted on the bytes.

Preparation also retains its original row and physical profile before it waits. An already-live Agent keeps that physical owner; a missing/dead Agent can use only the selected context captured for that preparation, checked again after launch hooks. The returned target is that operation's own result, never a replacement found by looking up the row after the wait. Unknown or changed preconditions refuse the old action; a new explicit action can capture the current scope. These equality checks do not grant fresh-conversation or retry permission.

The original selected-context digest and physical profile are captured before a send waits for admission. A title or tmux-name change alone does not revoke an otherwise unchanged live physical owner: captured input and Agent readiness query the original server/session/pane IDs, not a newly resolved name. A transport that actually closes still refuses delivery without replay.

After launch exclusions are reacquired, the internal Created receipt retains its own physical observation and is checked against durable creation/generation, never a replacement seen through a stale daemon cache. Created is not a public `/ensure` status: HTTP returns `restarted` after launch and `alive` when reusing the captured runtime.

If required conversation publication is known to have been refused after a new native birth, cleanup is limited to that owned birth under its current reservation and creation/generation fences; peer conversation pins are preserved. An uncertain commit is different: the exact bound store must be reconciled, and a possibly applied or unreadable publication does not authorize destroying the native runtime or replaying the request.

Successful input bookkeeping only updates recency for the captured creation, generation and physical profile. It is not the explicit Access gesture: it does not clear archive, snooze, dormancy, a newer error, or a newer lifecycle state. Restart completion likewise does not merge an old lifecycle snapshot over a peer's newer state.

A native generation can change while the Agent PTY survives, for example when another session-owned terminal is launched or stopped. A stale view therefore stops accepting input even if its output remains live; a freshly captured action can use the surviving runtime. Already accepted bytes are not retracted. The raw `pipe-pane -I` transport and its native mode behavior remain unchanged; fallback sends retain their original physical target.

These fences cover AoE-managed replacement and queued actions. They do not promise protection against arbitrary external `respawn-pane`, external hooks that redirect input, or every externally linked window surviving `kill-session`.

## Split windows

If the session's tmux window is split, by hand or by an agent that spawns a pane per teammate, the preview composites every pane onto the window grid with borders in the gaps, so nothing is hidden. Two things change while it is split: scrolling history is unavailable, because panes keep independent scrollbacks with no coherent way to stack them, and input still goes to the first pane, so a click or wheel aimed at a neighbouring pane does nothing. Attach to the session to interact with the other panes.

## The VT live transport

The TUI's agent preview and the dashboard's agent terminal render through a persistent VT channel by default: `tmux pipe-pane` streams the agent's raw output into an in-process terminal grid, and on tmux 3.8 or newer your keystrokes travel back over the same socket (on older tmux that socket can crash the server when the agent has just exited, so keystrokes stay on `send-keys`). Compared to the polling path (`capture-pane` scrapes plus a `send-keys` fork per keystroke), echo and streaming output land with near-attach latency, agent clipboard writes (OSC 52) reach your clipboard, and a full-screen agent that brackets its repaints in synchronized output is shown only between brackets, never mid-redraw.

The channel needs tmux 3.4 or newer. A pane that cannot arm one, a grid that could not be seeded or is catching up with a resize, an older tmux, or a non-Unix host falls back to polling automatically: everything still works, with more latency and no synchronized-output hold. A split window is composited from `capture-pane` snapshots, with the TUI preview keeping pane 0 on its VT grid. The paired host and container shells always render from `capture-pane` snapshots, which avoids prompt-paint races. On Unix they arm a raw `pipe-pane` observer that wakes the capture loop on pane output and forwards OSC 52, so an idle shell is not captured repeatedly. If the observer cannot arm, dies, or the pane already has a `pipe-pane` of your own, or the window is split into several panes, they poll on a timer instead.

To rule the transport in or out while troubleshooting, toggle **Live terminal stream** under Settings (Tmux tab, Advanced) or set `[tmux] vt_live = false`. The TUI applies a change on its next capture cycle; web connections pick it up when they reconnect.

Without native access, the TUI agent preview falls back to `capture-pane` and
does not re-arm pane input. This also applies to output-only VT channels on
tmux 3.4 through 3.7. After a disconnect, press `r` to reconnect. If the Daemon
grants native access again, the TUI can arm a fresh channel. It never resumes
a pending arm from the old connection.

## Configuration

Both chords are editable under Settings (Interaction) and in `config.toml`:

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
