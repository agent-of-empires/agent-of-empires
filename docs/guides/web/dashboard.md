# Dashboard & Workspaces

The dashboard is the home screen of the web app: a workspace sidebar on the left, the active session in the main pane, and a top bar with global actions. This page covers the layout, creating a session, and keeping a long session list under control. For running the server and auth, see the [Web Dashboard overview](../web-dashboard.md).

![The dashboard with the workspace sidebar, session summary, and status glyphs](../../assets/web/dashboard.png)

## Layout

- **Workspace sidebar** (left) starts with **New session** and **Search** (the command palette, also **Ctrl+K**, **⌘K** on a Mac), then lists every session grouped by repo, with a live status glyph per row; the open session's row is a filled pill. On a phone it is a drawer (see [On mobile](#on-mobile)). On wider screens, drag its right edge to resize it: below the minimum width it snaps to a compact rail of glyphs and short titles, and further still it closes, until the top-bar toggle reopens it as it was. Focus the edge to resize it with the arrow keys, **Home** for the rail and **Enter** to collapse to or restore from the rail; double-click it to reset the width. With no sessions, it shows a hint and a **New session** button.
- **Main pane** shows the selected session: the agent terminal (or structured view), with the review panel (right dock, the paired terminal stacked below its review panes) reachable from the top bar.
- **Top bar** names the open session as `project / title` on desktop (elsewhere it carries the command-palette trigger), then the terminal and review panel buttons and the overflow (three-dot) **More options** menu.
- **Home screen** (no session selected) shows the AoE logo and a count of running, waiting, and error sessions. With no sessions yet, it is one line with a **New session** button. Plugin home panes come first, then Suggested sessions. Outside read-only mode, the **New session** and **Docs** cards show only until a home pane or a suggestion fills the page; New session stays in the sidebar and on `n`, and Docs in the **⋯** menu.

### Side panels

The review panel (the right dock) and the terminal start closed. The top bar has a button for each: the review panel button opens Diff when the panel is empty and, while the panel is closed, shows how many files had changed when you opened the Session. The chevron beside the review panel button opens a menu that opens or closes Diff, Files, Background and plugin panes. A Session keeps the panels you open or close in it, in that browser. Terminal tabs open in the right dock below the review panes and are the exception: each shows one Session's shell and stays open as you switch Sessions (see [Paired terminal](terminal.md#paired-terminal)). **Settings > Layout** sets the defaults; they apply to every Session whose panels you haven't changed.

The right dock is the Session's review panel: **Diff**, **Files**, **Background** (structured-view sessions) and plugin panes, in that order. Picking a file in Diff opens it in the main area with an **Agent | <file>** tab strip above it: **Agent** returns to the session without closing the file, the file tab brings it back, and **×** closes it. Picking another file replaces it. Files opens a picked file inside the pane, with a back button to the file list. The **maximize** button on the right dock's tab strip lets the dock take the whole main area until you restore it; a reload restores it too. Between 768px and 1100px of window width, and in a wider window where a sidebar or a plugin page leaves the session less than 680px, the right dock opens as a sheet over the main area instead of a third column; **Escape** or a click outside closes it, and picking a file in Diff closes it to show the file.

The Diff pane's **Branch | Uncommitted** picker sets what the working tree is compared against: **Branch** (the default) shows the branch's changes since it left its base branch, which the base picker beside it chooses; **Uncommitted** shows what isn't committed yet. Untracked files count as changes in both. The file list, the open file and the changed-file count follow the picked comparison, and this browser remembers it per Session.

### Status glyphs

Each sidebar row carries an animated braille glyph encoding the session's state: a spinner of dots while **Running**, an orbiting dot while **Waiting** or **Creating**, a slow breathe while **Starting** or freshly idle. Errors render in the error color. The frame is offset by each session's creation time so rows don't pulse in lockstep.

**Symbol legend** in the **⋯** menu opens a legend of every glyph and mark: the status glyphs, Unread, Pinned Session, Project, Pinned project and the Group dot. It's a popover on desktop and a sheet on a phone. Hovering a glyph or mark with a mouse shows what it means, and a row that needs attention for another reason adds that on a second line. With a row focused from the keyboard, its glyph's meaning shows too, along with **Press Enter to open**. Animated glyphs in the legend hold still when your system asks for reduced motion.

