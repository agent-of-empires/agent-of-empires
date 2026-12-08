# Push notifications

The web dashboard can push browser notifications when an agent wants your attention. On iOS they appear on the Lock Screen and tap-to-open deep-links into the session.

## What triggers one

Three status events, each independently toggleable in Settings and overridable per session: **Waiting** (the session holds that status for five seconds), **Idle** (a long job settles), and **Error**. A 60-second per-session cooldown prevents re-buzzing when a session flickers.

Two more, **approval** and **question** ([AskUserQuestion](structured-view/controls.md#questions-askuserquestion)), fire immediately and bypass the suppression rules below: with the dashboard or TUI foregrounded you still get an in-app toast, plus the browser chime described in [Sound effects](sounds.md).

On browsers that support notification actions, an ordinary approval also offers **Allow** and **Deny** buttons, and the notification body carries the command or path being approved. A one-question single-select form with one or two options offers a button per answer. Pressing one resolves the request on the daemon without opening the dashboard. **Allow** always means allow once: an agent that offers a permanent grant too gets no button for it. Destructive approvals, approvals whose options are answers, plan approvals and every approval in CityHall mode only open the session, so a lock-screen tap cannot bypass the long-press guard, approve a plan nobody read, or pick an agent answer implicitly.

Each button is a signed capability for one device, one request and one decision, valid for an hour and dropped when the request is handled. Signing that device out or revoking it removes its push subscription, and a button it was already holding stops resolving. A button whose request expired, or that the daemon refuses, opens the session instead so the answer is never lost.

Status notifications are suppressed while you are already looking at aoe: a focused dashboard tab shows an in-app toast instead of an OS notification (on that device; Safari and iPhone always get the OS notification, because WebKit revokes a subscription whose pushes show nothing). A tab [showing one session](guides/web/dashboard.md#showing-one-session) only does this for its own session: notifications about other sessions still reach the OS, and tapping one never takes that tab away from its session. Keyboard, paste, or mouse input in a TUI suppresses pushes for 30 seconds across every device. An unattended TUI does not silence your phone, and background polling does not count as foregrounded. An approval or question answered on another device stays in Notification Center on an iPhone or in Safari, since retracting it would be a push that shows nothing; other browsers retract it.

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
- **No Allow/Deny buttons on a notification**: the browser does not support notification actions (iOS ignores them), the approval is destructive or a plan, its options are answers rather than allow/deny, the agent offers no allow-once or reject-once option, or the daemon is in CityHall mode. Tap to open the session instead.
- **A button opened the session instead of answering**: the capability expired or was refused, or another device already handled the request. The session shows the current state.
- **"Notifications stopped on this device" banner**: the device asked for notifications but the browser dropped its subscription, it is bound to an old server key (for example after `push.vapid.json` was deleted), or the push service refused the last send. Tap **Re-enable**. If notifications are blocked, the banner says where to allow them instead.
- **"Disabled by the server"**: ask the operator about `web.notifications_enabled`.
- **Notifications stop after a while**: token rotation drops stale subscriptions. Opening the dashboard with the current token re-registers the device automatically; with `--remote` the token rotates every four hours.
- **A notification opens the wrong host or port**: payloads carry the origin recorded at subscribe time, so after changing `--host`, `--port`, or your remote URL, click **Re-subscribe** on the affected device. Subscriptions created before origin tracking are skipped on send and Re-subscribe upgrades them.
- **Push stops after an upgrade**: the new service worker activates on the next PWA open. Open the installed app, let it reload, then send a test.
