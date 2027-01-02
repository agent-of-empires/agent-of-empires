# Modes, Approvals & Model Controls

The composer footer is where you steer a structured-view session: the permission mode decides what runs without asking, approval cards gate the rest, and model and reasoning-effort selectors tune the agent when the adapter advertises them. For the surrounding UI, see [Interface](interface.md).

![A destructive-action approval card with a long-press confirmation ring](../assets/structured-view/approval.png)

## Permission modes and YOLO

A session runs in one of the modes its adapter advertises. For `claude-agent-acp` the typical set is:

| Mode | Meaning |
|------|---------|
| `default` | Every Write/Edit/Bash routes through an approval card. |
| `auto` | Claude decides which actions need approval. The default for a new session on `claude-agent-acp` 0.101.0+ when no mode is configured. |
| `acceptEdits` | Edit-kind tools auto-approved; Bash and unknown tools still prompt. |
| `bypassPermissions` | All tools auto-approved (YOLO). |
| `plan` | Read-only; the agent drafts a plan but runs no side-effectful tools. |

Other adapters report their own ids (Gemini's `auto_edit` and `yolo` map onto `acceptEdits` and `bypassPermissions`).

YOLO sessions are unaffected by Auto. To keep Manual, set `mode = "default"` under `[acp.acp_defaults.claude]` (or the dashboard's Default mode control), or set `permissions.defaultMode: "default"` or `disableAutoMode: "disable"` in Claude settings. A model without Auto support starts in `default`.

`[session] yolo_mode_default`, or the wizard's "Yolo mode" switch, asks the adapter to start in `bypassPermissions`. This is best-effort: if the adapter refuses, an amber notice appears and the session keeps whatever mode it landed in. `claude-agent-acp` offers `bypassPermissions` only when `aoe serve` was launched with `ALLOW_BYPASS=1` in its environment; without it, use `acceptEdits` or approve as you go. An Agent that always runs in yolo mode shows the switch locked on.

## Approvals

An approval card appears when an agent wants to run a tool that needs your consent. What the card shows and how it clears depend on whether the Session runs as a Worker or a pane.

### Worker sessions

When the agent wants to run a tool that needs approval, a card appears. **Benign** tools (read, search, list) take a single tap. **Destructive** ones (`rm -rf`, `git push --force`, writes to system paths) take an 800 ms long-press with a confirmation ring, so a single tap is reserved for deny. The web card shows a one-line preview of the call in its header (the command, or the path); a benign approval starts collapsed and a destructive one expanded.

```toml
[acp]
approval_timeout_secs = 300              # a pending approval auto-cancels after this
destructive_require_double_confirm = true
```

The card clears as soon as your decision is accepted, and resolving one that already settled (a concurrent decision, or the watchdog) clears it quietly instead of erroring. An expired approval sends the agent a structured cancellation, so it usually asks again.

During initialization you can answer a live request even before the composer is ready. This does not enable other controls. Stopping, replacing or disconnecting the agent revokes that request.

On a phone, a pending approval, plan or question also shows in a bar just above the composer, which stays while the composer is folded away. A new request never opens anything by itself. **Answer** opens a sheet on the oldest request, with the same buttons as its card (a destructive one keeps its hold), and its arrows step through the rest. **Show in chat**, Escape or a swipe down folds the sheet back to the bar and keeps what you had typed; Show in chat also scrolls to the request's card. On a plan, **Keep planning** declines it and puts the cursor in the composer for your reply.

Some agents put a **question** in the permission options rather than an allow/deny vocabulary (pi's `ask_user_question` sends one `allow_once` option per answer). The daemon spots that (every option carries the same kind, so there is no allow/deny meaning to read) and renders the labels as one button each. **Dismiss** cancels the request rather than answering it, so the agent is never handed an answer you did not pick, and a destructive tool keeps its hold-to-confirm on every answer that would run it. Lists mixing kinds stay on the Allow / Always / Deny buttons.

### Pane sessions

A pane Session's structured surface shows an approval card when its agent plugin both feeds the transcript and declares a reply transport. The Daemon publishes the plugin's pending approval on the Session row, and the dashboard draws the card on the pane Session's own cards surface. The card shows the plugin's prompt title, and offers **Allow** and **Deny** only: there is no Always and no hold-to-confirm. A prompt whose options are answers rather than allow and deny leaves no card here.

Answering the card writes the plugin's reply and sends its declared keys into the pane. A successful response confirms only that the Daemon delivered the reply; the card stays until the provider acknowledges the prompt by no longer reporting it. Until then the card offers **Retry Allow** or **Retry Deny** for the choice you already made, and each Retry sends a fresh reply with a new response id and wakes the pane again. The Daemon records one choice per prompt and refuses a different one, so a Retry always repeats that choice. If the pane could not be woken, the card shows the reason and offers the same Retry. If the reply could not be written, or for any other refusal or unconfirmed answer, the reason is shown on the card and it stays answerable. The card clears when the provider stops reporting the prompt. A pane plugin that declares no reply transport shows no approval card.

### Approving from the TUI home list

Select a structured session and press `a` to answer its first pending approval without entering the transcript. The dialog shows the session, tool, target, and any destructive warning; long text is elided, so open the structured view when you need the full request. `a` allows, `A` allows always, `d` denies; arrows or Tab select a button, Enter submits, Escape closes without answering. Requests whose options are answers rather than allow/deny send you to the structured view, so the home action never picks an answer implicitly.

## Questions (AskUserQuestion)

Some agents ask a structured question mid-turn rather than guessing. The daemon advertises the ACP elicitation capability in both modes (form and url), so with `claude-agent-acp` the built-in `AskUserQuestion` tool renders as a question card, and an MCP server attached to the agent can collect arbitrary structured input through the same card.

- **Single-choice** questions render as radio buttons and **multi-choice** as checkboxes, in the order the agent sent them. An option's explanation renders as a second line.
- A free-text **Other** box shows inside its question, and text typed there answers the question. A required question with a `_custom` box still needs a pick; only a `__other` box can replace it. ACP has no marker for such a box, so AoE goes by the field name: an optional text field that is not pre-filled, named after a choice or yes/no field plus `_custom` or `__other`. If you pick an option and also type, both are sent, and the agent decides how to read them.
- **Yes/no** questions start with nothing selected unless the agent supplies a default. One left unanswered is left out of the answer rather than sent as No.
- MCP forms can add **text** fields (typed by format, so email / URL / date get the matching control), and **number** and **integer** fields, pre-filled with any default the agent supplies.
- **Submit** sends your answers and the turn continues. **Skip** answers nothing and leaves a short note; **Cancel** aborts the tool call.
- Your answer is recorded in the transcript as your turn, so the history shows what you chose.
- A URL-mode elicitation renders as an **Open link** card in the web dashboard, showing the link's host and full URL. The card never opens the link by itself, and only `http` and `https` links open (`http` shows a warning). For ordinary links, **Open link** opens a new tab and confirms that you opened the link, not that sign-in finished. A generic `accept` on a URL request is rejected. If the browser blocks the popup, or a link on the dashboard's own origin opens over the dashboard in the phone app, open the displayed link, return to the card, and choose **I opened the link**. The request stays pending until you confirm. **Decline** and **Cancel** behave as above.
- When the dashboard is not on a loopback host and a sign-in link has an HTTP loopback `redirect_uri` and a `state`, **Open link** leaves the card pending. If the popup is blocked or the phone app opens the link over the dashboard, open the displayed link and return to the card. For this flow the confirmation is **Continue without pasting**, not **I opened the link**. It confirms only that you opened the link.
- If that sign-in ends on a localhost address that does not load, paste the full address into the card and choose **Send address**. The Daemon sends it to the agent's machine only if the return address and state match the original link. A refusal means the Daemon did not forward that submission. If delivery was not confirmed, the listener may already have received the address. Check whether sign-in completed before choosing **Send address** again. While the card is visible, you can still edit the address and choose whether to resend it; the dashboard does not resend it automatically. Forwarding is unavailable in CityHall, for sandboxed Sessions, or for the Daemon's own listening ports. Other remote links keep the usual Open link behavior and show a warning.
- Loopback dashboard addresses, including localhost subdomains and port forwards, keep the existing Open behavior and do not offer paste-back. If a question closes or its agent stops, an address that has not yet been sent will not be forwarded. An address already sent cannot be recalled.
- In the TUI a URL request never opens anything by itself. A toast and a status-line hint mark it pending. `a` in the transcript pane opens a picker with the full URL and the agent's message. Enter on **Open link** opens it in the browser and confirms with `open`, **Decline** declines, and Esc dismisses the picker and leaves the request pending. A failed open toasts and leaves the request pending. After a disconnect or lag, Open keeps the picker open until fresh session state arrives and asks you to try again.
- Required fields and every schema constraint (selection min/max, text length, pattern, numeric range) are enforced before Submit, and the daemon re-validates, so a stale or malformed answer never reaches the agent.

The rich form is web-first. The TUI answers the common case natively: when every required question is single-select, `a` in the transcript pane opens a picker per question and submits the choices (the free-text box is omitted). Forms with required text, multi-select, or number fields point at the dashboard, and `s` / `c` skip or cancel, so a TUI-only session never stalls on a question.

## Notifications and sound

When an approval lands and you are away from the dashboard, two channels fire:

- **Web push**, tagged per request (`acp-approval-<session>:<nonce>`), deep-linking back to the session. It waits `web.notify_wait_for_response_secs` for an answer in AoE, then, unlike status pushes, is not suppressed when the dashboard or TUI is active: focused clients get an in-app toast. Supporting browsers show **Allow once** and **Deny** on the notification itself, with the command or path in the body. `web.notify_show_request_details` hides that detail and `web.notify_inline_actions` hides all approval and question buttons; neither applies while the daemon is read-only. Answer buttons are all or none: one empty, oversized or unfittable option leaves no answer buttons. **Allow once** is offered only when that body names everything it approves: a single-line command that fits, or a read. An edit, write, delete or move, a command with more than one line, one too long for the body or one carrying an argument that changes what runs and the body does not show, and destructive approvals, plan approvals, answer lists and CityHall sessions keep only **Deny** or no button at all, so approving them means reading the request in the session. See [Push notifications](../push-notifications.md).
- **Browser sound**: the dashboard plays the built-in approval chime whenever pending approvals go from zero to non-zero (`[sound] browser_approval_enabled`). It plays client-side because `aoe serve` often runs on a remote box. See [Sound effects](../sounds.md).

## Model and reasoning effort

When the adapter advertises them, the composer footer shows a model dropdown and a reasoning-effort selector beside the mode pill. `claude-agent-acp` v0.39.0+ advertises a model selector for every session, and a reasoning-effort selector when the current model reports `supportsEffort`. Adapters advertising neither show no pickers, by design.

Below the models, the model dropdown has a **Default for new {Agent} Sessions in Structured view** checkbox. Ticking it saves the model this Session is on as the Agent's default model in the Session's profile, so new Structured view Sessions of that Agent in the profile start on it. The Agent is the one the Session's Structured view spawn runs as. For a custom Agent detected as another (`agent_detect_as`) with no ACP command of its own, that's the base Agent, such as Claude Code, when the base has a Structured view adapter, and the default Structured view Agent otherwise. Only that Agent's model changes: its other Agent defaults, and the other Agents', stay as they are. The box shows ticked when the Session's model already is the default, and a toast confirms the save with a link to **Agent defaults** in Settings. If the profile's settings pin the Agent's model (`pin_model`), the row reads **Pinned in Agent defaults ›** instead and opens that setting, since a pinned model can only be changed there. The row is hidden on read-only and CityHall dashboards, which can't write settings.

The chip keeps the previous value until the adapter confirms, so it never snaps back on a slow connection. The effort dropdown's `Default` option drops any session-level pin so the model uses its own budget. A rejected switch (rate limit, transient error) shows an amber non-blocking notice with the adapter's reason, which clears when a later snapshot reports the requested value. The selector list clears when you switch agents but survives `/clear`. How the two underlying ACP channels are normalized is in [Structured View Internals](../development/internals/structured-view.md#permission-modes-and-model-channels).

## Sign-in

When the Agent reports it isn't signed in, the composer footer shows **Not logged in**. Clicking it, or sending a message the Agent can't answer for that reason, shows the Agent's sign-in command with **Copy command**, **Open Terminal** (the host shell, or the Container shell for a sandboxed Session) and **Restart Agent** (not on a read-only or CityHall dashboard), which the Agent needs to read a new sign-in. To use an API key instead, set it (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`) where `aoe serve` runs, restart `aoe serve`, which reads its environment only at start, then click **Restart Agent**: the running Agent keeps the environment it started with across a daemon restart. [Provider credentials](../structured-view.md#provider-credentials) lists the keys each adapter receives, in a Container too.

## Session persistence

Workers and transcripts outlive an `aoe serve` restart, a closed laptop, and a reconnect. In-flight turns continue if the next Daemon can reattach. Use `aoe acp stop <session>` for a graceful stop or `aoe acp kill <session>` to stop only the Worker without a grace period. Kill marks the Session Stopped, drops prompts still queued in the Worker, and leaves its sandbox container running. It never falls back to local Workers if the selected Daemon is unreachable.

An Agent that supports session restoration keeps its context across restarts. See [Structured View Internals](../development/internals/structured-view.md#worker-lifecycle).

AoE keeps an idle Worker running if it cannot verify that the selected conversation was saved. This can defer an idle stop, an MCP reload, or a restart for a Worker update. An explicit stop or restart is still your choice.

If a provider cannot load the selected conversation, reconnecting does not authorize replacing it. AoE keeps the transcript. When the outcome of an interrupted turn is unknown, it holds automatic retries rather than risk sending the prompt twice.

Use `/clear` only to start a new conversation deliberately. Let pending decisions and configuration changes settle first. A timeout does not cancel a reset already sent to the agent. Check the session before trying again.
