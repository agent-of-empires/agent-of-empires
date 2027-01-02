# Installation

**Prerequisites:** [tmux](https://github.com/tmux/tmux/wiki) 3.4 or newer. Older tmux is best effort: AoE falls back to polling instead of the live terminal stream (see [Live mode](guides/live-mode.md)). Docker (or another container runtime) is optional, for [sandboxing](guides/sandbox.md).

[Node.js](https://nodejs.org/) is needed only for:

- Structured view adapters that run on Node: 22 or newer, and 22.6 or newer for adapters that ship sources (`aoe acp doctor --fix` can download a private copy). Agents with native ACP, such as `opencode acp` and `gemini --acp`, need no adapter.
- Plugins with a Node worker.
- Building the web dashboard from source: 22.12 or newer.

Building also needs a C toolchain for native dependencies; a stock `cc` covers most platforms, and targets without pre-generated AWS-LC bindings also need CMake.

Intel macOS (`x86_64-apple-darwin`) binaries are built but not tested in CI.

## Install

```bash
# Quick install (Linux and macOS)
curl -fsSL \
  https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/main/scripts/install.sh \
  | bash

# Homebrew
brew install aoe
```

## Nightly Channel

Nightly builds are daily prereleases of `main`, versioned like `1.22.2-nightly.20261108` and tagged `nightly-20261108`. The newest seven stay available. Use them to try changes before the next stable release and to report regressions early.

```bash
# Latest nightly
curl -fsSL \
  https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/main/scripts/install.sh \
  | bash -s -- --channel nightly

# A specific nightly or stable release, e.g. to step back a day
curl -fsSL \
  https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/main/scripts/install.sh \
  | bash -s -- --version nightly-20261107
```

On an install-script install, `aoe update` switches channels too:

```bash
aoe update --channel nightly                 # newest nightly
aoe update --version nightly-20261107        # one exact release, e.g. to step back a day
aoe update --channel stable                  # back to the newest stable
```

A nightly build's update check only offers newer nightlies. `aoe update` on a stable build mentions a newer nightly on stderr but never installs one without `--channel` or `--version`. Homebrew, Nix and Cargo installs refuse both flags.

Moving to a nightly can be one-way until the next stable release. If a nightly includes a data migration, an older stable binary refuses to start against the migrated data and says so. Stepping back to an earlier nightly has the same limit. Back up your app directory first if you need a way back.

Other install methods:

- **Nix:** `nix run github:agent-of-empires/agent-of-empires/nightly-20261108`, or `/main` for the latest commit.
- **Cargo:** `cargo install --locked --git https://github.com/agent-of-empires/agent-of-empires --tag nightly-20261108`.
- **Homebrew:** no nightly formula yet; `brew install --HEAD aoe` builds the latest `main` from source.
- **Sandbox images:** `ghcr.io/agent-of-empires/aoe-sandbox:nightly` and `aoe-dev-sandbox:nightly`.

Nix, Cargo and Homebrew `--HEAD` builds report the stable version they build on, so their update check follows the stable channel.

## Build from Source

```bash
git clone https://github.com/agent-of-empires/agent-of-empires
cd agent-of-empires && cargo build --release
```

Add `--features web` for the dashboard, which requires Node and npm. The default-enabled `vendored` feature selects OpenSSL and SQLite vendoring.

For system libraries, install `pkg-config`, libgit2 2.0.x, and OpenSSL and SQLite development packages. SQLite must provide JSON functions. Then build with vendoring disabled and system libgit2 required:

```bash
LIBGIT2_NO_VENDOR=1 cargo build --release --no-default-features --features default-plugins
```

`--no-default-features` disables all defaults; explicitly selecting `default-plugins` retains that default feature selection independently of `vendored`. Add `web` to the feature list for the dashboard. `LIBGIT2_NO_VENDOR=1` fails the build if compatible system libgit2 is unavailable, instead of falling back to a source build. Other native dependencies are unaffected, and system libgit2 may still link OpenSSL transitively. The passkey sign-in dependency also links OpenSSL, which then comes from the system.

A source build leaves the binary at `target/release/aoe`. Verify any install with `aoe --version`.

## Updating

```bash
aoe update
```

`aoe update` detects how aoe was installed (Homebrew, the install script, Nix, or Cargo) and dispatches to the right mechanism. For Nix and Cargo it prints the manual command instead, since those need external tooling. A Nix profile install updates with `nix profile upgrade agent-of-empires` (see `nix profile list` for the entry name); if aoe comes from a flake input, run `nix flake update <input>` (your flake's name for aoe) and rebuild your system or home-manager configuration. In the TUI, press `u` while the update bar is visible to run the same flow, or `Ctrl+x` to dismiss the bar.

The install script and, on installs made with it, `aoe update` check the download against the SHA-256 checksum published with the release. If the checksum is missing or does not match, nothing is installed.

If you installed shell completions as a static file, regenerate it afterwards so it picks up new commands and flags; see [Shell completions](guides/shell-completions.md) for the always-fresh setup that avoids this.

If an upgrade stops at a schema or Daemon check, see [Upgrades and recovery](upgrading.md).

## Run as a login service

On macOS and Linux, `aoe` can run its Daemon as a login service: a launchd
agent on macOS, a systemd user unit on Linux. The service runs
`aoe serve --foreground --no-open` at login (with `--core-only` when the Web
dashboard is disabled) and does not restart on its own when it exits. It always passes `-p <profile>` for the profile installed, so a
later change to the default profile does not retarget the service. Debug builds
use a separate name and do not replace the release service.

```bash
aoe service install       # write, load and start the service
aoe service status        # show the service file and whether it is running
aoe service uninstall     # stop and remove the service
```

`aoe service install --no-start` stages the definition outside the service
manager's load path without loading or starting it; Clients can still start a
local Daemon until you run `aoe service install` again to publish and activate
the staged definition. Activation refuses while a local Daemon is running, so
stop it with `aoe serve --stop` first. It also accepts
`--binary PATH` to point the service at another `aoe` executable. Run the command
with the binary you want the service to use. A Homebrew Cellar path is replaced
by the stable `bin/aoe` link when that link exists. The macOS agent loads at
login. The systemd unit uses `Type=notify` and sets `KillMode=process` so a
stop keeps the tmux server and its panes alive.

Stop a service-owned Daemon with your service manager (or `aoe service
uninstall`). `aoe serve --stop` and `aoe killall` refuse while the service
manager owns the job. After you stop the manager job, `aoe serve` can start a
manual Daemon and `aoe serve --stop` or `aoe killall` can stop it; the service
definition and record stay until you reinstall or uninstall the service.

Run `aoe service install` again after an update to restart a running service
with the new binary; for a non-default profile pass it too, as in
`aoe -p work service install`. If you installed with `--binary PATH`, repeat
that option to keep it; otherwise reinstall uses the running executable, or its
stable Homebrew link. Installation refuses when a Daemon is already running and
holds the app directory; stop it with `aoe serve --stop` first. The service
only creates and removes files marked as its own. To replace or remove a
hand-written unit at the same path, pass `--adopt`.

## Uninstalling

Before `aoe uninstall`, run `aoe service uninstall` for each profile that has a
login service. The service runs the binary that `aoe uninstall` removes.

```bash
aoe uninstall
```

It prompts before removing the binary, the app data directory, and the tmux settings.
