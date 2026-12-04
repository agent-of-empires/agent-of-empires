# Maintainers

| Area | Team | Owner | Reviewers |
| --- | --- | --- | --- |
| Web dashboard, plugin pages, plugin API | `web` | @Seluj78 | @cwrau |
| ACP, structured view, composer, attachments | `acp` | @cwrau | @Seluj78 |
| Daemon, session lifecycle, worktrees, process, containers, build | `runtime` | @jerome-benoit | @njbrake |
| Hooks, agent integrations, OMP, tmux | `integrations` | @athal7 | @jerome-benoit |
| Security, stored data, supply chain, governance | `protected` | @njbrake | @Seluj78, @jerome-benoit |
| Releases | `release` | @njbrake | @Seluj78, @jerome-benoit |

[CODEOWNERS](.github/CODEOWNERS) maps paths to these `@agent-of-empires`
teams; each auto-assigns one reviewer. Paths no area claims, such as
`CONTRIBUTING.md`, go to the `maintainers` team. Only @njbrake and @Seluj78 cut
[releases](docs/development/releases.md). @njbrake sets project direction.

Release paths also name a backup code owner for independent review when a
regular reviewer is the author. The release owner must approve this
delegation. It does not delegate publishing or release environment approval.

## Merging

A PR merges with green CI and valid code-owner approval for every changed
area from someone other than the author. The `main: review` ruleset also
requires approval of the latest reviewable push from someone other than its
pusher. The same approval can satisfy both requirements. The author or an
approver squash-merges the PR. No PR needs @njbrake by default.

@Seluj78 may self-merge a PR without approval by labeling it `self-merge`
once the `Self-merge guard` check passes: the title is `fix:`, `test:` or
`docs:` (optionally scoped, never with `!`), CodeRabbit has reviewed the head,
no review thread is open, no human has requested changes, and no changed path
belongs to the `protected` or `release` team, is the root `Cargo.toml`,
`Cargo.lock` or `flake.lock`, or configures CI, the guard or a review bot. For a
labeled PR the check lists what is missing. CodeRabbit posts no review when an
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

Resolving a thread fires no event, so after resolving the last one, run the
`Self-merge guard rerun` workflow by hand on `main` (other branches skip it):
it re-checks every open labeled PR. Editing the PR or submitting a review also
refreshes the check. A refresh re-runs the head's guard job; if the head has
none, or GitHub will no longer re-run it, edit the PR or push to start one.

The rulesets are versioned in [`.github/rulesets/`](.github/rulesets/).
Required checks live in `main-ci-and-queue.json` because @Seluj78 bypasses
`main-review.json`, so checks there would be bypassed too.

Protected paths require approval from the `protected` team. Release paths
require approval from the `release` team or the backup named in
[CODEOWNERS](.github/CODEOWNERS). Dependency manifests and lockfiles
(`web/`, `acp-worker/` and `website/` npm files, the root `Cargo.toml` and
`Cargo.lock`, and `flake.lock`) belong to `maintainers`, so any maintainer can
approve a Dependabot bump. Workspace member `Cargo.toml` files stay `protected`.

## Reviewing

- Keep one lead reviewer eligible to review the PR, starting with GitHub's
  assignment. Other maintainers stay off unless asked, and comment only to flag
  a P1.
- Assign yourself when you start, so others can see the PR is taken.
- If you cannot get to a PR, hand it off to an eligible team backup.
- The same reviewer sees a PR through to merge.
- A PR spanning areas gets one lead reviewer. Owners of the
  other areas it touches approve their paths only.
- Prefer having the author push fixes. If a reviewer made the latest
  reviewable push, obtain approval of that push from a reviewer who is neither
  the author nor the pusher. Keep the existing reviewer push exclusions.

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
