# Agent of Empires

[![YouTube](https://img.shields.io/badge/YouTube-channel-red?logo=youtube)](https://www.youtube.com/@agent-of-empires)

An AI coding agent orchestrator with the building blocks for your own software factory. AoE runs and coordinates agents on your machine, each in a persistent session, optionally on its own branch and in a container. Assemble the pieces once, steer from the terminal or a browser, and the agents keep building while you are away.

The factory is yours. It runs locally on Linux or macOS, drives the agent CLIs you already use, and needs no account or hosted service, so no platform can reprice it or lock you in. Sessions run in tmux or under persistent workers, and their state is files in your own app directory.

## See it in action

<iframe width="100%" style="aspect-ratio:16/9;border-radius:8px" src="https://www.youtube-nocookie.com/embed/videoseries?list=UUjGgsnOCZXvvk6UwUQAuwPg" title="Agent of Empires YouTube Channel" frameborder="0" allow="accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture" allowfullscreen
></iframe>

![Agent of Empires Demo](assets/demo.gif)

## The building blocks

| Block | What it gives you |
|---|---|
| [Sessions](quick-start.md) | Each agent keeps running when you close the TUI, drop SSH, or crash your terminal. |
| [Worktrees](guides/worktrees.md) | A branch and directory per session, so agents work in parallel without colliding. |
| [Sandboxes](guides/sandbox.md) | Docker, Podman or Apple Container isolation for agents you leave unattended. |
| [Profiles](guides/configuration.md#profiles) | Separate settings and session lists per context. |
| [Structured view](structured-view.md) | Turns, approvals, background tasks and workflows as an interface instead of a terminal. |
| [Suggested sessions](guides/suggested-sessions.md) | Plugins and agents propose the next work; start it with one click, or let it start itself. |
| [Plugins](plugins.md) | New suggestion sources, panes and integrations. |
| [Web dashboard](guides/web-dashboard.md) | The local daemon serves the TUI, the CLI and a browser dashboard, from your phone too. |

## Who it is for

- **Solo builders.** One daemon on a laptop or a machine you own, reachable from any browser with `aoe serve --remote`.
- **Teams.** [CityHall](https://github.com/agent-of-empires/cityhall) adds users, SSO and roles, and runs one aoe daemon per person. Each daemon still serves one human ([ADR 0002](adr/0002-single-user-daemon-multi-user-in-cityhall.md)); the dashboard's [CityHall mode](guides/web-dashboard.md#cityhall-client-mode) is the end-user client.

AoE works with Claude Code, OpenCode, Mistral Vibe, Codex CLI, Gemini CLI, Antigravity CLI, Cursor CLI, Copilot CLI, Pi, Oh My Pi (OMP), Factory Droid, Hermes, Kiro CLI, Qwen Code, Kimi Code, and Prime Agent. `aoe agents` shows which are installed.

<div class="cta-box"> <p><strong>Ready to build?</strong></p> <p><a href="installation.html">Install AoE</a></p> </div>
