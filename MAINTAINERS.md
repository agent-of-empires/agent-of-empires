# Maintainers

| Area | Team | Owner | Reviewers |
| --- | --- | --- | --- |
| Web dashboard, plugin pages, plugin API | `web` | @Seluj78 | @cwrau |
| ACP, structured view, composer, attachments | `acp` | @cwrau | @Seluj78 |
| Daemon, session lifecycle, worktrees, process, containers, build | `runtime` | @jerome-benoit | @njbrake |
| Hooks, agent integrations, OMP, tmux | `integrations` | @athal7 | @jerome-benoit |
| Security, stored data, supply chain, governance | `protected` | @njbrake | @Seluj78, @jerome-benoit |
| Releases | `release` | @njbrake | @Seluj78 |

[CODEOWNERS](.github/CODEOWNERS) maps paths to these `@agent-of-empires`
teams; each auto-assigns one reviewer. Paths no area claims, such as
`CONTRIBUTING.md`, go to the `maintainers` team. Only @njbrake and @Seluj78 cut
[releases](docs/development/releases.md). @njbrake sets project direction.

## Merging

A PR merges with green CI and a code-owner approval: one approval, from someone
other than its author, from each team [CODEOWNERS](.github/CODEOWNERS) assigns
to a path the PR changes. The `main: review` ruleset enforces this by requiring
code-owner review. The author or the approver squash-merges it. No PR needs
@njbrake by default.

A pin PR from the `Featured pins` workflow needs no approval when the plugin's
repository requires one on its default branch: it merges itself once its
required checks pass and each pinned tag hashes to its pin again. That approval
is the review step, though an admin there can skip it; without that rule, or when
a release's page asks for `web_images` or its manifest cannot be read, the pin PR
gets a normal review here. To hold one that would merge itself, mark it draft
or request changes before its checks finish, or close it to reject its releases;
[releases](docs/development/releases.md#featured-plugin-pins) says what the
merge checks and when.

@Seluj78 may self-merge a PR without approval by labeling it `self-merge`
once the `Self-merge guard` check passes: the title is `fix:`, `test:` or
`docs:` (optionally scoped, never with `!`), CodeRabbit has reviewed the head,
no review thread is open, no human has requested changes, and no changed path
belongs to the `protected` or `release` team, is the root `Cargo.toml`,
`aoe-core/Cargo.toml`, `Cargo.lock` or `flake.lock`, or configures CI, the guard
or a review bot. For a labeled PR the check lists what is missing. CodeRabbit posts no review when an
incremental review finds nothing, so its own summary comment naming the head
counts as its review; past its follow-up commit cap, comment
`@coderabbitai review`. Tessl is advisory: only its open threads block.

For every other PR the check passes and says nothing about review: the
code-owner rule above applies, whoever merges it. Two exceptions fail the check
at PR level until a code owner approves: a PR whose changed-file list is
truncated, and a PR that changes workflows or the guard. The merge queue runs
the workflow files of the merge-group commit, PR edits included, so only the
PR-level check, which runs the default branch's workflow, cannot be rewritten
by the PR it checks. An unlabeled PR that @Seluj78 enqueues passes at PR level,
and the merge queue rejects it without that approval.
When missing approval is the only blocker, the required check stays red
without failing the Actions run.

Resolving a thread fires no event, so after resolving the last one, run the
`Self-merge guard rerun` workflow by hand on `main` (other branches skip it):
it re-checks every open labeled PR. Editing the PR or submitting a review also
refreshes the check. A refresh re-runs the head's guard job; if the head has
none, or GitHub will no longer re-run it, edit the PR or push to start one.

The rulesets are versioned in [`.github/rulesets/`](.github/rulesets/).
Required checks live in `main-ci-and-queue.json` because @Seluj78 bypasses
`main-review.json`, so checks there would be bypassed too.

Protected and release paths are owned by the `protected` and `release` teams, so
changes there need those teams' approval. Dependency manifests and lockfiles
(`web/`, `acp-worker/` and `website/` npm files, the root `Cargo.toml` and
`Cargo.lock`, `aoe-core/Cargo.toml`, and `flake.lock`) belong to `maintainers`, so
any maintainer can approve a Dependabot bump. The `Cargo.toml` files of other
workspace members stay `protected`.

## Reviewing

- One reviewer per PR: the one GitHub assigned. Other maintainers stay off
  unless asked, and comment only to flag a P1.
- Assign yourself when you start, so others can see the PR is taken.
- If you cannot get to a PR, re-request another team member instead of
  letting it sit.
- The same reviewer sees a PR through to merge.
- A PR spanning areas gets one lead reviewer. Owners of the
  other areas it touches approve their paths only.

Review with the [rubric](CONTRIBUTING.md#review-rubric).

Before approving, check open issues and epics for architectural or design
direction relevant to the change; a PR that contradicts an agreed migration plan
(for example agent support moving to plugins, #5308 and #5289) is a blocking
finding even when locally correct.

## Reviewer push exclusions

Reviewers do not push fixes to PR branches from these contributors (see the
[rubric](CONTRIBUTING.md#review-rubric)):

- @jerome-benoit

To join, open a PR adding your handle, or ask a maintainer.