An Error row's tooltip shows the first line of the error AoE recorded for the session, or says that none was recorded. Opening a Terminal view session in Error doesn't restart it. It shows that error in full, with **Copy error** and **Restart**, so on a phone you tap the row to read it.

### Errors

When something fails, a red line under the top bar says so for about 10 seconds. After that a red number stays in the top bar, beside the **⋯** menu. Click the line or the number to see every error with its time and how often it happened; **×** closes one and **Clear all** closes them all. Reloading the page or signing out clears them too. The list keeps the newest 50, plus older ones that still offer a button such as **Reopen**. When the connection drops, the network errors from just before it are removed, since the **Disconnected** bar says the same.

A message that could not be sent is marked in its session. If you have left that session by then, the red line names it and has **Open session**. The sign-in pages show their errors themselves, not in the red line.

## Editing project files

Editing is off by default. Enable **Settings > Layout > Edit project text files** in the browser, then open an existing file in **Files** and select **Edit**.

- Save or Cancel in the viewer. Ctrl/Cmd+S and Esc apply only while the text area has focus. Confirm before leaving the edited view with unsaved changes; changing another pane does not ask. Unsaved text survives resizing or rotating across the phone layout. Resizing does not duplicate or cancel a pending save.
- Existing UTF-8 text files up to 5 MB only. Read-only dashboards, out-of-project transcript files, and Sandbox folders backed by separate volumes and individual file bind mounts stay read-only with a reason. Files are unavailable in CityHall mode.
- Saves retain consistent LF, CRLF or CR endings and the edited text's trailing newline. Mixed endings follow line position and can shift after lines are inserted or removed.
- Saves retain ordinary file permissions and clear special permission bits.
- Saves use a [verified atomic exchange](../../api.md#get-and-put-apisessionsidfile). A conflict keeps your draft; copy your edits or reload. If another writer prevents restoration, check the reported `<filename>.aoe-conflict[.N]` recovery file beside the original. The editor polls for external changes while open.
- Filesystems without atomic exchange support disable editing with a reason. An uncertain-save error means the write may already be on disk; check the file before retrying.
- Temporary Sandbox verification failures pause saving and show a reason. Saving resumes when verification succeeds, keeping the draft.
- Turning editing off hides the editor and parks unsaved text. Turn it back on to resume the same draft and opened version.
- Trash and permanent deletion ask before discarding unsaved drafts, including parked drafts.
- After saving, optionally draft a note in Structured view without submitting it. Terminal view shows a reminder to tell the agent.

## Creating a session

The **New session** wizard asks where and with what the session runs. Labelled rows lead the form: **Project**, **Profile** when there is more than one, and **Agent**. Each opens its details in a panel, and **Cmd/Ctrl+Enter** launches:

- **Project**: pick the working directory from the Recent tab or browse for one. **Scratch** starts in a new folder that is deleted with the session, in one click. The Recent tab lists your registered Projects under a "Projects" section above the directories of your recent sessions. The recent list keeps a project around after its last session is deleted, so you can quickly start there again; entries whose directory no longer exists are dropped.
- **Profile**: the Profile the session uses. With none picked it names the one the Daemon runs, for example "Server default (work)". The row also shows when the selected Profile was deleted and only one is left.
- **Agent**: the tool, plus instructions, command override, and extra args. When it isn't installed where aoe runs, a note under the row gives its install command.

A session that opens in the Structured view also offers an optional **First message** under those rows, sent as its first turn; leave it empty to start idle. **Enter** adds a line. A Terminal view session has no First message, since an agent's startup prompts can swallow typed text: you type the first task once it starts. Switching to Terminal view, or to an agent without a Structured view, hides the field and sends nothing; switching back restores what you typed. With a project chosen, the First message has focus; otherwise the **Project** row does.

**More options** holds the rest, at their defaults until you change them. While it is folded, the settings in it that are on are listed beside it, and they are still used. It starts folded every time the form opens. It opens by itself when something in it needs you: a failure that blames the Sandbox, a Sandbox or Worktree that is on but can't be used, or a prefill (a suggestion, a Group's New session) that turns on one of its settings.

