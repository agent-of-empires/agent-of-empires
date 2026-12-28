# aoe on the iPhone

A thin phone app: your servers in one list, and each server's own dashboard inside. It is an experiment. You build it
yourself, it sends no notifications, and it is not part of a release. Android has never been tried and is switched off
in `app.json`.

## Build it

You need a Mac with Xcode 26 or newer, [CocoaPods](https://cocoapods.org), Node 22.18 or newer, and an Apple Account in
Xcode. A free one is enough.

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

**After an update:** `npm ci`, then `npm run iphone` again. When `package.json` or `app.json` changed, run the prebuild
line between the two and set the same team and id again. With another id, iOS installs a second, empty app.

## Work on it

```sh
npm run types
npm test
```

- A server is added by its address, which must be https, or by scanning the code of Add a device or
  `aoe serve --remote`.
- A server signs in on its own page, in the app's web view. The app never sees a passphrase, and drops a scanned code or
  token once its page has loaded. It stores the servers' names, addresses and colors, and which one was used last.
- The page itself keeps its sign-in and drafts, as in a browser, and the token when it was added with one. They stay
  when the server is removed from the list; clearing them is still to do. Sign out in the dashboard first, or delete the
  app.
- Every server's page stays loaded. Only the one in front may record, save a file, show a dialog, open a link outside or
  open the list. A dialog names its server (`modules/page-top`).
- Switching servers ends a dictation. The words so far stay in the box.
- A file that a page saves or opens goes to iOS's share sheet, which has Save to Files (`modules/page-top`).
- The app opens the server used last. Its one list of servers opens from the dashboard's own switcher
  (`web/src/lib/phoneApp.ts`), or from a row at the top while the page has none: signing in, an older server, no answer.
- While the keyboard is open, `src/bridge.ts` makes room around the message box. It finds the box by names in the
  dashboard's code, and `src/app.test.ts` fails when one of them is gone from `web/src`.
