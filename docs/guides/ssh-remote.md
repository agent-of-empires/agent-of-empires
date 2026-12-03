# SSH remote client

## Install on NixOS

The full interface is on the fork's `feature/ssh-full-interface` branch, not an
upstream release. On the laptop:

```sh
git clone --branch feature/ssh-full-interface https://github.com/tidley/agent-of-empires.git
cd agent-of-empires
nix build .#default
./result/bin/aoe --remote devbox
```

To install it in your user profile:

```sh
nix profile install .#default
aoe --remote devbox
```

These commands require the `nix-command` and `flakes` experimental features.
If they are not enabled, add `--extra-experimental-features 'nix-command flakes'`
after `nix` in each command. The package includes SSH and Linux clipboard
helpers for Wayland and X11. The default package does not build the web dashboard
or require Node. A first clean build can take about an hour.

Install this client on the laptop. The remote daemon must already be running;
you do not need to replace it or restart existing Sessions when its schema and
protocol match the host UI helper described below.

## Host UI helper

The full interface runs on the host, where its files, tmux server, settings and
Session-management operations belong. Build the same branch on that host and
install its Client beside the existing binary:

```sh
cargo build --profile dev-release
install -Dm755 target/dev-release/aoe "$HOME/.local/lib/aoe-remote/aoe"
```

Build-storage adapters can redirect `target`; use the output path they report.
This installs only the UI helper, not a daemon or service. AoE checks this path
first, then `aoe` on the host's PATH. To select another matching binary:

```sh
aoe --remote devbox --remote-binary /absolute/path/to/aoe
```

The helper does not migrate data, start a daemon or restart one. It refuses
incompatible schemas or daemon protocols rather than changing them. If an older
host needs an upgrade, follow [Upgrades and recovery](../upgrading.md) separately.
Until then, the limited API-only picker remains available:

```sh
aoe --remote devbox --remote-picker
```

## Connect

Run the client on your laptop, not inside an SSH shell:

```sh
aoe --remote devbox
```

`devbox` is an ordinary SSH host alias from your laptop's SSH configuration.
SSH handles authentication, host-key checks and jump hosts normally. AoE owns a
private SSH master and opens the full host TUI through its PTY. It forwards only
Unix sockets, including a private clipboard channel back to the laptop. It does
not open a TCP listener or copy credentials.

The default discovery path is
`${XDG_CONFIG_HOME:-$HOME/.config}/agent-of-empires/daemon/api.sock` on the remote
Linux host. To pin another socket, specify it explicitly:

```sh
aoe --remote devbox --remote-socket /absolute/path/to/daemon/api.sock
```

The full host UI binary must use the same app namespace as that socket. The SSH
client requires Linux or macOS and SSH stream-local forwarding. The interface
starts on the host's default profile; its profile picker remains available.
`--profile`, `--daemon-url`,
`AOE_DAEMON_URL` and subcommands cannot be combined with `--remote`.

## Sessions and clipboard

The normal AoE sidebar, previews, settings, dialogs and Session-management controls
remain visible. These are the existing host TUI, not a second dashboard. In SSH
mode, Enter opens embedded live input for terminal Sessions, without changing the
host's saved attach preference. Tab can still attach tmux directly.

In embedded live input:

- **Ctrl+Q** returns to home navigation. It does not stop the agent.
- **Drag to select** in the AoE preview copies through the laptop's clipboard
  helper and OSC 52. Normal host TUI selection rules still apply.
- **Ctrl+V** reads a PNG image from the laptop clipboard and uploads it through
  the existing authenticated image API. Only the returned attachment path is
  pasted into this Session. No Enter is sent. Review the draft before submitting.
- Normal terminal text paste stays a bracketed paste. It does not submit the draft.

PNG paste is enabled only in the terminal agent pane's embedded live input, not
dialogs, paired shells, structured composers or direct tmux attachment. Outside
that surface, Ctrl+V passes through without reading the laptop clipboard. The
API-only picker retains its earlier fullscreen viewer controls.

Image clipboard reading currently requires **Linux**, with `wl-paste` from
`wl-clipboard` on Wayland or `xclip` on X11. Text copy uses `wl-copy`, `xclip`,
`xsel`, or macOS `pbcopy`; OSC 52 is also sent. No clipboard content is read until
the host processes a supported Ctrl+V gesture. The laptop first grants a bounded,
expiring, single-use permit without reading the clipboard. The host's ordered key
handler confirms the current Session and redeems that permit. Requests without a
local gesture cannot read the clipboard, and changed targets refuse the paste.
PNG uploads are limited to 5 MiB. Images are stored in the
Session's ignored `.aoe-pasted-images` directory and use the daemon's normal
cleanup policy and sandbox path translation.

If SSH closes, the client does not replay input or retry an uncertain upload.
The SSH subprocesses and temporary sockets are removed when
the client exits. Run the command again to reconnect. Existing agents and their
conversations remain on the host.

File editing and other host-bound operations run on the host. The connection does
not install either binary or change your SSH configuration for you.
