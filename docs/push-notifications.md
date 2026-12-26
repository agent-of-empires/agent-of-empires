# Push notifications

The web dashboard can push browser notifications when an agent wants your attention. On iOS they appear on the Lock Screen and tap-to-open deep-links into the session.

## What triggers one

Three status events, each independently toggleable in Settings and overridable per session: **Waiting** (the session holds that status for five seconds), **Idle** (a long job settles), and **Error**. An Idle that follows Stopped or Starting (a resume, a launch reaching its prompt, or a cancelled retry) ended no turn and sends nothing. A 60-second per-session cooldown prevents re-buzzing when a session flickers.

Two more, **approval** and **question** ([AskUserQuestion](structured-view/controls.md#questions-askuserquestion)), wait `web.notify_wait_for_response_secs` seconds for you to answer in AoE before they fire (10 by default, `0` notifies immediately), then bypass the suppression rules below: with the dashboard or TUI foregrounded you still get an in-app toast, plus the browser chime described in [Sound effects](sounds.md). The window delays push delivery only: the chime plays as soon as the request arrives. Answering within the window therefore sends no push, though the chime has already played. A session that stops, is trashed or is deleted during the window sends nothing either, since the request no longer has a device that can settle it.

A hidden session, by its own hide or a hidden group above it, sends none of these. A plugin's push about it is held back too, but the plugin's in-app toast still shows.

Status notifications are suppressed while you are already looking at aoe: a focused dashboard tab shows an in-app toast instead of an OS notification (on that device; Safari and iPhone always get the OS notification, because WebKit revokes a subscription whose pushes show nothing). A tab [showing one session](guides/web/dashboard.md#showing-one-session) only does this for its own session: notifications about other sessions still reach the OS, and tapping one never takes that tab away from its session. The exception is Safari and iPhone or iPad Home Screen apps, from version 18.4: there the system opens the notification itself, and may do so in that window. Keyboard, paste, or mouse input in a TUI suppresses pushes for 30 seconds across every device. An unattended TUI does not silence your phone, and background polling does not count as foregrounded.

When a notification fires while a focus-mode dashboard window is foregrounded for another session, status, wake, sandbox-login and plugin session notifications go to that window's device when it has a matching subscription that can be delivered. When that device has no such subscription, or no dashboard window is foregrounded, every subscriber is notified. The device comes from the window's foreground reports, so hidden tabs and sleeping devices do not keep a device selected. A TUI suppresses pushes only while it receives input; its terminal control lock does not silence notifications. Subscriptions stored before device tracking gain the device the next time that dashboard opens. Approval and question alerts bypass this rule and notify every subscriber. An approval or question answered on another device stays in Notification Center on an iPhone or in Safari, since retracting it would be a push that shows nothing; other browsers retract it. Each request carries its own tag, so on those platforms every answered request can leave its own entry behind.

### Plugins

A plugin with the `notifications` capability can send notifications too, for example when it has a question for you. The title starts with the plugin's name. Tapping one opens the page it is about, and a newer one about the same thing replaces it. They follow the same rule as status notifications while you are using aoe, unless the plugin sends a message without a toast: that one comes as a system notification even then. A plugin is limited to 10 in 10 minutes.

On Apple devices a plugin's link is sent with declarative Web Push fields, which iOS 18.4+ can open itself, even after the app was in the background for a long time and where a tap no longer reaches the service worker. iOS 16.4 to 18.3, and workers that still receive the payload, keep the worker's tap handling and use the legacy top-level fields sent alongside them. Other platforms keep the worker's payload.

To silence one plugin, turn it off under Settings, Notifications, *Notifications from plugins*. This applies at once, and the plugin's toasts in the dashboard still show. In the TUI and the config file the setting is the list of silenced plugin ids, `web.notify_muted_plugins`. Nothing is sent in read-only or CityHall mode.

## A stable HTTPS origin first

Push requires HTTPS, and an installed PWA is bound to the exact origin it was installed from: if the origin changes you must delete and reinstall it. Plain `aoe serve --remote` falls back to a Cloudflare quick tunnel whose URL rotates on every restart, so install from a Tailscale Funnel or a named Cloudflare tunnel instead. See [Remote access](guides/web-dashboard.md#remote-access) for the setup; aoe prints a notice whenever it falls back to a quick tunnel.

## Setup

**iPhone (iOS 16.4+)**: iOS Web Push needs a Home Screen app, so open the dashboard in Safari, use Share then *Add to Home Screen*, and open the app from the Home Screen (not Safari). Then Settings, Notifications, *Enable notifications*, grant permission, and *Send test notification*; the server waits a few seconds so you can lock the phone.

**Desktop** (Chrome, Firefox, Edge, Safari): Settings, Notifications, *Enable notifications*, then *Send test notification*. Desktop Safari needs macOS 13 or later and no PWA install.

**Android** (Chrome and other browsers that can push from a tab): Settings, Notifications, *Enable notifications*, then *Send test notification*. Chrome on Android is expected to need no install for this; that's not yet verified on a device.

On a phone or tablet, the dashboard shows these steps in a **Get notifications on this device** banner until you hide it or turn notifications on; they stay in Settings › Notifications.

## How it works

Standard Web Push over VAPID: the server holds a long-lived keypair, each browser registers a subscription with its push service, and payloads are encrypted end to end, so the relay cannot read session titles or URLs. Subscriptions are bound to your bearer token and dropped when it rotates past its grace period.

With passphrase login, a device's notifications also end with its login, which includes a Daemon restart with `auth.persist_sessions = false`, and come back when it signs in again. A device that turned them on before aoe stored its login is linked to it the next time the dashboard is opened there, signed in (on iPhone and iPad, in the Home Screen app). Until then its notifications do not end with its own login, but when you revoke any device or use *Sign out all devices*; opening the dashboard brings them back. A read-only Daemon neither links nor registers devices, so open the dashboard while it is writable.

Operators can disable push server-wide with `web.notifications_enabled = false` (TUI Settings, Notifications, or the config file). `/api/push/*` then returns 404, nothing is delivered, and clients show a *disabled by the server* state. Existing subscriptions persist, and re-enabling resumes delivery after a server restart.

## Troubleshooting

- **"Enable notifications" does nothing on iPhone**: open the app from the Home Screen, not Safari.
- **Test says delivered but nothing appears**: check Focus modes, Do Not Disturb, and the app's notification allowances in iOS Settings.
- **"Notifications stopped on this device" banner**: the device asked for notifications but the browser dropped its subscription, it is bound to an old server key (for example after `push.vapid.json` was deleted), or the push service refused the last send. Tap **Re-enable**. If notifications are blocked, the banner says where to allow them instead.
- **"Disabled by the server"**: ask the operator about `web.notifications_enabled`.
- **Notifications stop after a while**: the device's login ended, or token rotation dropped its subscription. Opening the dashboard with the current token, signed in again if it asks, re-registers the device automatically; with `--remote` the token rotates every four hours.
- **A notification opens the wrong host or port**: payloads carry the origin recorded at subscribe time, so after changing `--host`, `--port`, or your remote URL, click **Re-subscribe** on the affected device. Subscriptions created before origin tracking are skipped on send and Re-subscribe upgrades them.
- **Push stops after an upgrade**: the new service worker activates on the next PWA open. Open the installed app, let it reload, then send a test.
