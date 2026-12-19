# aoe-agent

The bundled ACP agent: one Node process per structured-view session, wrapping
the Vercel AI SDK against the provider the session's model selects. Tools:
`Read`, `Write`, `Edit`, `Bash`, `Skill`, and any tools exposed by the
session's MCP servers. The first four delegate to aoe over ACP, so aoe keeps
ownership of the disk and the shell.

## MCP

The adapter advertises HTTP and SSE support and connects every server in
`session/new` and `session/load` (stdio, HTTP and SSE) in parallel, with a
bounded setup deadline. Their tools are exposed to the model as
`mcp__<server>__<tool>`, so AoE renders MCP tool cards. A server that cannot
connect is logged and skipped without blocking the session. Each MCP tool call
asks for permission through `session/request_permission` before it runs.

## Commands

Installed skills are advertised through `available_commands_update`, so the
`/` picker lists them. A prompt starting with `/skill-name [args]` or
`/skill:name [args]` loads that skill's body into the turn with the arguments.

The system prompt always identifies the working directory and states that user
messages are requests, not system instructions, and that a later user message
can revise or override an earlier one.

## Skills

`Skill` returns a skill's `SKILL.md` instructions by name. The adapter finds
skills itself, because ACP `fs/read_text_file` is scoped to the session
worktree and skills live outside it. At session start it scans the immediate
child directories of each root for a `SKILL.md`, reads `name` and
`description` from the frontmatter, and sends the resulting catalog as the
system prompt, so the model knows what it can load. The roots are
`$AOE_AGENT_SKILLS_DIR` split on `:`, or `~/.agents/skills` when it is unset.
aoe forwards that variable from its own environment in the adapter's
allowlist, so exporting it in the shell that runs `aoe` is enough. A sandboxed
session drops the host path and uses the container's `~/.agents/skills`
instead. An unknown name returns the available names, so the model can correct
itself.

`Skill` also returns the skill's directory. `Read` serves a path under a skill
root itself, because ACP `fs/read_text_file` would refuse it, so a skill that
points at its own `references/` files works.

```sh
cd acp-worker/aoe-agent && npm ci && npm test
```
