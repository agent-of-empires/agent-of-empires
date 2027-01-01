# Suggested sessions

Suggested sessions are things worth starting a session for, such as a PR that wants your review or a failing check, published by installed plugins. AoE only lists them. Nothing runs until you start one, and **Start** launches right away with the [preset](#presets) of the suggestion's kind.

Each item has a title, a reason, the plugin that proposed it, and a draft prompt. Plugins decide what to publish; this page covers using them. Writing a provider is covered in the [plugin contract](../plugin-api.md#suggested-sessions).

Suggestions show up in the web dashboard (homepage section, `/suggestions`, and optionally the sidebar) and in the TUI. They are stored per [profile](configuration.md#profiles).

## Without a plugin

Any session can suggest work. Tell an agent, for example: "Look at this project and suggest up to three sessions worth starting next." It calls the `suggest_session` tool of AoE's MCP server, or you run `aoe suggest "<title>" --prompt "<prompt>" --reason "<why>"` (`--project` names a registered Project; `--id` makes a repeat replace the earlier suggestion). The suggestion appears under the **Agent** provider, which is on from the start, and stays across reloads and daemon restarts until you start or dismiss it. There is nothing to refresh: **Refresh** asks plugins only. `/suggestions` and the TUI's list (`S`) show a prompt to paste into a session until something is suggested; the homepage section stays hidden until then.

Plugins add to this list; they do not replace it.

## Setting up

With no provider installed, the web homepage (once a session exists) and the empty `/suggestions` view offer **Set up suggestions** when a featured plugin exists. The sheet installs the sources you tick, runs each plugin's setup checks (✓, `!`, ✕, with the plugin's fix text and **Check again**), and ends with "Suggestions are on". **Finish later** closes it; the plugin stays installed. **More sources in the Marketplace ›** opens Settings › Plugins › Marketplace filtered to plugins that work with suggestions. With no provider, the TUI's list (`S`) says to run `aoe plugin install gh:agent-of-empires/plugin-github` and turn the provider on in the dashboard, and names **Set up suggestions** when the dashboard offers it. With every provider off, it says to turn one on in Settings › Suggestions.

Providers are off until you turn one on, in the setup sheet, in Settings › Suggestions › Sources, or through the API (`PATCH /api/suggestions/prefs` with `provider_enabled`). The sheet turns on each source it installs, and no other. To skip the sheet, install a provider with `aoe plugin install` ([Plugins](../plugins.md)), then turn it on. While every installed provider is off, `/suggestions` (and the homepage section, once it shows) says so and offer **Turn it on** (**Turn them on** for several); a read-only dashboard says it can't turn them on.

Suggestions stay off until you set them up. A **New: suggested sessions** tip shows once in the TUI and the dashboard, saying how to turn them on, while every installed provider is off, or while none is installed and a featured plugin offers them.

## Web dashboard

### Homepage and `/suggestions`

The homepage shows up to 3 suggestions (2 on a narrow screen) under "Suggested sessions", with **View all (N)** linking to `/suggestions`. The section stays hidden until a first suggestion exists, unless a provider reports an error or suggestions setup just finished. Once shown, it stays while the dashboard is open. Turn the section off in Settings › Suggestions.

A provider can group related suggestions into one card. Choose **N related** in the full view to see the other members. Search and filters run first: the highest-ranked match sets the card's position and the provider chooses the lead from the matches. A member from another repo keeps its full source reference. The homepage and sidebar preview only the lead.

Each member has its own draft. Start, dismiss or restore the row you mean; an action never operates on the whole card. **Select all shown** excludes folded rows. Grouped members require a manual start, even with auto start enabled for their kind. A rank change alone preserves dismissals and Session links. A changed draft, including a switch from a combined draft to an individual one, can bring back a suggestion dismissed until its trigger changes.

The full view groups cards by the lead's repo:

- Two header rows: the title with a status line (the count and each provider's "Updated 2 min ago", "Waiting for first results", "Nothing new", "Refreshing…" or "Couldn't refresh: <error>"), **Refresh** and the gear for Settings › Suggestions; then **Search**, **All repos ▾** and **All kinds ▾**. Items from a failing provider stay listed from the last fetch.
- **Search** matches the title, source reference, reason and repo, ignoring case. **All repos ▾** lists the repos with counts. Keys of the form `org/repo` are grouped: the org row selects everything under that org, a repo row only that repository. **All kinds ▾** narrows to kinds such as Review requests. Selected rows combine, and **Clear filters** resets them.
- Source chips (**All**, one per source) appear only with two or more sources, and **Dismissed** once something is dismissed.
- Each repo group has a header with the count that collapses its rows. Rows show `#123` rather than `owner/repo#123`, then the reason once, such as "Review requested", then "by <author>" when the plugin reports one. A repo with no linked Project says so in its header.
- On a phone the title and reason take two lines, and **Start**, **▾** and ✕ keep a 44px tap area. **▾** opens as a bottom sheet.

### Starting one

**Start** runs the suggestion's kind [preset](#presets) at once: agent, view, worktree, sandbox, Yolo mode and the prompt, in the Project the repo is linked to. The Session records the item's own source, when the provider publishes one, and links to that associated record from the sidebar row's provider chip and **Open in <provider> ↗** menu item, and from the source reference on each suggestion row. A Session also offers links carried by its `row-badge` and `row-column` status entries this way, including Sessions not started from a suggestion: the web row menu, a phone's header **⋯**, and the TUI session menu and command palette list each record as **Open <label> in <provider>** (or **Open in <provider>** without a label). There is no New session dialog and no prompt review. A toast names the Session ("Started “<title>”") with **Open**, and the other rows stay usable meanwhile.

If the repo defines [hooks](repo-config.md) you have not approved, Start pauses on **Review this repo's hooks**. **Approve and start** trusts them and starts in one step. Start cannot skip this review, and it asks again when the hooks change.

**▾** next to Start shows what Start will use for this suggestion (Project, agent, view, worktree) and offers:

- **Start with changes**: opens the New session dialog prefilled from the preset, for this one only. A strip above the form names the source and says "issue text not included", which is the default: AoE does not add the item's preview to the prompt unless you turn on the Issue text switch. The editable **First message** under the Project and Agent rows holds the preset's or the provider's draft, which the provider writes and can quote the source, so read it before you launch. The dialog also shows "From the <kind> preset" with an **Edit preset** link.
- **Copy prompt**, **Open in <provider> ↗**, and **Edit the <kind> preset** (Settings › Suggestions).

If the repo has no linked Project, **Start in… ▾** replaces Start. Picking a Project links the repo to it, then starts, so later suggestions from that repo start in one click. It is off on read-only dashboards and in CityHall mode, which cannot save the link.

### Start several at once

Tick the checkbox on each row (or **Select all shown**), then **Start N** in the bar that appears. Up to four items start at once, each with its own presets. A failure stays on its row and the rest continue; a toast counts what started, what waits for a hooks review and what failed. Review dialogs open one at a time as usual.

### Auto start

Off by default. In **Settings › Suggestions**, a plugin kind's preset has an **Auto start** switch (the Agent kind has none: sessions can push more suggestions, so no cap would hold), and its kind row says `Auto start · up to N per refresh, M in flight per Project` while it is on. Turning it on asks first: auto start launches an agent on text written by others (issue and PR content) with no human check, and says so again when the preset has Yolo on, since such a kind is never auto started. Pick a per-refresh cap from 1 to 10 (default 3), and how many Sessions auto start may have running at once in any one Project (1 to 10, default 3). Only the Sessions it started count; ones you start by hand never take a slot.

The switch is per kind, not per repo: turning it on covers every source key that kind publishes, so every repo for the GitHub plugin, every mapped Linear team or project, and the Reminders plugin's Start project. Which item starts is still decided per suggestion by the second rule below.

AoE sweeps the kind as soon as you turn the switch on and again after each provider publish, and starts up to the cap of that kind's items that:

- are not stale or dismissed and have no Session linked yet,
- resolve to exactly one Start project (a linked repo, a mapped Linear team or project, the Reminders plugin's Start project), need no hooks or MCP review, and use a preset with Yolo off and an agent that does not always run in Yolo mode (such as Pi),
- land in a Project still under its in-flight limit: the Sessions auto start started there that are creating, starting or running (including one waiting on you) count, and so does one whose first prompt is still queued for delivery or was handed to its agent and has not finished; a claim whose create a crash left behind holds nothing, and otherwise a Session frees its slot once its first turn finishes or it is idle, stopped, snoozed, trashed or archived. A structured Session parked after repeated worker start failures keeps its slot while its first turn is still queued, until you retry the Session or stop, snooze, trash or archive it. A terminal first-turn claim that status polling cannot classify stops holding its slot after 60 seconds,
- were never auto started before (each item is tried once, even if the start fails).

Turning the switch on spends the current refresh's cap: a kind that has already started its cap since the last publish starts nothing more until the next one. Changing a cap of a kind that is already on does not sweep. A refresh does not raise the in-flight limit: a Project stays at its limit until one of those Sessions finishes, stops, is snoozed or trashed, or until you raise the limit. The next sweep reads the new count.

Nothing starts for a provider that is switched off, and nothing starts when the daemon does not accept changes (not on a read-only dashboard or in CityHall mode). Items left alone show a "Not auto started: <reason>" note while the switch is on; turning it off clears it. A failed start keeps "Auto start failed: <reason>. Start it by hand." on the row until you turn the switch off, and is not retried.

### After starting

The row stops offering Start. It shows "⠋ Running · started 3 min ago" (or "Idle", the session's other status, or "Archived") and an **Open** button. The **⋯** menu has **Start another Session…**, **Open in <provider> ↗** and **Dismiss**. Trashing the session removes the link; archiving keeps it. Only one Session can claim a suggestion: a second Start on it opens the first.

If a start fails, the row shows "Couldn't start: <reason>" and what to do, such as "Docker isn't running. Start it, then try again." **Try again** repeats the same start, and **Start with changes** opens the New session dialog.

### Dismiss and restore

**Dismiss** (✕) hides the item until its trigger changes: the plugin publishing it again unchanged keeps it hidden, while a new trigger, such as a new comment or a changed reason, brings it back. A bar offers **Undo** for 10 seconds, **Dismiss forever**, which hides the item through later triggers too, and on the homepage "Stop suggesting <kind>", which turns that kind off. Dismissed items stay under the **Dismissed** chip, where ↶ **Restore** brings them back and **Forever** makes the dismissal permanent.

### Stale and hidden items

A **stale** item is dimmed and only offers Dismiss: its source closed or changed. It disappears after the plugin has published it stale for 24 hours.

If a provider is switched off, its items are hidden and the view says "<provider> suggestions are hidden because <provider> is off in Settings › Suggestions." with a **Turn it on** link. A read-only dashboard omits the link and says it can't turn the provider on.

## Settings › Suggestions

| Setting | What it does |
|---|---|
| Show on the homepage | The homepage section. |
| Show in the sidebar | A collapsed **Suggested (N)** group at the bottom of the web session sidebar (expanded, it drops the count), above Trash, and a **Suggested (N)** row in the TUI Home list, below the live sessions and above Archived and Trash. Both are absent when there are no open suggestions. Started suggestions are not counted, since the Session is already under its Project. Expanded, the web group lists 3 items and **View all**; clicking an item starts it like **Start**. Off by default. |
| Show where each one comes from | Shows where each suggestion comes from, such as `owner/repo#123`, on web rows and after the title in the TUI list. On by default. |
| Sources | Drag to set which source comes first (Alt+↑/↓ on a focused row, a move-up button on a phone). Each has an on/off switch. A source that uses an agent says so, since it spends your agent usage. A source error can carry a fix button from the plugin. |
| *Source* · Kinds | One row per kind of suggestion, such as Review requests: what it starts with ("Claude Code · Structured view · worktree"), its auto start caps while those are on, a switch to suggest it, and **Edit** for its [preset](#presets). |
| *Source* source settings | The plugin's own settings for its suggestions, such as the GitHub plugin's ignored organizations and repositories. The same settings, saved to the same place, also appear under Settings › Plugins. |
| Advanced › Check for new suggestions every | 5 min, 15 min, 30 min, 1 h or 2 h. A hint sent to plugins; they may refresh less often. |
| Advanced › Linked repos | **Edit** opens [Projects](#projects). |
| Advanced › Dismissed suggestions | **Show** opens the Dismissed filter. |

### Presets

Each kind of suggestion has a preset: what **Start** uses for every suggestion of that kind. **Edit** on a kind opens it with the New session dialog's settings, **Agent**, **View** (Structured or Terminal), **Worktree**, **Sandbox** and **Yolo mode**, plus the **Prompt**. The Project is not part of a preset: it comes from the repo's link, so one preset works across repos.

Until you edit it, a preset follows your new-session defaults (Yolo mode included) and the plugin's own prompt, so a later change to the defaults flows through. The **Agent** is settled in this order: a saved preset's own agent, then the item's Project's `default_tool` (the same agent the New session dialog and `aoe add` start with in that project, set from the project forms, with `aoe project add --default-tool`, `aoe project edit`, `PATCH /api/projects/{name}?scope=global`, or in `projects.json`, so a repository cannot choose the agent), then the profile's `session.default_tool`, else the first detected agent. An item whose repo is linked to no Project skips the Project step. **Save** stores the whole preset for the current Profile. **Reset to <source>'s settings** removes your edits.

The prompt is a template. `{name}` expands to the item's variable of that name; unknown names stay as typed. The editor lists the available variables and previews the result against a current item. An empty prompt starts the session with no prompt, so you type the first message. Kinds whose text comes from other people, such as Mentions and New issues, start the same way, so Start sends their text as the prompt. To read it first, use **▾ › Start with changes**.

### Projects

**Linked repos** pins a source key (for example a repository) to one or more registered Projects. **Start in…** makes the same link. Unlinked keys show "No Project linked". Rules for how a Project is resolved are in the [API reference](../plugin-api.md#project-mappings).

#### Mapping wizard

**Link repos automatically…** under Linked repos, lists every source key in the current suggestions that has no mapping and proposes a Project for it:

1. A Project whose git `origin` is the key (`owner/repo`, ignoring case) is proposed and checked.
2. Otherwise a Project whose name or folder equals the key's last part, ignoring case, `-` and `_`, is proposed unchecked.
3. Keys with no proposal are listed under "No match"; choosing a Project checks them.

Change any proposal with its select, then **Link N repos** stores every checked row as a mapping to that one Project. Saving is refused on read-only dashboards and in CityHall mode.

## TUI

> The TUI keys below are provisional until #4597 settles the key bindings.

**Home.** A Session started from a suggestion offers **Open in <provider>** in its right-click menu and the command palette (`Ctrl+K`) while it is selected, and the suggestions pane keeps `Ctrl+K` for the selected item. With **Show in the sidebar** on (off by default; `h` in the pane turns it on or off), one **Suggested (N)** row sits below the live sessions, pinned with Archived and Trash at the bottom of the list and directly above them. It is absent when there are no open suggestions, unless a provider failed: then the row stays, marked `!`. Selecting the row shows every suggestion in the preview pane, the way the System Health strip shows its view there. Enter, Tab or → moves the keys into the pane, and Esc or `q` gives them back to the row. Vim `l` does not enter it, so `h` (which shows or hides the row) is never mistaken for the way out. `S` (`Ctrl+S` in strict mode) selects the row and moves the keys into the pane from anywhere; with the row hidden it still opens the pane, and Esc returns to the Session you were on. Clicking the pane moves the keys into it, and clicking a row in the list gives them back. If the row goes away while the pane has the keys (`h` hid it, or the suggestions belong to another profile), the pane stays until Esc or `q`, which lands on the row that took its place.

**Pane.** Items are grouped under their repo or Project, each with its source reference after the title and its author as "by <author>" on the reason line, with the author repeated above the prompt in the detail. The divider shows when each provider last updated, and a provider that failed to refresh is named at the top of the list with its fix and the key that retries. Below the divider are what Enter starts ("Starts with Claude Code · Structured · worktree"), the prompt, and the item's source text. While the pane has the keys, its key line shows only the keys for the selected item. Each row leads with the same status glyphs Home draws: `◇` while the item is open and ready to start, the Session's own glyph once it is started (`⠋` running, `⠃` waiting, `⠒` idle or stopped, `⠤` unknown, `✕` error, `▤` archived), and `✕` dimmed for an item no longer open at the source or `⠒` for a dismissed one. A started Session whose first prompt was not delivered shows `✕` in the error color even while it is idle: that marks the held prompt, not an error state of the Session, and Enter opens it. A started suggestion stays listed with its Session's status, and Enter opens the Session.

Strict mode moves the letters by Home's rule: a bare letter takes Shift, and a Shift letter takes Ctrl.

| Key | Strict mode | Action |
|---|---|---|
| `j` / `k` | `j` / `k` | Select |
| Tab, → / ← | Tab, → / ← | Toggle, expand or collapse related suggestions |
| Enter | Enter | With marks, start only eligible marked items still visible and unchanged. Otherwise start the selected item with its preset or open its existing Session |
| `e` | `E` | Start with changes: opens the New session dialog prefilled from the kind's preset and the final prompt |
| `N` | `Ctrl+N` | Another session for the item that does not take its link, so a started item can have more than one |
| Space | Space | Mark or unmark the item. Enter starts eligible marked items up to four at once; a failure does not stop the rest, and one needing a hooks review stays on its row |
| `a` | `A` | Turn auto start on or off for the item's kind. Turning it on asks first, and starts with the default caps (3 per refresh, 3 in flight per Project); change them in the dashboard |
| `z` | `Z` | Dismiss until its trigger changes, or restore |
| `X` | `Ctrl+F` | Dismiss forever, through later triggers. Press it, then Enter to confirm |
| `d` | `D` | Show or hide dismissed items |
| `t` | `T` | Turn on pre-trust, on a Session blocked on folder trust |
| `h` | `H` | Show or hide the Suggested row on Home (the **Show in the sidebar** setting). The pane stays open until Esc or `q` |
| `r` | `R` | Ask providers to refresh, then reload the list. On a read-only dashboard it only reloads |
| PgUp / PgDn | PgUp / PgDn | Scroll the detail: the prompt, then the item's source text |
| `Ctrl+K` | `Ctrl+K` | Open in the provider |
| `?` | `?` | List every key; any key closes the list |
| Esc / `q` | Esc / `q` | Back to the Suggested row |

If the repo has hooks nobody has approved, Enter shows them, with a one-line summary of each MCP server, in a review dialog; approving starts the session and cancelling starts nothing. A hooks review that is out of date (the hooks changed after you read them) shows again. A start that fails shows "Couldn't start: <reason>" with what to do on its row and in the detail until the next try, and Enter tries again. An item whose repo is linked to no Project opens the New session dialog to pick one. A stale item says "No longer open at the source. Dismiss it, or wait for the next refresh." When a started Claude Code Session did not get its prompt, its row says "Prompt not typed" and the detail pane gives the reason. The TUI announces the failure once with **Copy prompt**, which puts the prompt the Start sent on the clipboard; that prompt comes from the item's link, so it is offered for a Session the daemon created as well as one the TUI did. If Claude Code is asking whether to trust the folder, `t` (`T` in strict mode) turns on pre-trust (`pre_trust_agent_folders`, after saying that the repo's own Claude Code settings then run too), and Enter then moves the blocked Session to Trash and starts the suggestion again. A Session started from the New session dialog is not retried: trust the folder in the Session itself. If it is asking to accept Bypass Permissions, open the Session once and accept it.

**New-session dialog.** Only a suggestion gives the dialog a Prompt row; a plain new session sends nothing until you message it. The first turn fills that row at the top, under a line naming its source: "Prompt from GitHub, not checked by AoE", or "Prompt: none" once you erase it. Edit it in place, or press `Ctrl+O` for a small multi-line editor that also shows the item's source text; `Esc` closes the editor and keeps your edits. `Ctrl+P` still opens the focused row's picker. The "Issue text" checkbox appears below the Agent row when the item has source text; it is off by default, and when ticked the text is appended to the prompt at launch and passed to the agent unchecked. The prompt is sent once the agent is ready (typed into a terminal session, or sent as the first turn of a [structured-view](../structured-view.md) one).

From the command line, `aoe add --prompt <text>` (or `--prompt-file <path>`) sets the same first turn. A terminal session (the default) keeps it until its agent starts, with `--launch` or later from the dashboard or TUI. It is typed into a known agent: one whose ready marker AoE can see, or an agent without one, which gets 5 seconds to start instead. `aoe add` refuses the prompt for a shell and for a `--cmd-override` command, and creates nothing; pass `--structured-view` or `--agent` to send it as a structured session's first turn instead.

## Read-only dashboards and CityHall

A read-only dashboard lists suggestions but cannot change anything: "Read-only: suggestions can't be started or changed." The TUI says "Read-only daemon: you can browse, not start or dismiss." at the top of the pane and when a key there is refused, and `r` only reloads. Offline, suggestions stay visible from the last fetch ("Disconnected. Suggestions show from the last fetch; reconnect to start one.").

In [CityHall mode](web-dashboard.md#cityhall-client-mode) the suggestion routes that change anything (start, refresh, dismiss, source and preference changes, preset and mapping edits) are refused server-side, and plugin lifecycle is hidden, so setup and the Marketplace are unavailable. Reading suggestions stays allowed. The [API reference](../plugin-api.md#suggestions-api) lists the exact routes.

## Troubleshooting

- **Nothing appears, "waiting for first results".** The plugin has not published yet. Press Refresh; the first fetch usually takes under a minute.
- **"couldn't refresh, <error>".** The plugin reported a failure and the last items are shown. If a fix button is offered, use it, then Refresh.
- **Setup checks failing.** In the setup sheet, follow each failed check's fix text, then **Check again**.
- **A kind of suggestion is missing.** Its switch under Settings › Suggestions › Kinds, or the whole source, may be off.
- **Start is greyed out.** Read-only or offline, see above.
- **Auto start starts nothing.** It needs its Start project linked (a repo, a mapped Linear team or project, the Reminders plugin's Start project), no hooks or MCP review on it, a preset without Yolo and with an agent that does not always run in Yolo mode, a Project under its in-flight limit, and a provider that is switched on; while the switch is on, the row says which one is missing. Nothing starts before a suggestion is published, so press Refresh.
