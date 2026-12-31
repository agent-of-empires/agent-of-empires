# aoe on the iPhone

A thin phone app: your servers in one list, and each server's own dashboard inside. It is an experiment. You build it
yourself, and it is not part of a release. It also runs on a Mac with Apple silicon. Android has never been tried and is
switched off in `app.json`.

## Build it

You need a Mac with Xcode 26 or newer, [CocoaPods](https://cocoapods.org), Node 22.18 or newer, and an Apple Account in
Xcode. A free one is enough, except for notifications.

```sh
npm ci
npx expo prebuild --platform ios   # makes the Xcode project in ios/, which git ignores
```

**In the simulator:** `npx expo run:ios`.

**On an iPhone:** switch on Developer Mode (Settings, Privacy & Security) and connect it with a cable. Run
`open ios/aoe.xcworkspace`. Under Signing & Capabilities, pick your team and replace `com.example.aoe` with an id of
your own. Then:

```sh
npm run iphone   # builds, installs and starts it on the connected iPhone
```

If iOS doesn't open it, trust your account under Settings, General, VPN & Device Management. With a free Apple Account
the app stops opening after 7 days. Run the last line again; your servers stay.

**On a Mac:** the same, with "My Mac (Designed for iPhone)" picked in Xcode.

**After an update:** `npm ci`, then `npm run iphone` again. When `package.json`, `app.json` or a native part changed,
run the prebuild line between the two and set the same team and id again. With another id, iOS installs a second, empty
app.

## Notifications

They are off until you name a project of your own at [Expo](https://expo.dev), which passes them on to Apple. Apple
allows them only with a paid developer account.

1. Put your own id into `ios.bundleIdentifier` in `app.json`, and the project's id into
   `"extra": { "eas": { "projectId": "…" } }`.
2. Give that Expo project a push key of your Apple account.
3. Run the prebuild line with `--clean`, pick your team for both targets, and build.

`AOE_PUSH=0` before the prebuild line leaves them out all the same. A build without them contains none of their native
code (`app.config.ts`), and the dashboard is not told.

- The dashboard of an aoe that can send them turns them on and off through `window.aoeAppPush` (`src/bridge.ts`,
  `src/pushCalls.ts`).
- Each server gets its own key pair, in the phone's keychain (`modules/aoe-push`). aoe encrypts for it; Expo and Apple
  pass on a neutral text. `targets/aoe-push` runs when a message arrives and shows the real one.
- A notification also shows while the app is open. aoe holds back by itself what the page in front says.
- The number on the icon is the sum of what the servers sent, each for itself. iOS can start the app in the background
  to correct it; no page loads then.

## Work on it

```sh
npm run types
npm test
swift test --package-path modules/aoe-push   # opens a message made by aoe's Rust code; on a Mac or on Linux
```

- A server is added by its address, which must be https, or by the code of Add a device or `aoe serve
  --remote`: scanned, typed beside the address, or pasted as a link (`src/scan.ts`). The app first looks
  whether aoe answers there, or a sign-in in front of it at the same address (`src/lookAt.ts`). A sign-in at
  another address can't be used in the app, so such a server is refused.
- The list of servers goes to another device as an `aoe://servers` link with names and addresses, no sign-in
  (`src/listLink.ts`). Anybody can make such a link, so it adds nothing before its addresses were shown.
- On a Mac the scan shows the cameras by name, its own first and an iPhone last (`modules/aoe-mac`). Nothing of the
  picture is kept.
- A server signs in on its own page, in the app's web view. The app never sees a passphrase, and drops a scanned code or
  token once its page has loaded. It stores the servers' names, addresses and colors, which one was used last, and its
  own settings.
- The page itself keeps its sign-in and drafts, as in a browser, and the token when it was added with one. They go when
  the server is removed from the list (`modules/aoe-mac/ios/ServerData.swift`). The server still lists the device as
  signed in until that runs out, unless you sign out in its dashboard first. A cookie that a sign-in in front
  of aoe set for a whole domain stays while another server in the list uses it, and one of a parent domain always does.
  WebKit's cache goes for all servers at once, and the others load again what they need.
- Every server's page stays loaded. Only the one in front may record, save a file, show a dialog, open a link outside or
  open the list. A dialog names its server (`modules/page-top`).
- A server asks once before it uses the microphone. No page gets the camera.
- Switching servers ends a dictation. The words so far stay in the box.
- A file that a page saves or opens goes to iOS's share sheet, which has Save to Files (`modules/page-top`).
- The app opens the server used last. Its one list of servers opens from the dashboard's own switcher
  (`web/src/lib/phoneApp.ts`), or from a row at the top while the page has none: signing in, an older server, no answer.
  A page is covered until that is known. After 4 seconds that row shows in any case (`src/opening.ts`).
- The app's own settings, This app, open from the first row of the dashboard's Settings. The list has a row for them only
  while the page in front has none.
- The app takes its colors from the dashboard in front (`src/theme.ts`). One theme can go over the servers' pages, with
  a switch for each, under This app. `src/themePage.ts` puts its colors into each page, and each server
  keeps its own theme.
- One server can turn speech into text for the others that you switch on, under This app. The app carries
  the sound between their pages; `src/speech.ts` holds the rules for that.
- On a Mac, macOS shows the app at about 77 percent. There the app draws everything larger by as much (`src/Sized.tsx`),
  and Cmd +, Cmd - and Cmd 0 change the size, as does View in the menu bar from macOS 26 on. A page gets no microphone
  from its web view there, so the app records for it (`modules/page-top/ios/PageSound.m`).
- On a Mac the list of servers, what opens from it and the screens for adding a server stand in the middle of the
  window (`src/MacPanel.tsx`), where Esc closes them (`modules/aoe-mac/ios/EscapeView.swift`).
- While the keyboard is open, `src/bridge.ts` makes room around the message box. It finds the box by names in the
  dashboard's code, and `src/app.test.ts` fails when one of them is gone from `web/src`.
- `overrides` in `package.json` name newer versions of packages that only Expo's tools use while building, where the
  ones they ask for have known faults. One can go once its tool asks for a fixed version itself.
