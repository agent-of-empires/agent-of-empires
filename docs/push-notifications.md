# Push notifications

The web dashboard can push browser notifications when an agent wants your attention. On iOS they appear on the Lock Screen and tap-to-open deep-links into the session.

## What triggers one

Three status events, each independently toggleable in Settings and overridable per session: **Waiting** (the session holds that status for five seconds), **Idle** (a long job settles), and **Error**. An Idle that follows Stopped or Starting (a resume, a launch reaching its prompt, or a cancelled retry) ended no turn and sends nothing. A 60-second per-session cooldown prevents re-buzzing when a session flickers.

Two more, **approval** and **question** ([AskUserQuestion](structured-view/controls.md#questions-askuserquestion)), wait `web.notify_wait_for_response_secs` seconds for you to answer in AoE before they fire (10 by default, `0` notifies immediately), then bypass the suppression rules below: with the dashboard or TUI foregrounded you still get an in-app toast, plus the browser chime described in [Sound effects](sounds.md). The window delays push delivery only: the chime plays as soon as the request arrives. Answering within the window therefore sends no push, though the chime has already played. A session that stops, is trashed or is deleted during the window sends nothing either, since the request no longer has a device that can settle it.

On browsers that support notification actions, an ordinary approval also offers **Allow once** and **Deny** buttons, and the notification body carries the command or path being approved. A one-question single-select form with one or two options offers a button per answer, and the body also carries that question. Pressing one resolves the request on the daemon without opening the dashboard.

The buttons are labelled **Allow once** and **Deny** whatever the agent calls its options, and only its allow-once and reject-once options get one. **Allow once** always means allow once: an agent that also offers a permanent grant gets no button for it. If an agent reuses an option ID, the affected button stays hidden because resolving that ID could select a different kind of decision.

**Allow once** appears only when the body names everything it approves. That covers a single-line command short enough to show in the body, and a read of one path. Everything else gets only **Deny**, so approving it means opening the session and reading the whole request: a command with more than one line, one the body has to shorten, or one carrying arguments the body does not show, a second path or file on the request, and every edit, write, delete or move, whose body names the path but never the new content. Destructive approvals keep **Deny** but drop **Allow once**. Approvals whose options are answers, plan approvals and every approval in CityHall mode only open the session, so a lock-screen tap cannot approve a plan nobody read or pick an agent answer implicitly.

Answer buttons have their own limits. CityHall mode suppresses them. The body must carry the form title and description, the question, and each option's description and preview, labelled with that option's full label. Every answer label must be nonblank and fit without truncation, as must that combined body. Identical answer labels drop both buttons, an answer with no value gets no button, and an option whose capability would make the push too large for the push service is offered without one. A required free-text box or a standalone free-text field counts as another question. The optional custom-answer box paired with a select is allowed only while it is empty; a non-empty default keeps the form tap-to-open because the dashboard would submit that value too.

Each button is a signed capability for one device, one request and one decision, valid for an hour and dropped when the request is handled. Signing that device out or revoking it removes its push subscription, and a button it was already holding stops resolving. On a daemon with a passphrase login, a subscription without a live login binding receives no notifications, not even ordinary status pushes. This includes rows stored before subscriptions recorded their login. Open the dashboard with the current login to register the device again and restore delivery. A button is bound to both the login and dashboard token that minted it, so re-registering the endpoint under another login or a retired token does not revive it. When another device already answered, the request is gone and the notification just closes. A button the daemon refuses, such as an expired capability or a device that is no longer subscribed, opens the session instead, so the answer is never lost.

Status notifications are suppressed while you are already looking at aoe: a focused dashboard tab shows an in-app toast instead of an OS notification (on that device; Safari and iPhone always get the OS notification, because WebKit revokes a subscription whose pushes show nothing). A tab [showing one session](guides/web/dashboard.md#showing-one-session) only does this for its own session: notifications about other sessions still reach the OS, and tapping one never takes that tab away from its session. Keyboard, paste, or mouse input in a TUI suppresses pushes for 30 seconds across every device. An unattended TUI does not silence your phone, and background polling does not count as foregrounded. An approval or question answered on another device stays in Notification Center on an iPhone or in Safari, since retracting it would be a push that shows nothing; other browsers retract it. Each request carries its own tag, so on those platforms every answered request can leave its own entry behind.

## A stable HTTPS origin first

Push requires HTTPS, and an installed PWA is bound to the exact origin it was installed from: if the origin changes you must delete and reinstall it. Plain `aoe serve --remote` falls back to a Cloudflare quick tunnel whose URL rotates on every restart, so install from a Tailscale Funnel or a named Cloudflare tunnel instead. See [Remote access](guides/web-dashboard.md#remote-access) for the setup; aoe prints a notice whenever it falls back to a quick tunnel.

## Setup

**iPhone (iOS 16.4+)**: iOS Web Push needs a Home Screen app, so open the dashboard in Safari, use Share then *Add to Home Screen*, and open the app from the Home Screen (not Safari). Then Settings, Notifications, *Enable notifications*, grant permission, and *Send test notification*; the server waits a few seconds so you can lock the phone.

**Desktop** (Chrome, Firefox, Edge, Safari): Settings, Notifications, *Enable notifications*, then *Send test notification*. Desktop Safari needs macOS 13 or later and no PWA install.

**Android** (Chrome and other browsers that can push from a tab): Settings, Notifications, *Enable notifications*, then *Send test notification*. Chrome on Android is expected to need no install for this; that's not yet verified on a device.

On a phone or tablet, the dashboard shows these steps in a **Get notifications on this device** banner until you hide it or turn notifications on; they stay in Settings › Notifications.

## How it works

Standard Web Push over VAPID: the server holds a long-lived keypair, each browser registers a subscription with its push service, and payloads are encrypted end to end, so the relay cannot read session titles or URLs. Subscriptions are bound to your bearer token and dropped when it rotates past its grace period.

Operators can disable push server-wide with `web.notifications_enabled = false` (TUI Settings, Web category, or the config file). `/api/push/*` then returns 404, nothing is delivered, and clients show a *disabled by the server* state. Existing subscriptions persist, and re-enabling resumes delivery after a server restart.

## Troubleshooting

- **"Enable notifications" does nothing on iPhone**: open the app from the Home Screen, not Safari.
- **Test says delivered but nothing appears**: check Focus modes, Do Not Disturb, and the app's notification allowances in iOS Settings.
- **No Allow/Deny buttons on a notification**: the browser does not support notification actions (iOS ignores them), the approval is a plan, its options are answers rather than allow/deny, the agent offers no allow-once or reject-once option, **Allow once** is hidden for a destructive approval, an edit, a write, a delete or a move, or a command with more than one line, too long to show, or carrying an argument that changes what runs and the body does not show, the daemon is in CityHall mode, or the device's subscription is not bound to a live login. Tap to open the session instead.
- **No answer buttons on a question notification**: the form has more than one selectable question, a standalone free-text field, a required free-text box, or an optional custom-answer box with a non-empty default, or more than two options, the form title, description, question, option description or preview did not fit in the body, an answer label is blank or its complete text did not fit on its button, two answers have the same label, or the daemon is in CityHall mode. Tap to open the session instead.
- **A button opened the session instead of answering**: the capability expired or was refused. When another device already handled the request, the notification closes without opening anything. The session shows the current state either way.
- **"Notifications stopped on this device" banner**: the device asked for notifications but the browser dropped its subscription, it is bound to an old server key (for example after `push.vapid.json` was deleted), or the push service refused the last send. Tap **Re-enable**. If notifications are blocked, the banner says where to allow them instead.
- **"Disabled by the server"**: ask the operator about `web.notifications_enabled`.
- **Notifications stop after a while**: token rotation drops stale subscriptions. Opening the dashboard with the current token re-registers the device automatically; with `--remote` the token rotates every four hours.
- **Push stops after about a month of answering only from notifications**: with a passphrase login, the 30-day session window slides forward only on requests the dashboard makes, and answering a button is not one. Once it lapses the next push drops the device's subscription, and pushes return when you open the dashboard and it registers the device again.
- **A notification opens the wrong host or port**: payloads carry the origin recorded at subscribe time, so after changing `--host`, `--port`, or your remote URL, click **Re-subscribe** on the affected device. Subscriptions created before origin tracking are skipped on send and Re-subscribe upgrades them.
- **Push stops after an upgrade**: the new service worker activates on the next PWA open. Open the installed app, let it reload, then send a test.
