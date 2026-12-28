# Structured View Interface

The structured view renders in both the TUI and the web dashboard. This page covers how they differ, the keybinds, how the composer behaves on desktop and touch, and how the timeline keeps long turns readable. For setup, see [Structured view](../structured-view.md).

![The web structured view composer with mode and model controls, above a stream of tool-call cards](../assets/structured-view/interface.png)

## TUI versus web dashboard

Both surfaces consume the same `aoe serve` daemon over the same HTTP and WebSocket API, so the conversation log, pending approvals, and worker state stay in sync.

- Structured sessions show a `[structured]` badge in the TUI session list, or `unused` once they are [unused](../guides/web/dashboard.md#unused-sessions), and Enter opens the native view. `session.show_structured_badge = false` hides `[structured]`, not `unused`, and returns its width to the title and plugin row badges.
- The local TUI starts or reuses a same-host Daemon at launch or on an explicit reconnect. The TUI connects over a Unix socket. An autostarted Daemon also listens on TCP if `mcp.enabled` or **Web dashboard on autostart** (`serve.enabled`) is on and the Web plugin allows serving. If `--no-autostart` or `AOE_NO_AUTOSTART=1` disables startup and no Daemon is running, the Session list stays unavailable. Run `aoe serve --core-only` in another terminal, then press `r` to reconnect. An explicit `AOE_DAEMON_URL` selects the remote Daemon instead.
- Terminal sessions work in both surfaces: the TUI attaches to the pane and the dashboard streams it (see [Terminal view](../guides/web/terminal.md)).
- The dashboard draws whatever surface that browser asks for, which need not be the Session's runtime: a pane runtime serves a terminal and, where an installed plugin feeds the Session's transcript, cards as well. The choice is the browser's default for every Session it draws, not the Session's runtime, so one device can read cards while another stays on the terminal for the same Session; **Show structured view on this device** and **Show terminal on this device** in the sidebar row menu and the session header menu set it where the runtime serves the surface, **Switch to structured view…** and **Switch to terminal…** open the runtime-conversion dialog where it does not, and **Default this device to structured view** and **Default this device to terminal** in the command palette set it too. Choosing a surface the current runtime already serves changes only this browser's choice; a surface the runtime does not serve opens the runtime-conversion dialog instead. On a phone, selecting a Session raises the keyboard only where the surface it draws has an input: a terminal, or a worker's cards with their composer. The pane's cards carry no composer yet, since every prompt to a pane is queued, so selecting one opens no keyboard and leaves no keys waiting for the agent's terminal. They are lower fidelity than a worker's by construction: they lag the pane and show only what the plugin observes. Without a feed there are no cards, and the browser shows the terminal instead. A plugin enable or disable, or a global or profile `custom_agents` change that alters transcript ownership, re-reads the open Session's document, and a remembered pane predicts cards for a tap only while the revision that confirmed it still stands. A failed surface read does not strand the choice either: the browser keeps the document it is currently showing while the re-read is in flight, retries, and asks again when the connection returns. The browser also remembers which pane Sessions it drew as cards: while that Session's own read is in flight it draws its cards again instead of a terminal that would mount and dial the pane, and a document that resolves the Session back to the terminal forgets it. So a lost connection never leaves a Session that has no cards on a blank panel, and a re-read that takes the cards away drops that feed with them. A pane the browser has moved away from keeps its feed only while the structured-view stack stays mounted: selecting a terminal-only Session unmounts the stack and discards that feed before the pane is opened again.
- Switching views keeps the worktree, files, and commits. An agent whose CLI resumes its ACP session ID (Claude Code among the bundled agents) can resume its native transcript in terminal view only when AoE can bind the ACP ID to a shared native store. An explicit [native-store assertion](../guides/session-resume.md#pinning-or-resetting-a-conversation) can name another store. An ACP ID alone is not store provenance: an unresolved or unshared store is refused before worker teardown. A switch that explicitly chooses `conversation: fresh` starts a new conversation instead. Switching back can reload that transcript. Other agents start fresh under the new view, except that a sandboxed session with a stopped container cannot switch to Terminal view (409 `sandboxed`): start the container first, then switch.
- A structured session with working subagents (running or awaiting input) lists the newest five as display-only child rows under its row in the dashboard sidebar, each with its state, and `+N more` for the rest; a finished child leaves the list. The TUI session list nests the same rows under the session row; a click on one selects its session.
- A healthy structured session shows Idle or Active in the session list, observed through the ACP event stream rather than tmux pane probing.
- The local TUI and local `aoe acp` commands use the same-host daemon's owner-verified Unix socket, not TCP loopback. Kernel peer identity authorizes them without a bearer token or passphrase exchange, including with `--behind-proxy`. TCP loopback grants no local-owner exemption; see [dashboard authentication](../guides/web-dashboard.md#authentication). For explicitly configured TCP or remote endpoints, see [Cross-machine attach](../structured-view.md#cross-machine-attach).
- Same-UID processes are trusted. Namespace, tmux, and protocol checks reject accidental mismatches, not a malicious process running as that user; see the [native transport trust model](../api.md#authentication).

![A narrow TUI session list with the structured badge on, truncating a long title, and off, showing it in full](../assets/structured-view/structured-badge.png)

### TUI keybinds

The view opens with the composer ready. The transcript stays scrollable from the composer, a pending authorization opens a focused approval shelf above it, and the status line keeps the worker state and primary controls visible. The active session's agent, directory, and permission mode sit in a compact card in the upper left; user turns use a `›` gutter and agent replies a `•` gutter, so only modal decisions get a full-width border.

The approval shelf shows the request itself above its buttons: the command or path, which the title has to elide to one line, then the other arguments as `key: value` lines. A command that runs over several lines keeps them. The body is capped at five rows, or fewer on a short terminal, and anything dropped is counted in a `+N more` footer, so read the full request in the dashboard when that footer appears. The question popup shows the lead-in and the question's own detail above the options, plus the highlighted answer's description, so a question reads without opening the dashboard.

| Focus       | Key             | Action                                                |
| ----------- | --------------- | ----------------------------------------------------- |
| Composer    | `Enter`         | Send, or queue if the session cannot accept it yet |
| Composer    | `Shift+Enter`   | Insert a newline |
| Composer    | `@`             | Open the file-mention picker; keep typing to filter |
| Composer    | `/`             | Open the slash-command picker (start of an empty line) |
| Composer    | `Enter` (empty) | Retry draining the queue when idle |
| Composer    | `↑` / `↓`       | Recall queued prompts to edit (caret at start), or move the picker highlight |
| Composer    | `Ctrl+n` / `Ctrl+p` | Move the picker highlight |
| Composer    | `Enter` / `Tab` | Insert the highlighted command or file |
| Composer    | `Shift+Tab`     | Open the permission-mode picker |
| Composer    | `PgDn` / `PgUp` | Scroll the transcript ten lines |
| Composer    | `Esc`           | Dismiss the picker or queue recall; otherwise interrupt a running turn (no effect when idle) |
| Transcript  | `j` / `k`, arrows | Scroll a line |
| Transcript  | `PgDn` / `PgUp` | Scroll ten lines |
| Transcript  | `g` / `G`       | Jump to top / bottom |
| Transcript  | `u`             | Go back to the prompt shown at the top while you read its answer |
| Transcript  | `i`             | Focus the composer |
| Transcript  | `Tab`           | Focus a pending approval card, or the composer when there is none |
| Transcript  | `m`             | Open the permission-mode picker |
| Transcript  | `t`             | Flip Fast mode or Ultracode, when the agent offers them |
| Transcript  | `e`             | Show every thought in full, or collapse to one preview line |
| Transcript  | `a`             | Answer a pending question (single-select forms) |
| Transcript  | `s` / `c`       | Skip / cancel a pending question |
| Transcript  | `o`             | Open this session in the web dashboard |
| Transcript  | `p`             | Open the plugin pane; `Esc` or `p` closes it |
| Transcript  | `x`             | Dismiss the oldest session notice |
| Transcript  | `Esc`           | Return focus to the composer |
| Approval    | `a` / `Shift+A` / `d` | Allow once / allow always / deny |
| Approval    | `Esc`           | Stop the in-flight turn |
| Any         | `Ctrl+C`        | Cancel the in-flight prompt |
| Any         | `Ctrl+Q`        | Leave the structured view |
| Any         | `Ctrl+O`        | Open the session in the web dashboard |
| Any         | `Ctrl+X`        | Clear the prompts counted in the queue strip |
| Any         | `Ctrl+T`        | Stop the newest running subagent; the turn continues |
| Any         | Click the transcript | Focus the transcript |

Approval keys resolve only while the approval card has focus, so typing "always allow" into the composer can never approve a tool.

The **slash-command picker** appears once the composer holds a single-word slash query and the agent has advertised commands; `Enter` or `Tab` inserts `/{command} ` without sending, so you can add arguments. A query matching no command is left alone and sent verbatim. The **file-mention picker** (`@`) lists the session's workspace files, fetched once per session, and inserts the choice as `:file[<path>]`, matching what the web composer sends.

### What the TUI renders

Successful tool calls collapse to one line with their target and, for edits, added and removed line counts; running and failed calls stay expanded. The latest plan is pinned as a single progress summary rather than a new checklist per update. Agent messages render as styled markdown using text attributes only (bold, italic, dim), so they track your theme; syntax highlighting is deferred, and `o` opens the dashboard for full fidelity.

## Tool cards

Tool calls render per kind rather than as one generic line: an edit or write shows the path and a compact diff in your theme's diff colors, an execute shows the command and a bounded output preview, a read shows the path and a content preview, a delete shows the target. Diffs cap at 20 changed lines and previews at 12, with a "+N more" footer. A single patch touching several files shows each file in one card. In the dashboard, Claude's harness tools get dedicated cards too (a tool search shows its query, a background monitor its description and command, a task stop the stopped task id, a send message its target and summary). Other kinds fall back to a generic one-liner.

When a tool returns images, audio, or resources they render inline on the card (a textual placeholder in the TUI), and anything that cannot be shown degrades to a labelled placeholder rather than being dropped.

In the dashboard, links in transcript messages open in a new tab. Local `path:line` references are the exception: clicking one opens that file in the in-app viewer and keeps you on the session. On a phone, the file takes the conversation's place until you close it. A path outside the session's repo is plain text in a message, unless it is an [artifact](../structured-view.md#agent-artifacts); when the agent read or changed that file, its tool card opens it.

## Composer

On desktop, Enter sends and Shift+Enter inserts a newline, in both surfaces. On touch-primary devices plain Enter inserts a newline and the Send button is the only way to dispatch, avoiding accidental partial sends; a tablet with a hardware keyboard keeps the desktop convention. On-screen dictation commits into the composer correctly.

In the dashboard, when Send won't simply send, a line under the composer says what it will do: wait while a new session or a restarted agent starts, or start a stopped session and then send. Once the dashboard finds the Daemon unreachable (a session list check fails), the line says so, and that a message that doesn't go through will be marked in the transcript. A send the Daemon refuses goes back into the composer if it is empty; otherwise (you have typed something new, opened a queued message to edit, or staged a file, another tab has saved a draft for the session, or the session is no longer open) it stays in the transcript marked **Not sent**. A message the Daemon had already stored when its handoff to the agent failed stays in the transcript even after its text goes back into the composer. The dashboard, the native TUI and `aoe acp history` mark it **Not sent**, or **Outcome unknown** if the agent may have acted on it; **Dismiss** then removes only the mark, in that browser. When the queue sends the same message again, only a failure of that new attempt marks it; **Retry send** on a scheduled message adds a separate message, so the earlier one keeps its mark. A send that may have reached the Daemon (a server error, or no answer) stays in the transcript marked **Not confirmed**, since it may still run, and nothing goes back. A marked message says why under its mark, keeps its place as later messages arrive, and has **Dismiss** to remove it; until then it comes back after a reload. One the Daemon never stored is kept only in that browser, for up to 7 days, without its attachments' files. When nothing can be sent, as when a sandbox's container is gone or the Daemon is read-only, the empty field says why instead. A stopped session, a gone container, an out-of-date adapter and a lost connection each also get a card at the end of the transcript with the fix: **Start**, **Recreate container**, the adapter's update steps, or **Reconnect**.

Tapping the transcript leaves the soft keyboard closed; it opens when you tap the composer. While the composer is folded away (see [the dashboard guide](../guides/web/dashboard.md#on-mobile)) it cannot be typed into or focused.

### Attachments

The web composer sends files of any type alongside the prompt: the paperclip button, Cmd/Ctrl+V, or drag and drop. Staged attachments show as removable chips, images with a thumbnail, and a prompt can be attachment-only. One prompt takes 8 files of up to 10 MiB each, 20 MiB together.

PNG, JPEG, GIF and WebP images, MP3, WAV, WebM, Ogg and MP4 audio, plain text, Markdown, JSON and PDF files go to the agent inline when the agent advertises support for that kind. `claude-agent-acp` advertises images and embedded resources; others vary. Every other file is saved under `.aoe-attachments/` in the session's worktree, where git ignores it, and the agent gets the path. If that fails, a prompt you send, also with **Send now**, is refused. One that goes out from the queue by itself goes without the file, and a notice names it. Permanently deleting the session deletes these copies, also from your own checkout. A copy that was changed since stays there, and AoE no longer hides it from git. In a worktree that is deleted with the session, a changed copy that git reports counts as an uncommitted change.

Attachments persist with the transcript and queue alongside the prompt text, so sending one mid-turn parks the whole message until the session resumes. Everything but an image renders as a labelled chip that opens or downloads the file.

### Dictation

The microphone beside Send in the web composer writes what you say at the cursor: your own Speech server writes along about every second, with the words that may still change in a lighter shade; a cloud provider, which bills each second it hears, writes after each pause. A waveform shows that it hears you. Stop replaces the draft with the final text: your own server makes it from the whole recording, since words at a pause come out better that way, and a cloud provider hears only the rest after the last pause, so it bills each second once, unless a piece goes again after an error. Switching to another provider during a recording, such as from your own server to a cloud one, ends it when it next has sound to send, so in silence the microphone can stay open until you stop. The new one gets no sound until you press Try again. A new cloud provider then gets every piece that was not finished yet, also the part whose words already showed as a draft. A new address for your own server applies at once. ✕ or Escape brings the old text back; in a queued message you are editing, the message stays open until the next Escape. Leaving that message, or a Clear that removes it, drops a recording still finishing or waiting to be tried again. The agent's Stop stays while you dictate. The up arrow, in Send's place while you dictate, stops and sends in one press, or saves the queued message you are editing: it waits for the final text, and if that fails or nothing was heard, nothing is sent and your text stays. Try again only writes. If you leave the message box before the final text is in, it isn't sent, and a message says so. The first tap opens the Speech server's setup if none is connected. Browsers give a microphone only to a page opened over https or on the Daemon's own computer.

With your own Speech server, **My words** under **Settings > Speech** lists names and terms it should know. A word can also replace what the server often hears instead: write `pull request` always for `pool request`. The words you used last go along as hints, about 45 of them; replacements work for the whole list. A cloud provider gets none of these words, and nothing is replaced in its text.

Fix the same word in two messages you dictated, and it waits under **Suggested** in My words. **Add** makes aoe always write it your way, **Dismiss** hides it, and a click on the row lets you change it first. Nothing is added by itself, and nothing shows in the message box. aoe keeps only what was heard, what you wrote, a count and a date, on its own computer. **Suggest words I fix twice** turns it off, as does `suggest_words = false` under `[speech]` in the global `config.toml`.

### Voice mode

The waveform button in the web composer, on a phone **Voice mode** under **+**, opens a hands-free loop for a structured session: **listen**, **send**, **wait**, then **speak** the reply and listen again. It uses the browser's Web Speech API, so it needs a browser that provides speech recognition (Chrome and Safari do) and a microphone permission for the dashboard's origin. A browser without that API shows no waveform button (Firefox does not provide it).

There is no confirm step by default: say what you need, and the command is sent once you stop speaking. Recognition finalizes a phrase at every pause, so the panel waits about a second and a half of silence before sending, which keeps a mid-sentence breath from splitting the command in two. The wait only starts once the words on screen are all final: while the engine is still revising the end of the phrase, nothing is sent, and a phrase the engine never finalizes is offered for review rather than sent as its first half. Clear **Send when I pause** in the panel to review each command first with **Send** or **Say again** instead; the choice is remembered in the browser. While the turn runs the panel says it is waiting; when the agent goes idle it reads the reply aloud and returns to listening, so you can keep the conversation going without touching the screen. **End** stops the loop and **Close** dismisses the panel.

A command goes through the ordinary prompt sender: with a steerable agent and a turn still running (the manual path, where the panel is open mid-turn) it joins that turn the same as typing ahead in the composer, otherwise the daemon queues it. Either way the panel keeps waiting through the turn that is already running until its own command's answer is ready, so the previous turn's last words are not read as its reply. It follows its own command by the id the daemon files it under, not by its words: a reply from another client, a reload that renumbers the transcript, or a later prompt landing first does not change which turn it reads. A command the dashboard cannot send ends the loop with the sender's message, instead of waiting for a turn that never started, and so does a queued command the user removes or clears before it drains. An error that was already on the banner when the command landed belongs to an earlier turn and does not end the loop; one that appears after that ends it.

Replies are filtered before they are spoken. Fenced code (backtick or tilde, closed or running to the end of its block), tables, HTML, markdown emphasis and list markers are dropped or replaced with short cues such as "Code omitted", a markdown link is read by its label while a bare URL becomes "a link", and inline code becomes "a file path" when it names a file or a path, looks like a filename such as `Node.js`, or runs longer than 40 characters. What is left is chunked at paragraph and sentence boundaries, so a long answer is read in pieces instead of one utterance. Only the finished turn is read: tool cards, approvals, and questions that need on-screen input are never spoken, and a turn with nothing speakable returns to listening silently.

While the panel is open and the loop is running it asks the browser for a screen wake lock, so the phone does not dim or sleep in the middle of a call; the panel asks again whenever the page is hidden and comes back, and stops holding it once the loop ends or its session is covered. This is best effort: a browser without the Screen Wake Lock API (Firefox, iOS before 16.4) keeps the loop but lets the screen time out, and so does one that has the API and refuses the request, which is a normal refusal rather than an error. The panel can be open and usable without the lock held.

Voice mode runs only while its panel is actually on screen. Switching to another session, opening a file over the conversation, maximizing the right dock over it, or moving the tab to the background stops recognition at once and silences the answer; a reply that finishes meanwhile is held and read when the panel is in front again, not spoken behind your back. Locking the phone relies on the browser suspending the page, which phone browsers do. The loop also stops when the panel is closed, when the session goes offline (reconnecting, stopped, or restarting), or when the dashboard is read-only, which opens the panel with the refusal instead of listening; it speaks with the system voice, and both recognition and playback request the browser's language, falling back to the page language. Recognition audio does not stay on your machine: Chrome sends it to Google's servers and Safari sends it to Apple's, under that provider's policy. Anything you dictate, such as a path or a secret, reaches that provider. An agent that only reads raw audio would need a different transport; this loop sends text.

### Queued prompts

Queued prompts can drain between turns while background tasks or sub-agents continue running. A queued `/clear` waits for that background work to finish before resetting the conversation.

The composer keeps messages the session cannot accept yet:

1. **Mid-turn follow-up.** With a steerable agent (Claude Code on a supported `claude-agent-acp`, see [Troubleshooting](troubleshooting.md)) your message goes into the running turn, the same as typing ahead in the CLI, so nothing is queued and `aoe acp prompt` works mid-turn too. Without steering, while the agent compacts, or for a `/clear` or `/compact` command, the text lands in the **Queued (N)** strip and drains when the agent reports `Stopped`, joined into one combined prompt of at most 8 files and 20 MiB, with the rest in the next turn (a clear or compact command fires alone so it keeps its meaning).
2. **Inactive session.** While the WebSocket is reconnecting or the worker is stopped, submissions are still accepted and parked, and drain once both are back.
3. **Idle-dormant session.** The POST itself is the wake path: the server respawns the worker, holds the request until it is ready, then delivers it.

The daemon owns the queue, so any client reads the same entries and they survive a page reload, a reconnect, and leaving the view. Queued attachment bytes become eligible for periodic cleanup 24 hours after queueing; a drain batch is dropped unsent only when it has neither text nor remaining attachments, otherwise it is sent without the cleaned-up ones.

In a collapsed dashboard queue, the Clear button counts the messages on screen. **Clear 1 shown** targets only the first message. Expand the queue to use **Clear all**. If the expanded queue has more than 200 messages, **Clear first 200** leaves the rest in order. In the TUI, **Ctrl+X** covers the rows counted in the queue strip when you press it. Prompts queued after either action stay queued.

The dashboard can clear a selected message while it is still uploading. Hidden messages keep sending in order. Once Clear succeeds, a late retry from another tab cannot put a selected message back in the queue.

If you press Send while Clear is pending, the composer keeps the draft and its files. An unchanged draft sends when the result is known while you stay in the session. If you leave the session or reload during the wait, you can send the draft yourself when you return. One text does not survive that reload: when another tab has stored its own draft for the session since this page last loaded or saved one, a text you dictated here stays only in this page, so a reload loses it and shows the other tab's draft.

If the dashboard cannot confirm a Clear, it retries once with the same row IDs. Sending pauses in that session and the composer keeps the draft. If the result remains unknown, click **Resume sending** to refresh the queue, then send the draft yourself. The browser won't resend messages marked **Paused**, even if you reopen the chat. Use the row's remove button to discard a paused message.

In the dashboard, a message you send while an earlier one is still being sent waits in the queued strip, where you can edit or remove it. Clear cancels selected waiting messages immediately, even if the server refuses to clear other rows. Each earlier message holds back the next one for at most 15 seconds, plus about 5 seconds per MB of attachments. A waiting message with attachments is lost if you reload the page.

Click a queued row to edit it inline (on a touch-only device, tap it, then ✓ to save or **Cancel** to keep the original), or, with the composer empty and the caret at the start, press `↑` to pull the most recent queued prompt back in; `↑` and `↓` walk the queue and restore your draft once you step past the newest. A banner (TUI: the composer border title) reads **Editing queued message N of M** while you recall, `Esc` abandons the edit, and sending updates that entry in place rather than queueing a duplicate.

### Held and scheduled messages

Open the arrow beside **Send** in the web composer to save a text message for later. Choose a delay or **Pick a time…** to set a send time, or **Hold for later** to save it without a deadline. The Daemon stores the message against this session and can send it with the browser closed. On a phone the arrow shows only while no turn runs, since **Stop** and the microphone fill the row then.

Saved messages appear above the composer. You can edit the text or change its send time, cancel the message, or use **Send now** to make it due immediately. A due message starts its own turn once the agent is idle. If the Daemon was down, it picks up due messages when it comes back. A stopped session must be started again before it can send. If delivery was interrupted and could not be confirmed, check the transcript before retrying.

## Stopping a turn

While a turn runs, the composer shows **Stop**, which sends a graceful cancel; the spinner switches to **Stopping...** with a countdown to the escalation deadline. Some tools (a monitor or `until` loop, a long blocking command) do not honor a graceful cancel, and a **Force stop** button then appears beside the spinner. Clicking **Stop** a second time always escalates too, without waiting for the server to confirm the first cancel, so the button is always a working escape.

Force stop restarts the worker and kills the whole command tree. The agent resumes from its saved transcript on the next prompt, but partial output from the tool in flight is lost, so reach for it only when a turn is genuinely wedged.

## Timeline card grouping

Two kinds of runs fold into collapsible cards:

- **Silent tool work**: consecutive tool calls and thinking with no agent text between them collapse into one "actions" card, however long the stretch. It needs at least two calls and three items counting thoughts. The Thinking blocks stay inside the expanded card, in the order they happened.
- **Consecutive TodoWrite updates**: three or more back-to-back todo updates fold into one card titled "updated N times", showing the latest list while collapsed. A thought between updates ends the fold, so it stays where it happened.

A todo update among real actions, or a sub-agent card, stays its own card and splits the stretch; the actions on each side fold on their own.

In the dashboard, **Jump to latest** immediately moves to the newest output and keeps following through folds and streaming updates. Scroll away to read earlier content without being pulled back by streaming text; reopening the page keeps that reading position. Folding preserves an opened tool card's position; focus the transcript to scroll with the keyboard.

The prompt you scrolled past stays as one line at the top edge while you read its answer. In the TUI, `u` in the transcript goes back to it, and the line needs more than ten lines of conversation. In the dashboard, click the line to read the whole prompt, or its arrow to go back to it. On a phone the line hides while the keyboard is open.

The **Compact tools** toggle at the top of the transcript collapses every tool card to its header for scanning, and new cards arrive collapsed while it is on. The agent's narration stays visible, errored cards stay open, and you can still expand a single card. It is a per-browser preference.