- **Title**: auto-slugifies into a worktree branch name unless you edit the branch. Left empty, the session is named after the first line of the First message (up to 50 characters), and its worktree branch after that; with no message it gets a generated name.
- **View** (Structured or Terminal), **Yolo mode**, **Worktree**, and **Sandbox**; the Worktree and Sandbox rows open their branch, base, image, and env options.
- **Group**: search existing groups, including empty groups, or select the create row for a new name; surrounding spaces are trimmed on selection and `/` nests groups. Counts show sessions directly in the group, excluding archived and trashed sessions. Escape closes the suggestions without closing the wizard.

Choosing a Profile in the **Profile** row seeds these defaults; switching profiles after you have edited a field asks first. Once the daemon accepts the create, the wizard closes at once and the session opens on its own starting state, with the running `on_create` hook and its output, until it is ready. A session left creating by a daemon restart says its outcome is unknown and offers **Delete**.
If the daemon refuses the create, the wizard stays open and says what failed and at which step. For a Sandbox or Project failure, it outlines the Sandbox or Project row that caused it. It offers the fixes that apply, such as **Retry** once the container runtime is running or **Launch without Sandbox**. Its reference finds the failure in `debug.log`. A create the daemon refuses after the wizard closed shows a notice whose **Reopen** brings the wizard back with the same form, unless the connection dropped while it was sent.
Renaming a profile in either Settings surface refreshes the served-profile
authority before an implicit wizard reads profile settings or projects. Failed
refreshes keep Launch disabled and offer Retry server profile without discarding edits.

Closing a plain New session without launching keeps what you entered (the First message, project, Profile, agent, and any More options you changed, except environment values, extra args and a command override, which can carry secrets) as a draft in this browser; the next plain New session opens with it, and launching clears it. Anything you change while a launch is still running was not sent, so it stays as the draft. The draft's own changes win over the profile's defaults; everything else opens on them. A suggestion's form, or one reopened from a failure, neither uses nor replaces the draft.

A plain New session opens on the project you last launched from this browser, or on Scratch if that session was a scratch one. With nothing to remember it picks your only registered Project, if there is just one; otherwise the Project row reads **Choose a project**, and Launch opens the Project panel instead of creating the session.

A suggestion's **Start with changes** fills the **First message** with its editable prompt, shown in either view and focused; it is sent to the agent once it is ready. In the Terminal view a custom agent, or one with a command override, never receives it, so the form says so under it. See [Suggested sessions](../suggested-sessions.md).

## Command palette

