# Terminal View

For tmux-backed sessions the dashboard renders the agent's pane as a live terminal in the page, plus an optional paired shell, unless this browser is set to read that Session as cards on the plugin-fed [structured surface](../../structured-view/interface.md#tui-versus-web-dashboard). This page covers both terminals, the [home terminal](#home-terminal) that needs no session, how they are streamed, reconnect behavior, and the close codes you may see when a connection fails. For the structured-view rendering used by ACP sessions, see the [Structured view overview](../../structured-view.md).

![The agent terminal rendered in the browser](../../assets/web/terminal.png)

## Agent terminal

The agent pane is streamed the same way on desktop and on a phone. The server renders the pane and pushes its rows over a WebSocket; the dashboard draws them as real text, so scrolling, selection and zoom are the browser's own. There is no xterm.js and no PTY attach.

The server uses the [VT live transport](../live-mode.md#the-vt-live-transport) for output where available. It sends changed rows and withholds partial repaints from agents that use synchronized output. Otherwise it sends `tmux capture-pane` snapshots, which cannot withhold a partial repaint. In either mode, managed keystrokes and paste use tmux commands that check the pane identity. The terminal debug overlay shows which output transport is in use.

Scrolling up into history widens the window the server sends and surfaces a **Back to live** button; scrolling back to the bottom (or clicking it) returns to the live tail. The agent keeps running while you read.

**Settings > Theme > Font** picks the font for the whole dashboard, terminal included. The default is Geist Sans, with Geist Mono for the terminal and code. Geist Mono and JetBrains Mono (Ghostty's default) ship with the dashboard; common monospace fonts such as Menlo, Fira Code, or a Nerd Font are listed when the device has them installed. The choice follows you to other browsers, and a device without that font renders Geist Mono and says so in the picker. Powerline symbols and Nerd Font icons render with any font: the dashboard bundles Symbols Nerd Font as a fallback and downloads it only when one is on screen.

## Copy and scroll

Scroll and selection need no modifier keys, except over a full-screen app that takes the mouse:

- **Scroll** with the mouse wheel (or a one-finger swipe on touch) through tmux scrollback. Touch scrolling follows the finger like any native list: drag down to look back through history, drag up to head back toward the live tail.
- **Select** by click-dragging across the text, then copy with Cmd+C, or Ctrl+Shift+C (Ctrl+C goes to the terminal). Dragging upward past the top edge scrolls into scrollback and extends the selection.
- **Shift+drag** selects from where you press, even over a full-screen app that takes the mouse, and copies on release, without the blanks that pad each row. Output pauses from the press while the selection stands; **Back to live** or a click elsewhere resumes it.

While a selection touches the terminal the pane stops repainting, so the agent cannot rewrite the text under it mid-gesture. Dragging upward still reaches older scrollback: newly captured history loads in above the held rows. The agent keeps running; the **Back to live** button appears for as long as the view is held, and clearing the selection (or clicking that button) catches it back up. A full-screen mouse agent also gives up its grip on touch gestures while a selection is live, so the selection handles can be dragged.

Mouse-enabled full-screen agents copy through OSC 52 instead: AoE forwards the agent's clipboard event through the live connection to the same browser clipboard path.

Copy relies on the browser Clipboard API, which only works in a secure context: HTTPS (the remote-access tunnel modes) or `http://localhost`. On a plain-HTTP LAN/VPN origin the browser blocks clipboard writes, so the selection stays visible but is not copied. Firefox is best-effort (it lacks the async clipboard write); Chromium and Safari copy reliably.

Agent capture, cursor modes, TTY identity and input stay pinned to the agent pane.
Focusing or zooming a secondary tmux pane does not retarget them.

## Images

Pasting an image or dropping image files onto the terminal uploads each one into the session's worktree and types its path at the prompt. In a sandboxed session, the **Host** paired shell gets the absolute host path. The agent and the **Container** paired shell get the path inside the container. Switching shells or tabs during an upload won't send the path to the newly selected terminal.

PNG, JPEG, GIF and WebP images up to 5 MiB are accepted, and dropped files that are not images are ignored. If an upload fails or is refused, an error names the image and says why its path wasn't typed. The Daemon deletes the uploaded copy after an hour, unless it stops first.

## Paired terminal

Each session can open a **paired terminal**: a host shell (or, for a sandboxed session, one inside the container) rooted at the session's working directory. On desktop it opens as a tab in the right dock, stacked below Diff and the other review panes, so hiding the review panel hides it too; drag a tab to the bottom dock to keep it below the agent instead. On a phone, pick **Terminal** from the header's **⋯**. It stays alive in the background when you switch away. Its terminal 1 is the same shell the TUI opens with `T`, in the matching Host or Container mode.

A terminal tab belongs to the shell it opened, labelled with its session and number (`api · 2`). Selecting another session changes the main pane but leaves the terminal tabs showing their own shells, so you can keep shells from several sessions open side by side. `` Cmd+` `` / `` Ctrl+` `` focuses the selected session's tab if it has one, else opens one; the top-bar terminal icon opens or closes the selected session's tabs and leaves the others. The **+** on a dock's tab strip starts another shell for the selected session; closing a tab other than terminal 1 ends its shell. A tab closes when its session is deleted.

The **⌄** beside it, or `` Cmd+Shift+` `` / `` Ctrl+Shift+` ``, lists every live paired shell across sessions, grouped by session. Pick one to focus its tab, or open a tab for it. On a phone, **⋯ › More panes…** lists the same shells under **Paired terminals**.

On a writable server, opening or reconnecting either paired shell is refused while the session is held by a lifecycle operation such as purge. A live shell is preserved. Host recovery uses the current project directory; container recovery keeps its pinned working directory and reuses minted values while the container remains running.

For a sandboxed session, a **Host** / **Container** control on the dock's tab strip (or the bar above the shell on a phone) switches the shown tab between the two shells, and the tab is marked `host` or `ctr`. **Container** launches the container user's preferred shell, resolved inside the container (passwd entry, then `$SHELL`, then bash, sh). Candidates must be regular executable files and either have a recognized shell name or be listed exactly in `/etc/shells`. Known-compatible shells run in login mode; other authorized shells run plain. Minimal images without `getent` read `/etc/passwd` directly.

## Home terminal

**This computer** is a shell that belongs to no session. It runs on the machine the Daemon runs on, as your user, starts in your home folder and is never sandboxed. The first one keeps running when you close the tab, the page or the browser, until you type `exit`.

On desktop the terminal button in the top bar and `` Cmd+` `` / `` Ctrl+` `` open it in a panel at the bottom of every page without a session: the landing page, a plugin's page, Settings. The panel also has the terminal tabs you opened in sessions. The **+** starts another shell on this computer. Those keep running when you close the page or the browser, but closing the tab ends them. In a session, pick **This computer** from the **⌄** on the terminal's tab strip to open it beside the session's own terminals. The panel stays open or closed as you left it, in that browser. It also closes once every tab in it belongs to a session that was trashed or deleted.

On a phone, **⋯ › Terminal** opens it full screen, and in a session **⋯ › This computer** does. Phones show only the first shell, and Settings and full-width plugin pages have no **⋯** there.

Images can't be pasted into it. A read-only server and CityHall mode don't offer it.

## Reconnect

If the WebSocket drops (network blip, tunnel re-auth, daemon restart), the terminal reconnects on a fast-start retry ladder (200ms, 400ms, 800ms, 1.5s, 3s, 6s, 10s) so transient warm-up failures recover in well under five seconds. A **Reconnecting…** banner shows only once a drop outlasts two seconds, so a phone resuming from the background redials quietly, and not while the dashboard's Daemon unreachable banner already says so. Once the ladder is spent, **Connection lost** offers **Retry**; an exited agent shows **Agent exited** and an ended shell **Shell ended**, with **Restart** instead of looping.

If you restart the same session from the CLI with `aoe session restart <id>`, an open terminal showing **Agent exited** reconnects once the new agent is running. The dashboard does not start another process or replay keystrokes from the old pane.

Keystrokes typed during a redial are not queued for the new pane. If the terminal reconnects during an image upload, the file may already be in the worktree, but the dashboard will not paste its path or caption into the new connection. Check the prompt before pasting again.

### Terminal WebSocket close codes

When the browser fails to reach a working terminal, the disconnect banner shows the close code returned by the server:

| Code | Reason string     | Meaning                                                                                   | Client behavior            |
| ---- | ----------------- | ----------------------------------------------------------------------------------------- | -------------------------- |
| 1001 | `connection closed` | Daemon is shutting down (SIGINT/SIGTERM), or the login ended.                             | Retry with normal backoff. |
| 1013 | `tmux_not_ready`  | Pane did not become capturable within 2s. Usually a benign warm-up on first session open. | Retry with normal backoff. |
| 1013 | `input_unavailable` | The input route could not bind, or the Session is still `Starting` with a launch reservation. Even read-only connections wait for the Daemon to confirm which launch owns the pane. | Retry with normal backoff. |
| 1013 | `capture_lost`    | An established live view lost its pane while the Session lives on (for example a rename or a restart replaced the agent's tmux session). | Redial with normal backoff. |
| 4001 | `pty_dead`        | The pane is gone for good: it exited, its shell was killed, or the Session is Stopped with no tmux session.   | Show "Agent exited" or "Shell ended" with **Restart**. |

## Read-only mode

With `aoe serve --read-only`, existing agent and paired terminals keep streaming output. The dashboard does not create or restart panes, claim ownership, renew ownership heartbeats, resize panes, or send keyboard, paste, or mouse input. Delete and triage actions are hidden too.

Compose drafts remain editable, but Send is disabled. Unsent input and unfinished clipboard gestures do not replay when writing becomes available again. An upload or terminal creation accepted before the policy changed remains accepted.

## On mobile

The phone renders the same live view, tuned for touch:

- **Scrolling is the browser's own scroll**: momentum, rubber-banding, and finger-true tracking, over the pane's real scrollback. For a full-screen agent, whose scrollback lives inside the app, a drag is forwarded to the app as wheel input instead, one line at a time and paced to the app's redraws.
- **Text selection is native**: long-press to select and copy, like any web page.
- **Typing** goes back over the same WebSocket. Tapping the terminal anywhere but on a link opens the soft keyboard, except in a full-screen app with mouse support, where a tap is a click; the **Type in terminal** button above the key row opens it either way. Keys go straight into the agent's own prompt, so its completion works as on a desktop; nothing on the phone mirrors them. While the keyboard is up, the button steps aside for `Typing in terminal` and a Hide keyboard button. While the Agent waits for you, it reads **Reply in terminal**; it never opens the keyboard by itself. Beside it, a Compose button (only its pencil icon on a screen narrower than 390px, or 360px with the arrow joystick off) opens a text box for dictation, autocorrect, and long-press paste, and sends the text as one paste. Its microphone writes what you say at the cursor: your own Speech server writes along about every second, with the words that may still change in a lighter shade; a cloud provider, which bills each second it hears, writes after each pause. A waveform shows that it hears you. Stop replaces the draft with the final text: your own server makes it from the whole recording, since words at a pause come out better that way, and a cloud provider hears only the rest after the last pause, so it bills each second once, unless a piece goes again after an error; ✕ or Escape brings the old text back. The up arrow, in Send's place while you dictate, stops and sends in one press, once the final text is in; if that fails, nothing was heard, or you close the sheet first, nothing is sent. Closing the sheet ends a dictation and keeps the draft. The first tap asks which Speech server to use, as under Settings > Speech; the browser offers the microphone only over https or on localhost. Return adds a line; Send, or Ctrl+Enter or Cmd+Enter on a hardware keyboard, sends. In an agent terminal, Compose shares the Session's draft with the Structured view's message box on this device, so text typed in one view is there in the other; a paired shell's Compose keeps its own draft. Compose sends only the text: files staged in the Structured view stay there. The draft survives switching Sessions and reloading: minimizing the sheet (⌄, a swipe down, or a tap outside it) keeps the draft and the button, or a key row's own Compose key, reads **Draft** with a dot (the icon and the dot on a narrow screen), Send clears it once the text is delivered, and the bin discards it with Undo, until you open Compose again. If the browser won't store the draft, or dictation finishes after another tab saved a newer one, the sheet says **Draft kept until you reload**. Compose is hidden at a password prompt at the cursor: common prompts (sudo, ssh and its key passphrases, git over HTTPS, curl, OpenSSL, passwd, su, gpg, verification codes), also when one wraps onto a second row; an open sheet then hides its microphone and ends a dictation. Switching to another Session ends one too, also while persistent terminals keep the sheet open. A prompt it doesn't recognise isn't detected, and a command at the cursor that merely ends like one (`echo password:`) hides Compose until the line changes. The key row adds Esc, Tab, and paste by default, and ends with Enter while the soft keyboard is closed if the row has room. While the keyboard is open the row also shows a Ctrl toggle. A saved Ctrl keeps its place. Otherwise Ctrl goes after Tab, or first when the saved row has no Tab. A full row gives up its last key to Ctrl: if that is Tab, Ctrl goes first. The toggle also shows while the terminal is focused before the soft keyboard opens. Closing the keyboard hides it and clears a latched Ctrl, unless Ctrl is saved and the key bar is always shown. While the Agent waits and the highlighted choice asks for typed text (Claude's "Type something" or "No, and tell Claude what to do differently", or the labels a plugin declares), that Enter also opens the keyboard so you can type the answer. Pick and order its keys under Settings > Web terminal, where Key bar can also hide the row while the keyboard is closed, in every browser. With a hardware keyboard the soft keyboard never opens, so the row shows while the terminal has focus. While the row shows, its own Compose key replaces the bar's, unless a full row gave up that key to Ctrl; that key is disabled at a password prompt. Toolbar key sequences consume the one-shot Ctrl modifier, including Enter, Ctrl+C, and held repeats. The joystick at the end of the bottom row sends arrow keys: drag from it about 12px or more, and hold to repeat, faster the further the drag. Screen readers and keyboards get four arrow buttons in its place. Settings > Web terminal can hide it. Opening the keyboard never resizes the agent's pane. In an agent terminal with the soft keyboard up, Enter sends the line and puts the keyboard away; Shift+Enter does not, and a hardware keyboard keeps focus. A paired terminal keeps the keyboard up after Enter until you close it.
- **Pinch** adjusts the font size; the pane is resized to the resulting grid once, when the gesture ends.
- **Cycle mode**, in the header's **⋯** while the agent view shows, sends the Agent one Shift+Tab per tap and stays open, so you can tap through its modes. It is offered only while the Agent is running, waiting or idle in a terminal Session: not for a stopped, starting or failed Session, not in Structured view, and not on a read-only dashboard, whose **⋯** has no Session items. A tap is never held for later: while the terminal is reconnecting or another window has control, it sends nothing and the item says why. When AoE reads the Agent's mode line, the item shows the current mode, such as `Now: plan mode`; as of Claude Code 2.1.328 that includes its default mode, `Now: manual mode`. After a tap that sends, the item reads `Now: switching…` until the new mode arrives, which takes a second or two, then a screen reader hears it; if no new mode arrives, it shows the mode again after 6 s. A tap that sends nothing never shows it. An Agent without a mode line shows no current mode.

A "Back to live" pill appears while you are scrolled up; tapping it (or scrolling to the bottom) returns to the live tail. The pane stays mounted while you switch views so the connection and scroll position survive.

The terminal debug overlay shows frame rate, arrival-to-paint latency, the share of updates that arrived as row patches, the viewport geometry and an input event trace. Turn it on for one device in Settings > Logs > Terminal debug overlay, which an installed app needs since it has no address bar, or add `?livedebug=1` to the dashboard URL for one page load.
