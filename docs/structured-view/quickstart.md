# Structured View Quickstart

The default AoE session is a **Structured view** session running the bundled `aoe-agent`
adapter against **Otari**, Mozilla AI's model gateway. Nothing global gets installed, no
`[acp]` section has to be hand-written, and the only thing you supply is the Otari key.

```bash
aoe setup
```

`aoe setup` prints every setting it wrote, how to undo it, and the session command that fits
this machine; it starts nothing itself. Where it installed the bundled adapter and finds no
other provider key, that command is:

```bash
aoe add . --agent aoe-agent --structured-view \
  --model openai-compatible:anthropic/claude-fable-5
```

With `ANTHROPIC_API_KEY` set and no gateway key it leaves out `--model`, since the adapter's
Anthropic default runs on that key, and an `OPENAI_BASE_URL` gateway gets an
`openai-compatible:<vendor>/<model>` placeholder to fill in.

Two things have to be in place first. The model id is what routes the turn through Otari, so
a session needs `OTARI_API_KEY` ([Create an Otari account](#create-an-otari-account)
below); a direct-provider model such as `claude-opus-4-7` uses that provider's key instead,
and [Choosing the model](#choosing-the-model) has the other forms. And the bundled adapter
has to be installed, which `aoe setup` does while `acp.auto_install_adapters` is on (the
default). With it off and no install agreed to, setup falls back to an agent that is already
on the machine and names it in the command it prints; on a machine with no such agent, it
keeps `aoe-agent` and prints the install command. With `[acp] restrict_agents` on, only agents in `acp.allowed_agents` are
chosen; if none of them is available, setup stops and names the list instead of saving a
default the supervisor would refuse.

## What `aoe setup` does

| Step | Effect |
|------|--------|
| Detect | Reads what `aoe agents` and `aoe acp doctor` already report: which agents resolve on this machine, and whether the bundled adapter is installed. |
| Default the agent | Writes `acp.default_agent = "aoe-agent"`, the one adapter AoE ships and maintains, while nothing is saved there. A saved value is kept, and `--agent` is how you change it. An agent `acp.allowed_agents` does not permit is never suggested, saved, or installed. |
| Default the view | Writes `acp.structured_view = "structured"` while it is still `auto`. `terminal` and `off` are left alone. |
| Pick the model | Unless a detected `OPENAI_BASE_URL` gateway supplies its own model ids or `ANTHROPIC_API_KEY` is set with no gateway key, writes `acp.acp_defaults.aoe-agent.model = "openai-compatible:anthropic/claude-fable-5"` while that agent has no model. Without it the adapter's own default is an Anthropic id your Otari key cannot authenticate. The model is written before a key exists, so exporting `OTARI_API_KEY` afterwards is enough. A model you set for `aoe-agent` is kept, and so is a `pin_model` with no model. |
| Install the adapter | Installs the bundled `aoe-agent` adapter into the data dir, as `aoe acp doctor --fix --adapter aoe-agent` does. With `acp.auto_install_adapters` off it asks first. |
| Otari guidance | With no gateway credential present, prints the account steps below. Setup never blocks on it. |

Every step except the write looks at this machine, while the write reaches the host its Daemon
runs on. With `AOE_DAEMON_URL` set to another host those are two different machines, so
`aoe setup` stops before doing anything and asks to be run there instead.

Flags:

- `--quick` never prompts. With `acp.auto_install_adapters` off, the adapter is installed
  only with `--install-adapter`; otherwise the install command is printed.
- `--install-adapter` is the consent, so an unattended run can install in one go.
- `--agent <name>` defaults to an agent that is already on this machine instead of the
  bundled one. Reusing `claude`, `codex`, `opencode` and friends keeps their existing login
  and needs no provider key of its own.

Re-running is safe: a setting already at the target value is not written again, and a run
without `--agent` never overwrites a default you saved (including one written by an earlier
`--agent` run). To undo, edit `config.toml` (see
`aoe settings explain acp.default_agent`) and remove the key, which restores the built-in
`claude-code`, or set it to the agent you want.

## Create an Otari account

`aoe-agent` needs a provider key; Otari is the gateway AoE defaults to.

1. Create a free account with GitHub, Google or email: https://otari.ai/dashboard/#/signup
2. Create an API key in the dashboard.
3. Export it where `aoe serve` runs. The Otari model `aoe setup` saved is already in place,
   so nothing else needs configuring:
   ```bash
   export OTARI_API_KEY="paste-the-key-here"
   ```
4. Start a session, pinning an id from Otari's catalogue if you want one other than the saved
   model:
   ```bash
   aoe add . --agent aoe-agent --structured-view \
     --model openai-compatible:anthropic/claude-fable-5
   ```

Otari serves an OpenAI-compatible API at `https://api.otari.ai/api/v1` (the `/api` prefix is
part of the path). Its model ids are vendor-namespaced, so a gateway id always carries the
`openai-compatible:` prefix described below.

- Getting started: https://docs.otari.ai/getting-started/quickstart
- Support: Mozilla AI Discord at https://discord.gg/4gf3zXrQUc

`OTARI_API_KEY` and `OTARI_BASE_URL` are on the `aoe-agent` provider allowlist, so the Daemon
passes them to the adapter without an `environment` override. The key is never printed; when
it is unset, the adapter's warning names the gateway base URL it would have used.

## Choosing the model

The model id selects the provider. `aoe-agent` reads it from `AOE_AGENT_MODEL`, which AoE
sets per session from `--model`, the model picker, or `acp.acp_defaults`; the Daemon forwards
only allowlisted provider variables, so exporting `AOE_AGENT_MODEL` in the shell does not
reach the adapter. The forms, all still supported:

| Model id | Provider | Request model |
|---|---|---|
| `claude-opus-4-7` | Anthropic | `claude-opus-4-7` |
| `anthropic:claude-sonnet-4-5` | Anthropic | `claude-sonnet-4-5` |
| `gpt-5` | OpenAI | `gpt-5` |
| `openai:gpt-5-mini` | OpenAI | `gpt-5-mini` |
| `gemini-2.5-pro` | Google | `gemini-2.5-pro` |
| `google:gemini-2.5-flash` | Google | `gemini-2.5-flash` |
| `openai-compatible:anthropic/claude-fable-5` | OpenAI-compatible gateway | `anthropic/claude-fable-5` |
| anything else | Anthropic, unchanged | the id as given |

An `openai-compatible:` id keeps everything after the prefix as the request's `model`, so
vendor-namespaced gateway ids need no rewriting. The endpoint and key come from the same
pair, chosen by its key: `OTARI_API_KEY` (with `OTARI_BASE_URL` if you set one) else
`OPENAI_BASE_URL` with `OPENAI_API_KEY` for a gateway you already run, else Otari's root with
a missing key reported. `aoe setup` detects by that rule too, so a lone `OTARI_BASE_URL`
beside a complete OpenAI pair leaves the pair in charge. Both are per adapter, not per
session, so they are environment, not settings.

`aoe setup`, and the first Structured launch of `aoe-agent` with no model set, therefore save
an Otari model for `aoe-agent`, so the first Structured session reaches Otari without a
`--model` flag. Neither saves one when an `OPENAI_BASE_URL` gateway is in charge, when
`ANTHROPIC_API_KEY` is set with no gateway key (the adapter's Anthropic default runs on it),
or when `pin_model` is on with no model. Any `--model` or picker choice still wins over it.
The launch saves it in the Session's profile, so a profile with other credentials detects its
own. A host launch whose profile has a `before_session` hook gets no Otari model, saved or
not, since the hook may supply the key: it runs on the adapter's Anthropic default, so set a
model for `aoe-agent` yourself when the hook supplies an Otari key.

One user turn may take up to 64 model steps by default. Set `AOE_AGENT_MAX_STEPS` to a
positive integer to change that limit. An invalid value falls back to 64. When the limit
ends a turn before the model finishes, the adapter appends a notice and reports
`max_turn_requests` instead of a normal end, so the turn does not look finished. This also
holds when the model had already written some text before its last tool call.

## Requirements

- Node.js 22.6 or newer for `aoe-agent`, which runs from TypeScript sources with
  `--experimental-strip-types`. `aoe acp doctor --fix` downloads the pinned runtime when none
  qualifies.
- A provider key: Otari via `OTARI_API_KEY`, or `ANTHROPIC_API_KEY`, `OPENAI_API_KEY` or
  `GOOGLE_GENERATIVE_AI_API_KEY`.

See [Structured View](../structured-view.md) for the full agent list, provider allowlists and
troubleshooting.
