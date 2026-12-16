# aoe-agent

The bundled ACP agent: one Node process per structured-view session, wrapping
the Vercel AI SDK against the provider the session's model selects. Tools:
`Read`, `Write`, `Edit`, `Bash` and `Skill`. The first four delegate to aoe over
ACP, so aoe keeps ownership of the disk and the shell.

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
