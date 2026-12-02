# SSH remote client

## Install on NixOS

This feature is on the fork's `feature/ssh-remote-clipboard` branch, not an
upstream release. On the laptop:

```sh
git clone --branch feature/ssh-remote-clipboard https://github.com/tidley/agent-of-empires.git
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
or require Node. The first build can take several minutes.

Install this client on the laptop. The remote daemon must already be running;
you do not need to replace it or restart existing Sessions.

## Connect

Run the client on your laptop, not inside an SSH shell:

```sh
aoe --remote devbox
```

`devbox` is an ordinary SSH host alias from your laptop's SSH configuration.
SSH handles authentication, host-key checks and jump hosts normally. AoE forwards
the remote daemon's Unix API to an owner-only temporary Unix socket on the laptop.
It does not open a TCP listener, copy credentials, start a daemon, migrate data or
restart an agent. The remote daemon must already be running.

The default discovery path is
`${XDG_CONFIG_HOME:-$HOME/.config}/agent-of-empires/daemon/api.sock` on the remote
Linux host. For another installation, specify its socket explicitly:

```sh
aoe --remote devbox --remote-socket /absolute/path/to/daemon/api.sock
```

The SSH client requires Linux or macOS and SSH stream-local forwarding. The
picker uses the remote daemon's default profile. `--profile`, `--daemon-url`,
`AOE_DAEMON_URL` and subcommands cannot be combined with `--remote`.

## Sessions and clipboard

Select a Session and press Enter. Terminal views use the daemon's existing live
WebSocket, not local tmux access. Structured views retain their existing API path.

In a terminal view:

- **Ctrl+Q** returns to the picker. It does not stop the agent.
- **Ctrl+O** explicitly takes control if another viewer owns the pane.
- **Drag to select** copies text through the laptop's clipboard helper and OSC 52.
  For an application that uses the mouse, hold **Shift** to select locally rather
  than forwarding the drag. Some terminals reserve Shift+drag for their own
  selection; use that terminal's copy shortcut in that case.
- **Ctrl+V** reads a PNG image from the laptop clipboard and uploads it through
  the existing authenticated image API. Only the returned attachment path is
  pasted into this Session. No Enter is sent. Review the draft before submitting.
- Normal terminal text paste stays a bracketed paste. It does not submit the draft.

Image clipboard reading currently requires **Linux**, with `wl-paste` from
`wl-clipboard` on Wayland or `xclip` on X11. Text copy uses `wl-copy`, `xclip`,
`xsel`, or macOS `pbcopy`; OSC 52 is also sent. No clipboard content is read until
you press Ctrl+V. PNG uploads are limited to 5 MiB. Images are stored in the
Session's ignored `.aoe-pasted-images` directory and use the daemon's normal
cleanup policy and sandbox path translation.

If SSH or the live connection closes, the client does not replay input or retry
an uncertain upload. The SSH subprocess and temporary socket are removed when
the client exits. Run the command again to reconnect. Existing agents and their
conversations remain on the host.

This picker provides remote views and input. Host-bound operations, including
local file editing and full tmux attachment, still require the host shell. It
does not install the laptop client or change your SSH configuration for you.
