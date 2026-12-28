# aoe on the iPhone

A thin phone app: your servers in one list, and each server's own dashboard inside. It is an experiment. You build it
yourself, it sends no notifications, and it is not part of a release. Android has never been tried and is switched off
in `app.json`.

## Build it

You need a Mac with Xcode, an iPhone on a cable, and an Apple Account in Xcode. A free one is enough.

```sh
npm ci
npx expo prebuild --platform ios   # makes the Xcode project in ios/, which git ignores
open ios/aoe.xcworkspace
```

In Xcode, under Signing & Capabilities, pick your team and replace `com.example.aoe` with an id of your own. Then:

```sh
npm run iphone   # builds, installs and starts it on the connected iPhone
```

With a free Apple Account the app stops opening after 7 days. Run the last line again; your servers stay.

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
- The app takes its colors from the dashboard in front (`src/theme.ts`), and iOS its light or dark keyboard.
- How many sessions need you comes from the reads the dashboard makes anyway (`GET /api/sessions`, `src/bridge.ts`).
- While the keyboard is open, `src/bridge.ts` makes room around the message box. It finds the box by names in the
  dashboard's code, and `src/app.test.ts` fails when one of them is gone from `web/src`.

## Versions

`src/version.ts` holds the version and what is new.

The app can take small updates over the air with [expo-updates](https://docs.expo.dev/versions/latest/sdk/updates/). It
is off until `app.json` has an `updates.url`. With one, the app looks for an update when it starts and when it comes
back from the background, says what is new, and offers a restart.

Whoever controls that address or its Expo account can replace the app's code, which runs in every page that is signed
in. expo-updates can check a signature on each update; this app does not set that up.

- **Over the air** (second number): only `App.tsx`, files under `src/` or pictures changed.
- **New build** (first number): `package.json`, `app.json` or the Expo version changed. Raise `version` and
  `runtimeVersion` in `app.json` too, so older builds do not get its updates.
- **New build for the same updates** (second number): only a native part changed that no JavaScript calls, such as
  `modules/page-top`. Raise `version` in `app.json`, and leave `runtimeVersion`.

A fault right at the start makes the app go back to the last good version. A later one does not, so try every update in
the simulator first.
