# Releases

Maintainer reference for how `agent-of-empires` ships: stable releases cut from a release PR, plus a daily nightly channel.

## Stable releases

`.github/workflows/release-plz.yml` runs [release-plz](https://release-plz.dev) on every push to `main`, daily, and on `workflow_dispatch`. It keeps one release PR open as a draft, branch `release-plz-*` and label `release`, that bumps `Cargo.toml` and `Cargo.lock` and prepends the new section to `CHANGELOG.md`. Each refresh force-pushes the PR and dismisses its approval, so mark it ready for review and approve it right before queueing. CI skips release PRs on `pull_request`; the merge queue runs the full suite on them. When it merges, release-plz pushes the `vX.Y.Z` tag on the PR's own squash commit with `RELEASE_TOKEN`, and the tag push starts `release.yml`. That workflow waits for `release` environment approval, requires `tests.yml` and `ci.yml` green on the tagged commit (waiting up to 90 minutes), and runs `Deny advisories` on the tagged tree.

`build-binaries.yml` smoke-runs each packaged binary (version, completion, loopback dashboard and `list --json`) before upload; its `dashboard` job checks the packaged Linux binary in Chromium. A failure prevents release creation. **Re-run failed jobs** repeats the browser check without rebuilding; see its `playwright-report` artifact. The required real-Docker smoke leg runs the unpacked `aoe-linux-amd64` artifact against a locally built sandbox from the release ref, not a Cargo-built replacement or a published image. The release is created, or an already published one re-drafted, only after the builds and smoke checks succeed. It starts as a draft with the version's `CHANGELOG.md` section. Before undrafting, `promote` requires exactly four tarballs and their valid checksums. ClawHub publishes afterwards.

The stable tag push also starts `docker.yml` independently. Neither publication waits for the other. The Docker workflow builds each multiarch base and dev candidate once and stages it in GHCR by digest, without adding public tags. For each candidate, it resolves the Linux amd64 child digest and smoke-tests every shipped agent by running that child by digest. Only after smoke passes does it attach the chosen public tags to the same multiarch index and verify that each tag resolves to the staged index digest. The dev build uses the matching base index digest, never `latest`.

If `Tag release` warns about commits after the PR's last refresh, add the missing user-facing changes to that version's changelog section in a follow-up PR and to the release notes.

In the merge queue, the `Release PR Up To Date` step of CI's `Quick checks` job fails the release PR if commits that need a changelog entry landed after its last refresh. The push that landed them refreshes the release PR (or dispatch `release-plz.yml`); re-approve it, then queue it again. It blocks only while `Quick checks` is a required status check in the `main` ruleset.

Until #5504 moves it to a GitHub App, `RELEASE_TOKEN` is a personal access token of @njbrake, so the release PR is authored by him and must be approved by another member of `@agent-of-empires/protected`, since it changes the workspace member `Cargo.toml` files. When it also records a new plugin API number (below), it needs an approval from `@agent-of-empires/web` too.

Configuration lives in `release-plz.toml`: only `agent-of-empires` is tagged, versions come from `v*` tags, and nothing is published to crates.io. The workspace crates share its version, so a change confined to a workspace member still bumps the release and appears in its changelog. The changelog groups commits by conventional-commit type; `pr-title-check.yml` keeps PR titles, which become squash-commit subjects, within those types.

A new workspace crate starts at the root's version and gets a `[[package]]` entry in the `aoe` version group, plus `changelog_include` on `agent-of-empires`. Until a `v*` tag contains it, also give it a `git_tag_name` that matches no tag, such as `"<crate>-v{{ version }}"`: every package otherwise looks itself up in the latest `v*` tag, and release-plz fails when it is absent there. Delete that override once the next release is tagged, or the crate's already released commits return to every changelog.

release-plz force-pushes the release PR on every update, so edits made on its branch are lost. To ship a different version, merge a normal PR that sets the same version in all workspace `Cargo.toml` files and in `Cargo.lock`. The version group takes the highest proposed version, so a root-only override loses to child commits. release-plz keeps a version that is already ahead of the last tag.

When a refresh finds that it differs, `release-plz.yml` commits `RELEASED_API_VERSION` in `aoe-plugin-api/src/lib.rs` to the release PR, set to `main`'s `API_VERSION` at that moment. This is what lets the next PR raise the [plugin API version](../../CONTRIBUTING.md#plugin-api-version). If a release ships another number, because the step failed or a raise landed after the last refresh, set it to the number in that release's tag in a normal PR.

## Featured plugin pins

`.github/workflows/featured-pins.yml` keeps `plugins/featured.toml` current on `main` with one PR per plugin, on branch `featured-pin/<plugin id>`. It runs on every push to `main`, every three hours, and on `workflow_dispatch`. `agent-of-empires-bot` opens the PRs with `BOT_PR_TOKEN`, as it does for the toolchain and Nix npm hash PRs; while that secret is unset, `RELEASE_TOKEN` is used instead. A plugin release moves no branch here, so the schedule is the trigger that notices one.

One PR per plugin keeps a held or unpinnable release from delaying the others: each branch carries only its plugin's pins, and each review is about that plugin's source trees. The run pins all plugins in one job, then opens or updates each branch and PR independently. It skips a plugin whose entry changed on `main` since the run started; the run for that change pins it.

The pins live on `main` rather than in the release PR because a nightly builds `main`: a pin carried only by the release PR reaches no binary until the next stable release, a week away at typical cadence, while a merged pin reaches the next nightly. The release PR that is open at the time picks the pins up on its next refresh.

`cargo run -p aoe-featured-pins` pins every release above each plugin's newest pinned version: it lists the plugin repository's published stable GitHub Releases, clones each missing tag, and hashes the tree with the same `tree_hash` an install verifies against. It needs an authenticated `gh` for the release list. A release this `aoe` cannot pin (a `release-binary` worker, or a manifest it cannot parse) is reported and skipped so it does not block the releases above it, and the PR still opens with the pins that landed; a transient failure such as a clone or hash error stops that plugin there, fails its publish job after the pins that landed are published, and is retried on the next run.

The hash records which tree an install must match; it is not itself the review. A pin PR's body and its `chore(plugins): pin featured plugin releases for <plugin id>` commit list `https://github.com/<plugin repo>/tree/<tag>` for every pin the run added. `.github/workflows/featured-pin-merge.yml` merges such a PR once its required checks pass on the head, when `.github/scripts/check-pin-pr.py` finds that it only adds published stable releases of an `agent-of-empires` plugin to that plugin's entry, that plugin's repository requires an approval on its default branch and holds each tagged commit there, with no branch of the tag's name, no page of those releases asks for [`web_images`](../plugin-api.md#web-images), `aoe-featured-pins` hashes each release's tag to the pinned value again, and `agent-of-empires-bot` or @njbrake, by user id, opened the PR and pushed the head. Nobody here reads the pinned tree before that merge; the review step is the approval the plugin repository asks for. The check is that a ruleset asks for it today, not that each change got one: an admin there can skip it, and it need not come from a person. A pin PR for a repository without that rule waits for a normal review here. So does one with a release whose page asks for `web_images`, because [ADR 0005](../adr/0005-plugin-pages-for-the-session-board.md) rests that access on a review, or whose manifest cannot be read. Any other change to the file, including a pin added by hand, is reviewed as before; the header of `plugins/featured.toml` states that contract.

To withdraw a pin, remove it from `plugins/featured.toml` on `main`; to reject a release before it is pinned, close its pin PR. The workflow does not propose either again, in that PR or a later one: a reviewed PR that adds it by hand brings it back, as does reopening the closed one while its branch is unchanged. It also leaves out a release whose tag is off the default branch, shares its name with a branch, or is one of two for its version. The releases around it still get pinned, and the `pin` job warns about each one left out.

The merge uses the RELEASE_TOKEN user's ruleset bypass, so GitHub's approval, merge queue and required-check gates do not apply to it. The merge job reads the draft state, the reviews and the required checks itself, seconds before it merges, and it runs when CI, Tests or the self-merge guard finishes, and hourly. A required check counts from its workflow's last attempt, including a job that a rerun kept, and only once no workflow still runs on the head, so a rerun holds the PR until it ends, and a cancelled one until it runs again. A check that the ruleset ties to an app other than GitHub Actions leaves the PR to a maintainer. To hold a PR and read each tree, diffed against that plugin's previously pinned release, mark it draft or request changes before then; closing it rejects every release it adds. A hold, a check rerun, or a change to the required checks or to that plugin's entry on `main` after that read does not stop the merge.

Run `cargo run -p aoe-featured-pins` locally to see what it would add, or `cargo run -p aoe-featured-pins -- --only <plugin id>` for one plugin. It does not leave out withdrawn or ineligible releases by itself; `python3 .github/scripts/check-pin-pr.py --ineligible <plugin id> --repo agent-of-empires/agent-of-empires` names them, and `--exclude <tag>` skips one.

## Rebuilding an existing tag

Dispatch the release workflow with the existing tag, subject to the same release-environment approval:

```bash
gh workflow run release.yml -f tag=v1.18.0
```

Dispatch skips `Deny advisories`: an old tag's `deny.toml` predates today's ignores and would fail it. For the same reason, dispatching the tag is how to release a new tag held by an advisory published after tagging; fix or ignore the advisory on `main` afterwards.

A manual `release.yml` run rebuilds binaries only; it does not publish sandbox images. It still requires green CI on the tagged commit and the real-Docker smoke with the packaged Linux binary. If a build or smoke check fails, the workflow neither creates a release nor re-drafts an existing one; fix the failure and rerun it. To rebuild images alone using the current workflow with an old source tag:

```bash
gh workflow run docker.yml --ref main -f ref=vX.Y.Z -f tag=X.Y.Z
```

Image-only dispatch skips the green-CI and advisory gates, not agent smoke or tag digest verification. A manual stable image rebuild publishes only `:<version>`, even for the newest version. On automatic stable image runs, only the newest stable version moves `:latest` and only the newest patch of a minor moves `:<major>.<minor>`. An explicit image-only `tag=latest` dispatch still publishes `:latest`.

Historical tags can skip `build-binaries.yml`'s older packaged-binary smoke script or browser check when their tree predates those helpers. The required real-Docker smoke uses the current workflow's harness and does not skip for old tags, so a tag too old to pass it cannot be rebuilt through `release.yml`; its published release stays as it was. The build reads `[toolchain].channel` from the requested tag's `rust-toolchain.toml`: numeric pins are preserved; historical `stable` tags use today's stable compiler. Such rebuilds do not reproduce the original compiler version.

Rebuilding an already published tag re-drafts that release (a step before `Create Release` runs `gh release edit --draft`) until `promote` succeeds. The rebuild keeps the tag's latest status: it stays `/releases/latest` only if it was already, and an older tag never takes it over. The CI-green gate also applies to rebuilds and runs from the workflow's own commit, so a tag whose `tests.yml` or `ci.yml` runs are older than GitHub's retention fails the gate. A red run needs a green rerun. A missing or cancelled one (for example a commit the merge queue landed mid-batch, which has only `merge_group` runs) is fixed with `gh workflow run tests.yml --ref vX.Y.Z` and `gh workflow run ci.yml --ref vX.Y.Z`. Then rerun the gate job in `release.yml`. Both test workflows have a `workflow_dispatch` trigger since the gate was added; a tag created before that has none on its ref, so it cannot be re-dispatched and needs its `tests.yml` and `ci.yml` runs to exist already.

## macOS builds on the self-hosted Mac

`release.yml` builds both macOS binaries on the self-hosted `aoe-mini` runner; nightlies use GitHub's `macos-latest`. The runner takes one job at a time, so the two builds run one after the other and wait behind any test job of `main` or the merge queue, and at most one of a pull request.

Same-repo PR code runs on that Mac as the same user. A release build therefore starts with an empty workspace, a new home directory (so its own rustup, Cargo and npm data) and a fresh Node download. The workspace and the home directory are removed at the end; Node stays in the runner's tool cache. The build stops if a folder above the workspace holds a `.cargo/config.toml`, which cargo would read. It still shares the user account, the runner program and its settings, and Homebrew (`tmux`, `python3`, and `bash` if installed there). PR code that changed those, or left a process running, could change a release binary; that risk is accepted.

If the Mac is offline or stuck, a job waits up to 24 hours for it. Pull request test jobs start that wait one after the other, so the last of them can hang for days. To build on GitHub instead:

1. Confirm that `Deny advisories` passed in the tag's run. The new run skips it, so if it failed, handle the advisory first.
2. Set the repository variable `AOE_MINI_DISABLED` to `true`. This also moves the macOS tests.
3. Cancel the run. A new run for the same tag waits until the old one ends.
4. [Dispatch the tag again](#rebuilding-an-existing-tag). GitHub does not document whether a rerun reads a changed variable, so use a new run.

## Bad release

A release is published only after its binaries start and its checksums match, but a bad one can still ship. To pull it back:

1. Hide it: `gh release edit vX.Y.Z --draft` returns it to a draft, or `--prerelease` keeps it visible but off the stable channel.
2. Fix on `main` and let release-plz open the next release PR; publish the fixed tag the usual way. Do not move or reuse the bad tag.
3. Tell users which version to avoid and why, in the fixed release's notes and wherever the bad one was announced.

A failed `promote` job leaves the release as a draft on purpose. Rerun the release workflow for the tag (`gh workflow run release.yml -f tag=vX.Y.Z`), or delete the draft and rerun. Never undraft it by hand: that bypasses the verified-asset gate.

## Versioning

Semver, from conventional commits since the last `v*` tag: `feat` is minor, anything else is patch, and any `!` (`feat!:`, `fix!:`) or a `BREAKING CHANGE:` footer is major. Mark a commit `!` only when it warrants a major release. Bump minor for user-visible features without a `feat` prefix, new CLI subcommands, or new config sections. Bump major for breaking config changes, removed CLI subcommands, or on-disk breakage needing maintainer attention beyond a migration. Override the computed bump as described in [Stable releases](#stable-releases). When uncertain, take the bigger bump.

## Nightly channel

`.github/workflows/nightly.yml` runs daily and on `workflow_dispatch`. Its independent `docker-smoke.yml` leg runs even when publishing is disabled, `main` has not moved, or today's tag exists. It builds and loads the exact-ref Linux amd64 sandbox image, runs `cargo test --test e2e sandbox:: -- --include-ignored` and the named real-runtime inspect/cgroup cases. `AOE_REQUIRE_DOCKER_TESTS=1`, `AOE_REQUIRE_CONTAINER_RUNTIME_TESTS=1` and `AOE_REQUIRE_TOOLS=1` make missing prerequisites fatal; Podman does not satisfy this leg. `AOE_SANDBOX_TEST_IMAGE` selects the exact local image. Stable releases reuse this leg with `AOE_TEST_BINARY` pointing to the unpacked packaged Linux binary.

Publishing skips when `main` has not moved. Both publish jobs require the same prepared commit with green `tests.yml` and `ci.yml`, release-profile tests and Docker smoke. The binary path builds version `X.Y.(Z+1)-nightly.YYYYMMDD`, publishes a prerelease tagged `nightly-YYYYMMDD`, and retains the newest `NIGHTLY_KEEP` nightlies and tags. The image path publishes the `:nightly` sandbox images without waiting for the binary build or consuming its artifacts. Scheduled runs execute `Deny advisories`; a manually started Nightly passes `workflow_dispatch` to `docker.yml`, so that job is skipped. Both use the same digest-based smoke and promotion as stable images. Image-only dispatch (`gh workflow run docker.yml --ref main -f tag=nightly`) skips CI/advisories but still requires agent smoke and tag digest verification. Nightlies need no `release` environment approval and never publish to ClawHub. If the commit's CI is missing or cancelled and `main` has moved, the next nightly on the new tip is the recovery.

The `arm64-tests` and `tmux-versions` jobs in the same file only run tests: linux arm64 lib, bins and seccomp staging tests, and the tmux module plus a live-input e2e subset on tmux 3.3a, 3.4 and 3.8. They ignore `NIGHTLY_ENABLED` and the skip check, publish nothing, and 3.3a (below the supported floor) is report-only.

A nightly's release body carries the same grouped changelog bullets a stable release gets, which is what the in-app What's New dialog shows when a nightly update is applied. `.github/scripts/nightly-notes.py` renders them from the `[changelog]` rules in `release-plz.toml` (which commits are listed and in which group) between the previous `nightly-*` tag and the built commit, or the last stable tag for the first nightly. Its bullet shape copies that section's `body` template, so a template change is a change to both. Author handles are omitted, since they would need one API call per commit.

The tag stays outside `v*` so `release.yml` and release-plz ignore it, and the version sorts above the stable release it builds on. The update check follows the running binary's channel: stable builds only see stable releases and nightly builds only see nightlies. A nightly release's version is read from its name, `Agent of Empires vX.Y.Z-nightly.YYYYMMDD`, because its tag only carries the date.

Once a migration is merged to `main`, its number and behavior are frozen: nightly users have already run it.

### Enabling nightlies

The publish jobs do nothing until the `NIGHTLY_ENABLED` repository variable is `true`. Stable clients up to v1.22.2 read the newest entry of the full release list, cannot parse a `nightly-*` tag as a version, and then report no update, so publishing a nightly hides every later stable release from them. Before turning nightlies on:

1. Ship a stable release with the channel-aware update check, and wait until most users have updated to it.
2. Exclude `refs/tags/nightly-*` from the `Tags` ruleset, whose deletion rule otherwise makes the prune step fail.
3. Give the homebrew-core `aoe` formula a `livecheck` regex such as `/^v?(\d+(?:\.\d+)+)$/i`, so `nightly-*` tags are not read as versions.

Then:

```bash
gh variable set NIGHTLY_ENABLED --body true -R agent-of-empires/agent-of-empires
```

The first nightly appears after the next scheduled run, or `gh workflow run nightly.yml -R agent-of-empires/agent-of-empires`. Once it is published, delete the "not published yet" note under Nightly Channel in `docs/installation.md`.

## Skill hubs

`aoe` ships a coding-agent management skill to two hubs from `contrib/`, and `cargo xtask check-skill` (run in CI) validates that both reference real CLI commands and follow each hub's frontmatter rules.

- **ClawHub** (`contrib/openclaw-skill/`) is published automatically by `release.yml` on every release. Its frontmatter must carry no top-level `version:`; ClawHub's `_meta.json` and the `--version` flag are the source of truth.
- **Hermes** (`contrib/hermes-skill/`) is PR-based and published by hand, so the in-repo copy is the source of truth and the hub copy drifts until you re-publish. Its frontmatter must carry a `version:`. Bump it, then run `hermes skills publish contrib/hermes-skill --to github --repo NousResearch/hermes-agent` (needs the `hermes` CLI and a GitHub token with fork permissions). Cadence is on change, not every release.