The palette (top-bar button or keyboard shortcut) is a fuzzy launcher for global actions: jump to a session, open settings, start a session, toggle the right panel. With a session open, **Show only this Session** and **Open in its own window** do the same as the session menu entries in [Showing one session](#showing-one-session); "focus" and "pop out" find them too. In such a window, **Show all Sessions** returns to the regular view, and the commands that switch or create sessions are left out.

When an embedded agent or paired terminal, or the structured-session composer, has keyboard focus, press `Ctrl+Q` to return focus to the active session in the sidebar. In the session list, **j** and **k** move down and up like **↓** and **↑**.

With a session row or Group header focused, use **↑** and **↓** to move through visible headers and rows without opening one; press **Enter** on a row to open it. On a Group header, **Enter** or **Space** collapses or expands it, **←** collapses it or, once collapsed, moves to its parent header, and **→** expands it or, once expanded, moves to its first row. **←** on a row moves to its header. The **Hidden** and **Snoozed & archived** toggles work the same way, as the headers of their rows. **Shift+F10** or the **Menu** key opens the header's menu. While a sidebar filter is active, every Group stays expanded: **Enter**, **Space** and **←** don't collapse it, and **→** moves to its first row. **Tab** stops once on the header itself, then on its **+** (New session) button; compact mode hides the **+**. When **Archive all** empties a Group, focus moves to the next Group header, or, for the last Group, the previous one; hiding the only Group moves it to the **Hidden** toggle.

Individual settings appear under `Settings`: a writable toggle flips inline with a toast, while read-only servers and settings needing elevation open the settings view instead. The Settings header has its own search box (the TUI settings screen uses `/`) that filters across every tab.

## First-run onboarding

On a writable dashboard, the first visit to `/` opens the New Session form, and opening it ends first run (`setup_finished` in `state.toml`). Until an agent is installed, `/` shows the dashboard as usual and first run waits. Read-only and CityHall dashboards skip it. Agent hooks are asked about at launch: a launch refused for them offers **Allow and launch**, which asks for the passphrase first when one is set.

A banner asks whether to share anonymous usage counts until you answer it; **Share** opts in and **×** declines. It never shows when `DO_NOT_TRACK` is set. Change the answer later in Settings > Usage data.

An **Out of date** banner shows when the `aoe` binary was replaced by one that needs a newer schema than the running Daemon. **Restart** restarts the Daemon through the new binary, and Sessions keep running. On a Cloudflare quick tunnel it asks first, since the tunnel gets a new address. A read-only or CityHall dashboard, or a Daemon that can't restart itself, shows `aoe serve --restart` to run on the machine running AoE instead.

The TUI's first-run welcome writes the same record. Picking the browser there starts the dashboard and opens the New Session form in the folder `aoe` ran in, unless that is your home folder, and ending first run on either surface ends it on both.

The tip of the day opens on its own only once you have created five sessions, so a new user's first visits stay uninterrupted. **Tips** in the top bar menu opens it any time.

Once a session exists, while no plugin that provides suggestions is installed and a featured one exists, the homepage shows a one-line hint. **Set up suggestions** opens a sheet that installs the featured providers you pick, then shows each plugin's setup checks (with its fix text and **Check again**). **More sources in the Marketplace** opens Settings > Plugins > Marketplace with the Suggestions filter on (`/settings/plugins?marketplace=suggestions`). The hint is skipped on read-only and CityHall dashboards, and when the homepage section is off in Settings > Suggestions. Dismissing it stores `aoe-suggestions-hint-dismissed` in the synced web UI state, so it stays hidden on your other devices.

## Sidebar grouping and sort

The **List options** button (sliders icon) beside the **Sessions** label holds the sidebar's view in one menu: **Group by**, **Sort by** and **Show filter bar**, with a ✓ on each current choice. Its tooltip says the current view, for example "List options: grouped, sorted by name". The label reads **Sessions** whatever the grouping. The grouping and sort are shared: the TUI and every browser on this server show the same pick, and a change made in one shows up in the others without a reload. When a change made in the TUI moves the rows on screen, a notice says so, for example "Sort changed in the TUI".

Each project header shows the project icon next to its name and, while collapsed, a count of the sessions it holds. Group headers and the Snoozed & archived section count their sessions the same way, only while folded; the folded Projects section counts the Projects it lists. Hovering the header swaps the icon for a fold chevron and shows its **+** (always shown on touch screens); clicking the header collapses or expands the project's sessions.

![The sidebar view menu](../../assets/web/sidebar-grouping.png)

**Group by**:

- **Repository** (default): a header per git repository, with your Groups nested inside it. Sessions in no Group sit directly under the repository header. A Group named after its repository has no header of its own; its sessions sit under the repository header with the ungrouped ones, in the TUI too. A session split across Groups appears once per Group.
- **Groups**: a header per user-defined Group, assigned in the TUI rename dialog, with `aoe group move`, or via **Move to another group** below. Ungrouped sessions sit in an **Ungrouped** bucket at the top, as in the TUI; while no other Group shows, they are listed without that header.

**+ New group…** ends the Group by list, below a divider, under either grouping. It asks for a name (`/` nests it) and at least one Session of one profile, with the open Session checked, and creates the Group with those Sessions in it, so no Group starts empty.

A child session (`aoe add -P <parent>`) sits indented under its parent, at any depth, under either grouping and every sort; children of one parent follow the current sort. Under Newest first and Last activity a parent takes the place of its best child, so a child waiting on you brings its parent up with it. A child is listed at the top level instead while it or its parent is pinned, while its parent is under another header, filtered out, hidden, snoozed, archived or trashed, or while it is hidden, snoozed or archived itself, so pinned rows stay first. A row holding several sessions of one worktree is nested only when all of them name the same parent. A row brought back to the top level by a filter takes its place under the current sort. Under Custom, a row dropped among another row's children moves before or after that whole family, depending on the drag's direction, and a child is dragged only among its siblings; dropped anywhere else it stays where it is.

Collapse state is tracked per grouping and is not shared with the TUI.

**Sort by**:

- **Custom** (default): the order you set by dragging. Press and hold a row to move it within its header, or press and drag a repository header (there is no separate handle) to move the whole repository. Press and drag a Group header to move it among the Groups that share its parent, under either grouping. Groups follow each profile's Group order, which the TUI shows and moves too; ones never arranged follow by name. A Group shared by two profiles does not move, and a drop that cannot be made snaps back with a notice saying why. Rows and repository headers you never moved sit on top, newest first. The order is the one the TUI uses, stored in `workspace-ordering.json` and, for Groups, each profile's `groups.json`. While a move is saving, another drag is refused with "The last move is still saving".
- **Newest first**: rows by their newest session, newest on top, and headers by the newest session under them that is not archived or trashed, as in the TUI. Switching sorts keeps the Custom order.
- **Last activity**: rows with a session waiting on you first, then a running one, then by the most recently used session (opened, went idle or created), latest on top, and headers the same way by the sessions under them that are not archived or trashed. Rows move as sessions are used; the other sorts hold still. Switching sorts keeps the Custom order.
- **Name**: rows A to Z by title, headers by name, ignoring case.
- Plugin sorts, when a plugin offers one, are listed below and apply only in this browser, which remembers your pick across reloads until you pick another sort. Dragging is off while one applies. The TUI keeps its own sort and its title says a plugin sort is on the web.

Under Newest first, Last activity or Name, dragging a row or a header switches to Custom, starting from the order on screen, Group headers included, so only what you dragged moves; the "Switched to Custom" notice offers **Undo**, which puts back the orders that drag rewrote and the previous sort, until the notice closes or the order or sort changes again, here or in another Client. When another Client changed the order first, Undo keeps that change and says so. When no Group order can keep the headers where they are, for example Groups of several profiles, the drag is refused and asks you to pick Custom first. When the switch fails the order is put back with a notice, unless a write may have saved, in which case the list shows what the Daemon holds.

Pinned rows stay at the top of their header under every sort. The Multi-repo and Scratch headers stay at the bottom. Header drag is off while a filter is active, and every drag is off while a plugin facet filters the rows. On a read-only Daemon or in CityHall client mode the menu still opens on the current choice, with the options dimmed but still reachable with the arrow keys and a line saying why: "This Daemon is read-only." or "Managed by CityHall.". In CityHall mode the row and repository order are fixed too, but Group headers still move under Custom and **+ New group…** stays available.

**Show filter bar** opens a text filter and a **Needs you** toggle, which shows only the rows with a session waiting on you, in error, flagged urgent, flagged by a plugin, or finished and not yet seen (while the unread indicator is on), under their headers, and hides the "Snoozed & archived" footer. The Needs you chip shows how many sessions need you, whatever the text hides. The **Filter** button beside the field opens checkboxes by **Status**, **Agent** and **Project**, each with how many sessions it covers, counted as the result line counts them (an expanded row's archived and snoozed sessions included, the footer left out), plus a section for each filter a plugin adds. **Waiting** under Status is that status alone; Needs you also covers errors, urgent and plugin flags, and unread sessions. Options in one section combine with OR, and sections combine with AND. Status, Agent, plugin filters and Needs you must all pass on one session of a row; the text matches the row as a whole (its name, path, branch, agents or session titles) or its header names, and Project matches the row's path. A Project option names the registered Project for that path, or says the path isn't one. Each option that's on shows as a chip after Needs you; its ✕ turns it off. While any filter is on, a line under the bar says how many sessions show ("1 of 12 Sessions"; with Needs you or a menu option on, the ones that pass) with **Clear all**, and each folded header counts its rows' sessions as the line does (with Needs you or a menu option on, only the ones that pass, though an expanded row still lists its other sessions), while its badges count only the rows it shows. Escape clears the text first; Escape in an empty field closes the filter, which clears every filter in it. While the sidebar is hidden, the sidebar toggle shows how many sessions need you, counted the same way as the header counts.

**Counts in the sidebar.** The sidebar button (while the sidebar is closed, and always on a phone) and the headers show how many sessions need you: those the Needs you filter lists. To hide these numbers, turn off **Settings > Layout > Show counts in the sidebar**. Each row keeps its status glyph, a folded header keeps its plain session count, and the Needs you filter, with the number on its chip, and notifications work as before.

**Move to another group.** Open a session row's actions (see [Triage](#triage-pin-archive-snooze-ignore)) and choose **More > Move to another group**. The dialog lists the profile's existing groups with the current one highlighted: pick one, or type a new path to create that group. **Remove from group** (or clearing the field) drops the session back to **Ungrouped**. With the list open, Enter picks the highlighted group and a second Enter saves; Escape closes the list, then the dialog. Group paths use `/` for hierarchy (e.g. `work/projects`). Hidden in read-only mode.

**Add project.** Attachment results stay open through Multi-repo regrouping.
Warnings and a failed worker restart remain visible until dismissed.
Accepted notification picks also survive collapse, filtering and
navigation to Settings. They retain exact sessions and runtime epoch, never
replay against replacement sessions or a replacement daemon.

## Triage: pin, archive, snooze, ignore

A session row's actions open from the **⋯** at its right (desktop, outside the compact sidebar; shown on hover, on keyboard focus and on the open row), a right-click, **Shift+F10** or the Menu key on a focused row, or a long-press on touch. In the compact sidebar, use right-click, **Shift+F10** or the Menu key. They expose these triage primitives:

- **Pin**: floats the workspace to the top of its header in every sort. The TUI honors the same Pin, marks it with `◆` and toggles it with `f` (`F` in strict mode).
- **Archive**: tears down every tmux session the workspace owns (agent, web terminal, container terminal, and tool sub-sessions; pass `kill_pane: false` in the API body, or `--no-kill` on the CLI, to skip the tmux teardown) and shuts down the structured-view worker for ACP sessions, then sinks the row into the collapsible "Snoozed & archived" footer. Daemon restarts skip archived sessions. An archived session never starts or resumes, whether from a message, **Start**, attaching, or a daemon restart; unarchive it first. See #1868.
- **Snooze**: sinks the row for a chosen duration (presets: 1h, 2h, 3h, 4h, 5h, 6h, 1d, 1w). Wakes when the timer expires; sending a message wakes it early.
- **Hide**: moves the row into the folded **Hidden** section above "Snoozed & archived" where it goes quiet: it keeps running and takes every send, but plays no sound, sends no notification and counts nowhere for Needs you; using it leaves it hidden. Hiding one session of a shared worktree moves only that session; the others keep their row. Pin and a session's own Hide clear each other; pinning does not unhide a row its Group hides. Archive and Snooze outrank it while set. **Hide group** in a Group header's menu (right-click, or long-press on touch) hides every session in the Group and its subgroups, later ones included; the section lists that Group under its own header, also once it has no rows, whose menu offers **Unhide group**, as does the menu of a row it hides. Folded, the section counts its rows; neither it nor its Group headers count those waiting on you, though each row keeps its own marker. A filter opens the section and applies inside it, except Needs you, which lists none of its rows. Its fold persists per browser.
- **Ignore managed session**: for a session another session created or drives, hides it from attention badges and the Needs you filter while keeping it live and in the list. It is neither archived nor trashed, so it still starts and accepts direct user input, which clears the marker; non-user sends (MCP `send_to`, plugin messages and turns) return an `ignored` error until it is unignored or reclaimed. Pinning, archiving, or snoozing also clears the marker. **Take ownership back** in the same menu clears the manager link and the ignore marker together, leaving the session, its conversation, and its other triage marks untouched.

### Showing one session

Under **More** in the same menu, **Show only this Session** reloads the window to show that session alone: no sidebar and no way to switch sessions. The tab is titled after the session, and a note, shown until you dismiss it once, reminds you that other sessions still notify through your system. Badges, sounds and in-app toasts cover only that session. Links to other sessions, plugin pages and settings open in a new window. **All Sessions** at the top left reloads the window back to the regular view, and a reload keeps the mode. If the session is trashed or deleted, the window names it and offers **Show all Sessions** to return to the dashboard. On desktop, **Open in its own window** opens the session the same way in a new window and leaves the current one as it is. The mode lives in the URL (`/session/<id>?focus=1`), so it never spreads to other windows.

Trashed sessions live behind the **Trash** control in the sidebar footer. Right-click a trashed row for **Open**, **Restore**, or **Delete permanently**. Like an archived session, a trashed one cannot start until it is restored.

A session is never pinned and sunk at once, but the transitions are one-step in either direction: pinning a sunk row surfaces it, and a pinned row's menu still offers Archive, Snooze, and Ignore, any of which removes the pin (matching the TUI, no unpin-first needed). Bulk Archive and Snooze include pinned rows in the selection for the same reason. The "Snoozed & archived" section sits at the bottom and aggregates every sunk workspace whatever the sidebar sort: archived rows first, newest archived first, then snoozed rows, soonest to wake first; collapsed by default, its state persists in localStorage. The triage menu entries are hidden in read-only mode.

### Multi-select and bulk triage

Select multiple rows to act on the whole selection:

- **Cmd/Ctrl+click**: toggle a row in or out of the selection without navigating.
- **Shift+click**: select every visible row between the last clicked and this one (collapsed groups and an active filter trim the range). The row you most recently plain-clicked or toggled is the anchor, so plain-click one row then Shift+click another to select the range between them.
- **Plain click**: clears the selection and opens that session (it stays the anchor for the next Shift+click).

With more than one row selected, open any selected row's actions (its **⋯**, a right-click, **Shift+F10**, or a long-press on touch) to act on the whole selection: the menu opens with a **N selected** header and triage actions split by the rows they affect (e.g. **Pin 3** alongside **Unpin 2**). Right-clicking a row that is not in the selection resets the selection to that row and shows its single-row menu. Bulk actions are best-effort: each session updates independently, a summary is reported, then the selection clears. Clear the selection with **Escape** or by plain-clicking a row. The selection survives collapse and filter changes but is not saved across reloads. Bulk actions are hidden in read-only mode.

## Projects

A Projects section near the bottom of the sidebar (above "Snoozed & archived") lists your registered Projects. It is the same registry the new-session wizard's "Projects" list reads, and it shows under both groupings while it has a Project to list (register one with `aoe project add`). The section is expanded by default; its collapsed state persists per-browser.

What it lists depends on whether the grouping draws repository headers:

- **Repository** draws them, so the section is **Projects, no sessions**: registered Projects that are not pinned and have no live session. A pinned Project renders above as its own header, with or without sessions, and a Project with live sessions renders above as a normal group. Repository headers backed by a registered Project carry a ◇ marker, and a pinned one ◆.
- **Groups** draws Groups instead, so the section is **Projects** and lists every registered Project once, with or without live sessions; a pinned one is marked ◆.

The compact sidebar labels it **Projects** in every mode.

- **Add** with the **+** on the section header: browse for a path or type one, optionally set a name, choose global or profile scope, then save. The defaults new sessions in the project get sit under **More options**. The project appears in the section, ready to start work in.
- **Start a session** by clicking a project row (or its **+**), which opens the new-session flow in that repo. Once it has a session it moves up into the normal group list, except under **Groups**, where it stays in the section.
- **Project settings** and **Remove** live in the row's right-click (long-press on touch) menu. Project settings set the defaults new sessions in that project get: base branch, worktree, start in container, smart rename, default agent and how far a Session's `aoe` tools reach. They fold under **More options**, which sums them up in one line and stays open in that browser once opened. Remove targets that row's registrations; see [project registry scope](../multi-repo-workspaces.md#web-dashboard). The add, edit, and remove controls are hidden in read-only mode.

## Settings

![The settings view with its section groups and the profile picker on the Session tab](../../assets/web/settings.png)

Settings are grouped into **Appearance** (Theme, Layout for side panels and the diff), **Notifications** ([web push](../../push-notifications.md) and sounds), **Access** (Devices & passkeys, Security), **Agents & tools** (MCP servers, Skills, Plugins, Speech), **New Sessions** (Defaults, including Structured view; Worktrees; Sandbox), **Sessions** (Profiles; Idle & sleep, for when idle Sessions stop and the computer may sleep, plus Keep Sessions running when the Daemon runs on Linux; Trash), **Terminal** (Web terminal, Tmux), and **System** (Updates, Usage data, Logs, CityHall). On a phone, Settings opens on this grouped list, with a short value on some rows, such as the theme or the number of Devices. Links to an earlier page name, such as `/settings/session` or `/settings/structured-view`, open the page that now holds it, and `?field=<section.field>` opens the page that shows that setting. The panel is generated from the same settings schema as the TUI, so a field declared once appears on both and they cannot drift; fields only the TUI reads sit under a **Terminal UI** fold. Theme shows each theme as a swatch of its background and accent, and picking one repaints the dashboard. The terminal app uses the same theme; **Use a different theme on the web** gives the dashboard its own, with its own swatches, and turning it off follows the terminal app's theme again. Theme applies to every Profile, so it shows an **Every Profile** chip where other pages show the Profile picker. The host environment list is the one config knob the dashboard does not surface.

Each plugin has a page of its own, `/settings/plugins/<plugin id>`, with its settings, access, version and Uninstall; open it from the Plugins list, the settings search, or **Plugin settings** in the header's ⋯ while one of its pages is open.

The profile picker, shown beside the title of tabs that hold profile-overridable fields, scopes which profile you are editing; global settings apply where a profile does not override a field. The **Profiles** tab (`/settings/profiles`) creates, renames, deletes, and sets the default profile, and its **Edit configuration** buttons deep-link into a tab scoped to that profile. Lifecycle hooks are shown read-only with their source, since hooks run arbitrary shell commands; the same applies to agent-command and environment fields. Creating, deleting, or renaming a profile, and saving global settings, are [step-up](../web-dashboard.md#security) actions.

**Logs** (System) sets the log level and shows the last 500 lines of the log file, with a Download button. Tokens, passphrases, passwords, secrets, API keys, and authorization and cookie values are redacted on the server before they reach the browser; other log content is shown as written. Read-only servers show the log level but not the log output.

**Conversation display** (New Sessions > Defaults, under Structured view) sets the base font size of the structured-view transcript, separately for mobile and desktop, from 6px to 28px with a 14px default. Prose, headings, lists, tables, and code all scale from it. The mobile value applies on a coarse pointer under 768px, switching live as you resize or rotate. The size is relative to your browser's own font setting, so it stacks with zoom and accessibility preferences. Both values are dashboard preferences stored with your web settings, not agent config, so they follow you across devices and never appear in `config.toml`. **Initial visible history** sets how many rows a reopened structured-view session shows, from 50 to 1000 with a 150 default; it applies the next time a session opens, and a long last turn still shows in full.

## Profiles

The **Profiles** page (Settings > Sessions > Profiles, `/settings/profiles`) manages Profiles. With two or more, a list marks the one that **Opens by default**; pick one to rename it, make it the default, delete it after confirming on the page, or give it a description, which saves as you type. Creating or renaming a Profile keeps the Profile that already opens by default. With only one Profile the page shows its name and **New Profile**. While you stay on the page, one Create or rename goes at a time and one the Daemon refuses says why. A name the list already has, in any case, is refused before it's sent. If you leave while one is out, the page you come back to doesn't follow it or show a refusal, so a list without the change doesn't mean it failed; open the page again later to see whether it went through. On a phone the list opens each Profile in its place. **Edit configuration** buttons deep-link into the matching Settings page scoped to that Profile (`/settings/<tab>?profile=<name>`). The old `/profiles` URL redirects here.

Lifecycle hooks are shown **read-only** here, each labeled with its source (profile override, an override disabling inherited commands, inherited global commands, or none). Hooks run arbitrary shell commands, so they are never writable from the web; edit them in your config file or the TUI. The same applies to the agent-command and environment fields. In read-only mode the page shows no controls that change a Profile.

## On mobile

Below the `md` breakpoint the dashboard's landing page is home, and a session opens full screen. The session list is a drawer: the round **☰** at the top left, a swipe right, or **Ctrl+Q** uncovers it by sliding the page aside as a card, following your finger, and a tap on the card or a swipe left closes it. Its title row holds **Home**, back to the landing page, the list options and a **⋯** with Help and the rest; its bottom row holds Settings, **Search** and **New session**. Each row adds a second line with the session's status and branch. The **☰** carries the count of sessions waiting for you or unread. A swipe left on a page opens the header's **⋯**, and a tap anywhere outside a menu closes it. The title in the middle names the session, with a line beneath it: what the session is doing, then its branch, or its project folder when there is no branch and the folder differs from the name. Tap the title for the session's actions, the menu a long press on its row opens. The **⋯** at the right switches the session's view (**Agent**, **Terminal**, **Diff**, **Files**, and **More panes…**, a sheet with every other pane the session allows and every live paired shell across sessions), then holds its actions (Copy branch, Pin, Snooze, Archive, Stop, Move to Trash), then Help and the rest. Away from the agent, that line names the view instead. Views stay alive in the background when you switch away, preserving scrollback and focus. In Settings, a swipe right does what the back arrow at the top does.

On a session the header is a solid bar at the top, and the conversation and the terminal start below it. In a structured-view conversation the message composer can also be folded away to give the transcript its height back: tap the small tab at the bottom right, just above the composer, and tap it again to bring it back. The tab stays on screen while collapsed, so you are never stranded.
