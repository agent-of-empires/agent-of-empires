<p align="center">
  <img src="assets/logo.png" alt="Agent of Empires" width="128">
  <h1 align="center">Agent of Empires (AoE)</h1>
  <p align="center">
    <a href="https://trendshift.io/repositories/22434" target="_blank"><img src="https://trendshift.io/api/badge/repositories/22434" alt="agent-of-empires%2Fagent-of-empires | Trendshift" style="width: 250px; height: 55px;" width="250" height="55"/></a>
  </p>
  <p align="center">
    <a href="https://github.com/agent-of-empires/agent-of-empires/actions/workflows/ci.yml"><img src="https://github.com/agent-of-empires/agent-of-empires/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
    <a href="https://runs-on.com"><img src="https://img.shields.io/badge/CI%20runners-RunsOn-2ea44f" alt="CI runners: RunsOn"></a>
    <a href="https://formulae.brew.sh/formula/aoe"><img src="https://img.shields.io/homebrew/v/aoe" alt="Homebrew"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-yellow.svg" alt="License: MIT"></a>
    <a href="https://clawhub.ai/njbrake/aoe"><img src="https://img.shields.io/badge/ClawHub-aoe-blue" alt="ClawHub"></a>
    <br>
    <a href="https://www.youtube.com/@agent-of-empires"><img src="https://img.shields.io/badge/YouTube-channel-red?logo=youtube" alt="YouTube"></a>
    <a href="https://x.com/agentofempires"><img src="https://img.shields.io/badge/follow-%40agentofempires-black?logo=x&logoColor=white" alt="Follow @agentofempires"></a>
    <a href="https://discord.gg/5N3QKX3f6s"><img src="https://img.shields.io/badge/Discord-Mozilla.ai-5865F2?logo=discord&logoColor=white" alt="Discord"></a>
  </p>
</p>

**Building blocks for your own software factory.** aoe runs AI coding agents
on your machine, each in a persistent session on its own branch, optionally in
a container. Assemble the pieces once, steer from the terminal or a browser,
and the agents keep building while you are away.

The factory is yours. It runs locally, drives the agent CLIs you already use,
and needs no account or hosted service: no platform can reprice it or lock you
in.

<p align="center">
  <img src="docs/assets/demo.gif" alt="Agent of Empires Demo" width="800">
  <br>
  <a href="https://www.youtube.com/watch?v=Kk8dX_F-P4E">Watch the getting started video</a>
</p>

<p align="center"><sub>The same agents, from any browser:</sub></p>

<table align="center">
  <tr>
    <td align="center" valign="middle">
      <img src="docs/assets/web-desktop.gif" alt="Web dashboard on a laptop" width="560">
      <br><sub><b>Desktop</b>: full dashboard, terminal, and diffs</sub>
    </td>
    <td align="center" valign="middle">
      <img src="docs/assets/web-mobile.gif" alt="Web dashboard on a phone" width="200">
      <br><sub><b>Phone</b>: structured view</sub>
    </td>
  </tr>
</table>

## The building blocks

[Sessions](https://www.agent-of-empires.com/docs/quick-start/) that outlive
your terminal, [worktrees](https://www.agent-of-empires.com/guides/worktrees/)
and [sandboxes](https://www.agent-of-empires.com/guides/sandbox/) to run agents
in parallel and unattended, [profiles](https://www.agent-of-empires.com/docs/guides/configuration/#profiles),
the [structured view](https://www.agent-of-empires.com/docs/structured-view/)
with background tasks and workflows,
[suggested sessions](https://www.agent-of-empires.com/guides/suggested-sessions/),
[plugins](https://www.agent-of-empires.com/docs/plugins/), and a local daemon
with a [web dashboard](https://www.agent-of-empires.com/guides/web-dashboard/)
you can reach from your phone. What each one does is on the
[docs home](https://www.agent-of-empires.com/docs/#the-building-blocks).

**Solo builders** run one daemon on a machine they own. **Teams** add
[CityHall](https://github.com/agent-of-empires/cityhall), which brings users,
SSO and roles, and runs one aoe per person.

## Special thanks

<p align="center">
  <a href="https://aws.amazon.com/"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/thanks/aws-white.png"><img src="assets/thanks/aws.png" alt="AWS" height="40"></picture></a>
  &nbsp;&nbsp;&nbsp;
  <a href="https://tessl.io/"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/thanks/tessl-white.svg"><img src="assets/thanks/tessl.svg" alt="Tessl" height="32"></picture></a>
  &nbsp;&nbsp;&nbsp;
  <a href="https://runs-on.com/"><img src="assets/thanks/runs-on.png" alt="RunsOn" height="40"></a>
  &nbsp;&nbsp;&nbsp;
  <a href="https://www.mozilla.ai/"><picture><source media="(prefers-color-scheme: dark)" srcset="assets/thanks/mozilla-ai-white.svg"><img src="assets/thanks/mozilla-ai.svg" alt="Mozilla.ai" height="22"></picture></a>
</p>

[AWS](https://aws.amazon.com/) and [Tessl](https://tessl.io/) for usage
credits, [RunsOn](https://runs-on.com/) for the CI runners, and
[Mozilla.ai](https://www.mozilla.ai/) for hosting our Discord community.

## Install

Requires [tmux](https://github.com/tmux/tmux/wiki) on Linux or macOS.
[Docker](https://www.docker.com/) is optional, for sandboxing.

```bash
brew install aoe
# or
curl -fsSL https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/main/scripts/install.sh | bash
```

Nix and source builds are covered in
[Installation](https://www.agent-of-empires.com/docs/installation/).

```bash
aoe                          # Launch the TUI (press ? for help)
aoe add --cmd claude         # Create a session running Claude Code
aoe serve                    # Start the web dashboard
```

## Documentation

- [Quick start](https://www.agent-of-empires.com/docs/quick-start/) and
  [guides](https://www.agent-of-empires.com/guides/)
- [CLI](https://www.agent-of-empires.com/docs/cli/reference/) and
  [HTTP API](https://www.agent-of-empires.com/docs/api/) references
- [Roadmap](https://github.com/orgs/agent-of-empires/projects/1)

## FAQ

**What happens when I close aoe?** Nothing. Sessions keep running in the
background until you delete them. `Ctrl+b d` detaches from a terminal session;
`Ctrl+Q` leaves the structured view.

**Which agents are supported?** Run `aoe agents` for the list and what is
installed on your machine.

**Does it work on Windows?** Only through WSL2. AoE depends on tmux and POSIX
process handling.

**Is it just tmux?** Terminal sessions are plain tmux sessions you can
`tmux attach` to. AoE adds status detection, worktrees, sandboxes, the
dashboard and diff review around them.

## Contributing

Start with [CONTRIBUTING.md](CONTRIBUTING.md). Area owners and merge rules are
in [MAINTAINERS.md](MAINTAINERS.md); local builds are in
[docs/development.md](docs/development.md). AoE is inspired by
[agent-deck](https://github.com/asheshgoplani/agent-deck). Office hours run
Tuesdays at 9:00am ET on Discord:
[RSVP to the next one](https://discord.com/events/1089876418936180786/1541803604036419725).

## License

MIT License. See [LICENSE](LICENSE) for details.

One file, `src/tui/hyperlink.rs`, contains code derived from
[herdr](https://github.com/herdrdev/herdr) under the Apache License 2.0. See
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and
[licenses/Apache-2.0.txt](licenses/Apache-2.0.txt).
