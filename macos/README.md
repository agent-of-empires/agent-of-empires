# Agent of Empires for Mac

The native Mac app that sets up and watches the local Daemon. Its bundle id is
`com.agentofempires.mac`.

It is not sandboxed: App Sandbox blocks `Process` (running `aoe`, `tmux` and
agent CLIs) and `SMAppService`, so the app ships outside the App Store and is
signed with a Developer ID and hardened runtime instead.

## Build and test

You need Xcode 26 or newer and Rust for the bundled `aoe` binary.

```sh
swift test --package-path macos
swift build --package-path macos

# Build the app and bundle a release aoe binary.
AOE_BINARY=target/release/aoe macos/scripts/build-app.sh
open "macos/build/Agent of Empires.app"
```

Without `AOE_BINARY` the app uses the `aoe` from `PATH` or the usual install
paths (`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`).

## Sign and notarize

```sh
AOE_BINARY=target/release/aoe \
MACOS_SIGN_IDENTITY="Developer ID Application: ..." \
MACOS_NOTARY_PROFILE=my-profile \
macos/scripts/package.sh
```

`package.sh` requires `AOE_BINARY`, checks that the built app bundles it, and
rebuilds the ZIP after stapling.

## What it does

- Finds `aoe` (bundled first) and runs `aoe serve --status` for the Daemon's
  PID, mode, addresses and log path, plus `aoe --version`. A bundled `aoe` is
  copied to `~/Library/Application Support/Agent of Empires/bin/aoe` and that
  copy is replaced when an app update ships a different binary.
- Generates a login passphrase once and keeps it in the login Keychain under
  service `com.agentofempires.mac`. It passes the passphrase to
  `aoe serve --auth passphrase --passphrase-stdin` over stdin, never in argv.
- Starts the Daemon with `--tailnet` when Tailscale is installed, stops it with
  `aoe serve --stop`, and restarts it. It attaches to a Daemon that the CLI or
  TUI already started instead of starting a second one, and leaves stopping
  and restarting to the app that started it. After an app update, an app-started
  Daemon using the old binary marks the upgrade pending and keeps running; it uses
  the new binary after an explicit Restart or the next start. The upgrade
  check reads `aoe list --json --all` and treats every profile as idle only when
  each row is a live session with status `idle` or `stopped`.
- Adds an item to a desk from the Dock menu (long-press or right-click the app icon: `Add to <Desk>…`) or from the File menu (`Add to Desk…`, Cmd+Shift+N). The capture window lists the Desks plugin's desks and sends the text as a question to the chosen desk through `aoe plugin call`, so the desk gets an item at stage `asked` and wakes its orchestrator. Desks are read from `~/.agent-of-empires/plugin-data/agent-of-empires.desks`.
- Registers the app itself as a login item with `SMAppService.mainApp`.
- Shows an onboarding checklist for tmux (detect, or install with Homebrew when
  available), a signed-in agent CLI (Claude Code, Codex, OpenCode, OMP, Pi,
  Gemini) and Tailscale (detect, check `tailscale status --json`, open the app
  or download page). Sign-in steps open a Terminal window with the agent's
  sign-in command.
- Shows a one-time pairing code as a QR code for the iPhone app, polls its
  state with `aoe pair status`, asks Allow or Deny when a phone claims it with
  the same number, and opens the same flow the dashboard's Add a device uses.
  Pairing needs a Daemon that serves the Web dashboard. An unbundled `aoe`
  binary must be built with `--features web` and run without `--core-only`.
- Gives child processes a `PATH` that includes `/opt/homebrew/bin` and
  `/usr/local/bin`, because Finder-launched apps get a minimal `PATH`.
