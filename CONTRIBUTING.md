# Contributing to AoE

Search existing [issues](../../issues) and [pull requests](../../pulls) before
starting. Discuss significant features or architecture changes in an issue.
All contributions follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Contribution scope

AoE favors a simple, focused core. Explain how a feature fits existing workflows
and justifies added interface, configuration, and maintenance complexity, not just
a small diff. Maintainers decide fit; discussion can change that judgment, but
these guidelines do not guarantee acceptance.

- Keep initial feature suggestions brief: explain the user problem, existing
  workflow's limits, and proposed change. Read and edit your submission yourself,
  including AI-generated text; respect maintainer reading time.
- Check assignees and active PRs to avoid duplicate work. Agree on significant
  designs, acceptance criteria, and non-goals before implementation; an issue
  alone is not approval. Follow the latest agreed scope or ask to revisit it.
- Fix the responsible layer, respect user configuration, and keep approved
  opt-in behavior opt-in. Reuse existing sources of truth; justify new dependencies
  and explain which build paths need them.
- Keep unrelated improvements separate. Provide reproducible evidence and show
  changed behavior working, following the [testing guidance](AGENTS.md).

## Setup

Install Rust, Git, tmux, and [cargo-nextest](https://nexte.st) (`cargo install
cargo-nextest --locked`). Node.js and npm are needed only for the web dashboard.

```sh
git clone https://github.com/YOUR_USERNAME/agent-of-empires.git
cd agent-of-empires
git remote add upstream https://github.com/agent-of-empires/agent-of-empires.git
cargo build
cargo nextest run --workspace
```

See [Development](docs/development.md) for local builds, logging, the web dev
server, and the optional shared build cache.

## Changes

- Use a `feature/`, `fix/`, `docs/`, or `refactor/` branch.
- Follow the coding and testing rules in [AGENTS.md](AGENTS.md).
- Format with `cargo fmt` and run `cargo clippy --workspace`. Handle `#[must_use]`
  results; use `_ = ...` only for intentional discards. Scope lint exceptions
  narrowly and explain them with `reason = "..."`.
- Update the documentation your change makes materially wrong or incomplete in
  the same PR: `docs/`, `CONTEXT.md`, ADRs, and generated references such as
  `docs/cli/reference.md`. Do not add docs for unchanged behavior; correcting
  documentation that is already wrong is in scope for any PR, docs-only ones
  included.
- Keep tests deterministic and isolated from user state.
- Use conventional commit and PR titles, for example
  `fix: preserve sessions after reconnect`.

`feat`, `fix`, `perf`, `security`, and `revert` changes appear in generated
release notes. Maintenance types such as `build`, `chore`, `ci`, `docs`,
`refactor`, `style`, and `test` do not. A web scope follows the same rule, so
`feat(web)` is visible and `refactor(web)` is not. The PR title check enforces
`<type>(<scope>)?: <lowercase subject>`. A `!` after the type or scope proposes
a major release; use it only for breaking changes that warrant one.

### Plugin API version

`API_VERSION` in [aoe-plugin-api](aoe-plugin-api/src/lib.rs) rises at most once
per release, not once per PR. Raise it by one only while it equals
`RELEASED_API_VERSION`, the last release's number. Otherwise another PR already
raised it for the next release: keep `main`'s number and gate your new keys at
it. A test fails when the two are more than one apart. Do not edit
`RELEASED_API_VERSION` to make room; the release PR updates it.

A new key's gate has to be above `RELEASED_API_VERSION` when it merges, so check
again if a release ships while your PR is open. A gate that is no longer above it
has shipped without your key: take the next number. No test catches this.

## Pull requests

Open the PR against `main` and complete the template. Include:

- what changed and why;
- how it was tested;
- related issues.

A change people can see in the dashboard or the TUI needs a screenshot or a short
video of it in the PR description before it merges. The
[record-pr-demo skill](.claude/skills/record-pr-demo/SKILL.md) shows how to
make one for either.

AI agents propose; humans approve scope and implementation, review changes, and
decide issue disposition or merge. You remain responsible for AI-assisted work:
disclose tools and use in the [PR template](.github/pull_request_template.md)
and answer reviewer questions yourself, not with generated replies.

Before requesting review, run:

```sh
cargo fmt --all -- --check
cargo clippy --workspace
cargo nextest run --workspace
```

Web changes have additional checks in [web/AGENTS.md](web/AGENTS.md).

A skipped macOS check is not coverage. The `macOS gate` job in
[tests.yml](.github/workflows/tests.yml) runs macOS when a changed file (or
its old name, for a rename) is on its sensitive-path list, or a changed line
adds or removes a macOS `cfg`, a portable `aoe-daemon-client` module stops
being portable, or the PR touches any `aoe-daemon-client` file outside the
portable list in the gate. It also runs macOS when it cannot inspect the diff: 300 or more
changed files, or a Rust or TOML file with no patch, by its new or old name.
`Cargo.lock` is sensitive only in the merge queue, so a lockfile-only PR skips
macOS and the queue runs it, unless the PR already passed macOS on that head.
When adding macOS-specific code or tests outside its covered paths, extend the sensitive-file list in
[macos-gate.cjs](.github/scripts/macos-gate.cjs). To force a run, add
`ci-macos` and re-run the `macOS gate` job. The first merge-queue entry skips
macOS when its PR already passed it on the same head, label or not. So does an
entry whose group must use GitHub's Macs because a fork or Dependabot PR is in
it, unless its own PR changes `.github/` or has the `ci-macos` label. A fault
that shows only on macOS, and only together with changes merged or queued since
that test, is then found on `main`.

On pushes to `main` one commit at a time runs macOS and only the newest waits;
the commits in between show it as skipped
([macos-turn.cjs](.github/scripts/macos-turn.cjs)).

On pull requests the `Change gate` job in tests.yml skips jobs a change cannot
affect ([change-gate.cjs](.github/scripts/change-gate.cjs)). A rename counts
under both its old and new path. Markdown, `docs/`
and `website/` files are docs, except Markdown under `.github/`, `web/src/`
and `web/tests/helpers/`, which counts as code, and under `acp-worker/`, which
counts as a web change. PRs with only docs or files of the phone app (`mobile/`) skip
every web job and Rust test leg; [mobile.yml](.github/workflows/mobile.yml) tests the app. PRs with no change to a non-Markdown file under `web/` and none under
`acp-worker/` or `.github/` (Markdown included) skip Vitest, Bundle Analysis
and mocked Playwright.
PRs that change only `web/` files outside `web/src/` and `web/tests/helpers/`
skip the core-rest and bare-core legs. These skips need the gate to read the
full file list: a diff of 300 or more files, or a failed gate, runs every job
(a same-repository `release-plz-` PR skips them either way). The merge queue runs every job.

Releases ship from a release-plz PR, with daily nightlies of `main`.
Maintainer instructions live in
[docs/development/releases.md](docs/development/releases.md).

Merge rules and area owners are in [MAINTAINERS.md](MAINTAINERS.md).

## Follow-ups

- Fix a problem your PR creates in that PR, whatever its priority (a problem, not a nit). An issue filed for it ships the bug, and a plugin API field that ships becomes a contract plugins rely on.
- List next steps and out-of-scope ideas in the PR description under **Not done**.
- Open a follow-up issue only for behavior already on `main`, with a reproduction or the code path. One exception: the missing TUI or Web side of a new feature (see [AGENTS.md](AGENTS.md)). Several follow-ups from one PR go in one issue as a checklist.
- Whoever opens a follow-up issue is assigned to it. Maintainers set priority labels.

## Review rubric

Reviewers tag each requested change with a priority:

- **P1**: breaks behavior, security, or stored data. Blocks merge.
- **P2**: a correctness, test, or maintainability gap this PR should close.
  Blocks merge if it risks security or data loss, mistakes a migration or
  stored data, regresses user-visible behavior, or is one of three or more P2s
  in the review. A P2 the PR itself creates blocks merge; a P2 in older code is
  listed as non-blocking, even when it matches a condition above.
- **P3**: a nit or optional improvement. Never blocks merge and needs no
  follow-up issue; mention it only when useful.

A request for a test names the rule in
[AGENTS.md](AGENTS.md#when-a-test-is-worth-having) it falls under; a missing
test outside those rules is not a finding. A test those rules exclude is a P2.

Every requested change states what would satisfy it. Documentation a PR leaves
materially stale counts as a finding: give it the priority its impact warrants
and name the document that must change. Do not ask for docs describing behavior
the PR does not change; correcting documentation that is already wrong is in
scope for any PR.

Reviewers also check open issues and epics for architectural or design direction
before approving. A change that works against an agreed plan, such as adding
agent-specific code to core where the plan moves that behavior into a plugin
(#5308, #5289), is a blocking finding even when it is locally correct; name the
conflicting issue or ADR in the review. Behavior the plan keeps in core, such as
pane fallback while a plugin can be missing or disabled (#5289), is not blocking
under this rule; after a tool's cutover lands, its pane read belongs to the
plugin.

When the findings are few, none blocks under this rubric, and each fix is small,
the reviewer may push the fixes to the PR branch instead of waiting on the
contributor. Push a normal commit on top of the branch and say in the review
what was pushed. If the branch is behind `main` or conflicts, merge `main` into
it with a merge commit. Never rebase or force-push. Pushing needs the PR's
"Allow edits by maintainers" setting, which organisation-owned forks lack. For
those forks, and for contributors on the [exclusion
list](MAINTAINERS.md#reviewer-push-exclusions), leave the fixes to the
contributor and apply the rubric as usual.
