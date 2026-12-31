# Repository Guidelines

> `CLAUDE.md` links to this file. Edit `AGENTS.md` only.

## Where to look

- `src/core.rs`: modules of the `aoe-core` crate; `server`, `tui` and `cli` stay in the root crate.
- `src/process/`: OS process handling plus reusable worker supervision.
- `src/events/`: durable topic event log used by ACP and plugins.
- `src/migrations/`: versioned migrations for persisted data.
- `tests/e2e/`: full-binary tests. See [E2E tests](#e2e-tests).
- `aoe-plugin-api/`: public plugin manifest and capability types.
- `docs/development/`: contributor and architecture references.

## Commands

```sh
cargo build                         # TUI + daemon, no Node needed
cargo build --features web          # web dashboard, requires Node and npm
cargo build --profile dev-release   # optimized local build without LTO
cargo nextest run --workspace       # needs cargo-nextest, as CI does
cargo fmt --all
cargo clippy --workspace
AGENT_OF_EMPIRES_DEBUG=1 cargo run
```

Debug builds use an isolated app directory, tmux socket and `aoe_dev_` session
prefix, with `aoe serve` on port 8081. Release and `dev-release` builds use the
installed app's namespace and port 8080. `AOE_TMUX_SOCKET` overrides the socket.

For web commands and tests, read `web/AGENTS.md`.

Stay on one feature set per worktree. Each distinct combination of features is a
separate build hash, so cargo keeps a full extra copy of the root crate in `target/`
for every one you run: plain `cargo nextest run` and `cargo nextest run --features web` cost
roughly twice the disk of either alone. Pick the narrowest set that covers your
change rather than running several to be thorough. `--all-targets` links all
twenty-odd test binaries separately; keep it for a pre-push check, not routine
iteration. To test only core, use the plain command with a test filter, not
`-p aoe-core`: that resolves other features, links system libraries and compiles
core again.

Run cargo in the foreground. Do not detach it with `&`, `nohup`, or
`sh -c '...' &`: if that cargo is killed, its `rustc` children keep running
under PID 1, each holding several GB of memory with no consumer.

## Code rules

- Let `cargo fmt` and `cargo clippy` decide style; fix warnings.
- Do not add dead code or `#[allow(dead_code)]`.
- Keep comments short and precise. Add one only when the code cannot clearly express a
  non-obvious reason or invariant; do not restate code or preserve
  implementation history.
- Leave the comments around a change shorter than you found them: prune
  narration, repeated rationale, and implementation history as you touch them.
- Add standalone documentation only for a durable user workflow, public
  contract, or cross-cutting invariant. Keep implementation details with the
  code; do not add feature inventories, rollout history, or duplicate guides.
- Link to one canonical source instead of restating it. Delete or update stale
  documentation in the same change that makes it stale.
- Do not use em dashes or `--` as prose separators in hand-written docs and
  comments.
- Keep OS-specific behavior in `src/process/{macos,linux}.rs`.
- Breaking changes do not need compatibility shims unless explicitly requested.
- Write an error a user sees in plain words: what happened, what became of their
  Session or message, and what to do next. For example, "The agent stopped
  responding. Your conversation is saved. Press Retry to start it again.", not
  "stdout eof (native; established)".
- Name only buttons and commands that are there at that moment, and claim only what is
  known.
- Keep internal terms, internal ids and the raw cause out of the sentence. Put them in
  the log, or in a detail below it.

Settings are declared once on their `Config` field with `#[setting(...)]`.
Read `docs/development/adding-settings.md` before adding one; do not create
parallel field registries or override structs.

## Daemon and Clients

The Daemon is becoming the single owner of Session runtime state and of the
config it reads; the TUI, CLI and Web dashboard are Clients that reach it only
through its API (#2734, terms in `CONTEXT.md`). Build toward that:

- Put a new Session state change or Daemon-read config write behind a Daemon
  endpoint, and have each Client call it.
- A user-facing feature added to the TUI or the Web dashboard belongs in the
  other one too. Build both in the same PR, or open an issue for the missing
  side and link it in the PR. Leave one out only when it makes no sense there
  (a phone gesture, a tmux key), and say so in the PR.
- In a Client, tell errors apart by status and `AoE-Error-Code`; when a Client
  needs to name a refusal, add an `ApiErrorCode` on the Daemon.
- Read ADRs [0003](docs/adr/0003-local-transport-uds-service-and-disk-fallback.md)
  and [0004](docs/adr/0004-cli-writes-through-the-daemon.md) before changing how
  a Client reaches the Daemon.

## Tests

Use in-module unit tests for pure logic and `tests/` for integration behavior.
Tests must be deterministic, isolated from user state, and clean up resources.
CI runs the non-e2e suites with `cargo nextest run`, one process per test, so
every test must pass when run alone. nextest skips doctests; write examples
that need checking as unit tests.
Tmux sockets isolate servers, not user configuration. Fixtures targeting `^.0`
must use managed session creation or reuse `append_pane_base_index_args` from
`src/tmux/utils.rs`.

### When a test is worth having

Write one for:

- a feature's main path: one user story, at the cheapest level that shows it;
- a refusal or limit that protects auth, sandbox isolation, stored data,
  migrations, the plugin API, or who owns a process or tmux session;
- a fixed bug a later change could bring back: one test, for its cause.

Do not write one for:

- what the code already says: constants, defaults, getters, derived
  implementations, serde round trips, a schema or registry listed again;
- wording, colors, layout or hints, unless that is the bug being fixed;
- another case of a covered branch, or a race nobody has seen whose worst
  result is cosmetic or corrects itself;
- behavior already tested at another level. Keep the lowest level that
  reaches it;
- what a mock does, or a reviewer's "what if" with no path to it in real use.

A PR may add no tests; say why in one sentence. Keep a test to about 40 lines,
setup included. A PR that adds more test lines than product lines, beyond one
test for a fixed bug, says why. Extend or replace a test before adding one, use
table cases when setup is shared, and delete in the same PR the tests a change
makes redundant.

When an existing test fails, fix the code first. Change or delete the test only
if that behavior is the purpose of the PR, and name it in the description.

### Running and writing tests

Do not use fixed sleeps to assume another task has progressed. Use a channel,
barrier, or an observable predicate with a deadline. A deadline bounds failure;
it does not establish completion. Before negative assertions, establish the
causal precondition and retain the relevant observation window.
Use paused Tokio time only when every clock affecting the assertion is Tokio,
and still await completion after advancing it.

When a test flakes, follow [debugging CI flakes](docs/development/debugging-ci-flakes.md).

Choose the cheapest test that can catch the regression. Rust unit tests and
Vitest are preferred; browser and full-binary tests are for behavior that needs
those environments. Test code is more than half of the Rust code, and every
1,000 lines of it add about 15 MB to what compiling the library tests needs.

### E2E tests

Run `cargo test --test e2e`; add `web` for dashboard
coverage. New e2e tests use `#[parallel]`. Reserve `#[serial]` for tests
that mutate process-global state. The harness already isolates HOME,
tmux sockets, and session names. Tests auto-skip unavailable external tools.

Use `RECORD_E2E=1` to record local review artifacts. See `tests/e2e/harness.rs`
for the harness API.

## Pull requests

Follow [CONTRIBUTING.md](CONTRIBUTING.md) for branches, titles and the PR
template, and [MAINTAINERS.md](MAINTAINERS.md) for review and merge rules.

- A PR does what its issue or the latest agreed comment asks, and nothing more.
  If you asked a question there, wait for the answer before you build.
- Anything else you find that is already on `main`, also through a review or a
  bot, gets [an issue](CONTRIBUTING.md#follow-ups) and stays out of this PR.
  Exceptions: wrong documentation, and comments around the lines you change. A
  P3 needs no issue; report a vulnerability privately, as
  [SECURITY.md](.github/SECURITY.md) says.
- Before review, run the checks in [CONTRIBUTING.md](CONTRIBUTING.md), adding
  `--features web` to Clippy and tests when relevant.
- For `web/` changes also run its format, lint, type, and applicable test checks
  from `web/AGENTS.md`.
- Push once per round of fixes, not after each small change: every push to a
  PR restarts its CI run.
- Update the documentation a change makes materially wrong or incomplete in the
  same PR: `docs/`, `CONTEXT.md`, ADRs, and generated references such as
  `docs/cli/reference.md`. Do not add docs for unchanged behavior; correcting
  documentation that is already wrong is in scope for any PR, docs-only ones
  included.
- Do not add reviewers; CODEOWNERS routes each PR. When a review asks for
  changes on a head you have since fixed, dismiss that stale review and
  re-request the same reviewer, leaving the CODEOWNERS request in place.
- Keep a PR within one owner area where possible; split changes that cross
  areas.
- When reviewing, follow the [rubric](CONTRIBUTING.md#review-rubric), and treat
  documentation a PR leaves materially stale as a finding worth raising.
- When reviewing a visible dashboard or TUI change, request changes until the PR
  description shows it in a screenshot or short video
  ([rule](CONTRIBUTING.md#pull-requests)).
- When reviewing, check open issues and epics (and ADRs/`CONTEXT.md`) for the
  architectural or design direction a change touches. Agent support is migrating
  out of core into plugins (#5308, #5289): agent-specific behavior belongs in a
  plugin rather than in core, except the fallbacks the plan keeps there (for
  example pane detection, which a plugin's declared rules replace for status only
  for a Session whose launch declaration matches an enabled declaration, while
  mode and prompt-box readiness stay core's, per
  [ADR 0008](docs/adr/0008-agent-integrations-are-plugins.md); OMP's cutover has
  landed, so its pane read now requires its plugin). A PR that
  contradicts an agreed migration plan is a blocking finding even when it is
  locally correct; name the issue or ADR it conflicts with.

Codecov shows the patch coverage of web changes without failing on it, and fails
a project drop beyond its threshold. Do not add a test only to move coverage;
say in the PR why the lines need none.
Codecov reports only after the number of uploads set by `notify.after_n_builds`
in [codecov.yml](codecov.yml) lands. The change gate decides which jobs upload;
see [CONTRIBUTING.md](CONTRIBUTING.md#pull-requests). Nothing is carried forward.

Do not change git configuration without explicit approval. Adding a contributor
fork remote for review is the only exception.

## Stored data and generated content

Persisted schema or path changes require a migration in `src/migrations/`; see
`docs/development/adding-a-migration.md`. Do not add inline compatibility paths.

`docs/cli/reference.md` is generated from clap help via `cargo xtask gen-docs`.
Edit the CLI source and regenerate it. Documentation content lives in `docs/`;
the website publishes only the pages listed in `website/scripts/sync-docs.mjs`.
Follow `docs/development/adding-a-website-page.md` for new pages.

Every non-Rust, non-TOML asset embedded with `include_*` must be added to
`commonArgs.src` in `flake.nix`; CI checks this with
`scripts/check-nix-embedded-assets.py`.

Runtime state belongs in the platform app directory, never in commits. Use
ignored paths for experiments.

Read `DESIGN.md` before visual changes.

## Agent skills

### Issue tracker

Issues live in GitHub Issues for `agent-of-empires/agent-of-empires`, via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Only `needs-triage` and `ready-for-agent` exist. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: root `CONTEXT.md` plus `docs/adr/`. See `docs/agents/domain.md`.

# Agent Rules <!-- tessl-managed -->

@.tessl/RULES.md follow the [instructions](.tessl/RULES.md)
