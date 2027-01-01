#!/usr/bin/env python3
"""Decide whether a Featured pins PR may merge itself.

    python3 .github/scripts/check-pin-pr.py --pr <number> --sha <head> --repo <owner/repo> --recompute <aoe-featured-pins>
    python3 .github/scripts/check-pin-pr.py --pr <number> --sha <head> --repo <owner/repo> --author <user id>...
    python3 .github/scripts/check-pin-pr.py --ineligible <plugin id> --repo <owner/repo>
    python3 .github/scripts/check-pin-pr.py --barred <plugin id> --repo <owner/repo> --main <index> --index <index>
    python3 .github/scripts/check-pin-pr.py --self-test

Exit 0: it may merge. 2: not yet (checks still running, or a draft). 1: never
as it stands (any other change, a failed check, a change request). It reads the
PR through the API as data and runs nothing from it.

A PR qualifies when it comes from this repository's `featured-pin/<id>` branch,
was opened by an `--author` (a user whose token the Featured pins workflow uses),
changes only `plugins/featured.toml`, and there only adds versions to the
`<id>` entry, each a published stable release of that entry's
`gh:agent-of-empires/...` source. That repository must require an approval on
its default branch, and `ineligible` must have nothing against the release.
Every other byte of the file must stay as it was.
The `<id>` entry must also be unchanged on main since the branch was cut, so the
squash merge writes the checked entry, while other plugins' pins merged since
do not hold the PR. `--recompute` also hashes each added release's tag with
aoe-featured-pins, from main's index, and needs every hash to match. No page of
those same trees may ask for `web_images`, which rests on a review here (ADR
0005). It runs in a job without the merge token. Both jobs need main's full history
checked out, for the pins main once withdrew.
`--author` also needs the branch's newest
push to be the head, pushed by one of them, so a commit anyone else pushed never
merges itself.

`--ineligible` prints the tags of the unpinned releases the merge would refuse,
so the publisher leaves them out and they do not hold back the releases around
them. `--barred` prints the releases `--index` adds to `--main` that a closed pin
PR held or main withdrew, for the publisher to ask again right before it pushes
or opens a PR: that may have happened since.
"""
import argparse
import hashlib
import itertools
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
import urllib.parse
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
from unittest.mock import patch

INDEX = "plugins/featured.toml"
MANIFEST = "aoe-plugin.toml"
BRANCH = "featured-pin/"
SOURCE = "gh:agent-of-empires/"
# SemVer without a prerelease; build metadata stays in the key, as aoe-featured-pins writes it.
VERSION = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$")
HASH = re.compile(r"^sha256:[0-9a-f]{64}$")
PASSING = {"success", "skipped", "neutral"}
# The GitHub App that reports the jobs of workflows.
ACTIONS_APP = 15368


def versions_line(lines, plugin):
    """The index of the `versions =` line in the `[plugins."<plugin>"]` table, or None."""
    header = f'[plugins."{plugin}"]'
    inside = False
    for i, line in enumerate(lines):
        if line.startswith("["):
            inside = line.strip() == header
        elif inside and line.startswith("versions ="):
            return i
    return None


def table(text, plugin):
    """The lines of the `[plugins."<plugin>"]` table, without the comments and blank lines that end it."""
    header = f'[plugins."{plugin}"]'
    lines, inside = [], False
    for line in text.splitlines():
        if line.startswith("["):
            inside = line.strip() == header
        if inside:
            lines.append(line)
    while lines and (not lines[-1].strip() or lines[-1].startswith("#")):
        lines.pop()
    return lines


def carries(branch, local, plugin):
    """Whether the pin branch's index already holds `local`'s `<plugin>` entry, so publishing it needs no push.

    The whole entry counts, as it does for the merge: an entry edited on main
    since the branch was cut refreshes the branch, or it could never merge.
    """
    return bool(table(branch, plugin)) and table(branch, plugin) == table(local, plugin)


def lost_pins(branch, base, local, branch_later, snapshot_later):
    """The versions the pin branch gained on its base that publishing `local` would drop or revert.

    `branch_later`: the branch's releases were read after this run's.
    `snapshot_later`: this run read every release, starting after the branch's
    read ended, so a pin it lacks is no longer eligible rather than not yet seen.
    """
    return sorted(v for v in branch.keys() - base.keys()
                  if (v not in local and not snapshot_later)
                  or (v in local and branch_later and branch[v] != local[v]))


def index_changes(base, head, plugin):
    """(added versions, problems) between two texts of the index for a pin PR of `plugin`."""
    try:
        old, new = tomllib.loads(base), tomllib.loads(head)
    except tomllib.TOMLDecodeError as e:
        return [], [f"{INDEX} does not parse: {e}"]
    entry = old.get("plugins", {}).get(plugin)
    if not isinstance(entry, dict):
        return [], [f"{plugin} has no entry on the base"]
    if not str(entry.get("source", "")).startswith(SOURCE):
        return [], [f"{plugin} is not an {SOURCE} plugin"]
    a, b = base.splitlines(), head.splitlines()
    i, j = versions_line(a, plugin), versions_line(b, plugin)
    if i is None or j is None or a[:i] + a[i + 1:] != b[:j] + b[j + 1:]:
        return [], [f"{INDEX} changes more than the versions of {plugin}"]
    was, now = entry.get("versions", {}), new["plugins"][plugin].get("versions", {})
    problems = [f"{v} changed or was removed" for v in was if now.get(v) != was[v]]
    added = sorted(set(now) - set(was))
    problems += [f"{v} is not a stable version" for v in added if not VERSION.match(v)]
    problems += [f"{v} has no sha256 tree hash" for v in added if not HASH.match(str(now[v]))]
    if not added and not problems:
        problems.append("no version is added")
    return ([] if problems else added), problems


def check_states(required, jobs):
    """'ok', 'wait' or the first failure of the `required` checks, each of them a job of this repository's workflows."""
    if not required:
        return "main requires no checks, so nothing was evaluated"
    if jobs is None:
        return "wait"
    for check in required:
        name, app = check["context"], check.get("integration_id")
        if app not in (None, ACTIONS_APP):
            return f"{name} must come from app {app}, and only GitHub Actions jobs are read"
        results = [j["conclusion"] for j in jobs if j["name"] == name]
        if not results:
            return "wait"
        for result in results:
            if result not in PASSING:
                return f"{name} is {result}"
    return "ok"


def last_push(activity, sha, authors):
    """None when the branch's newest activity pushed `sha` as one of the user ids `authors`, else why not."""
    if not activity:
        return "the branch has no recorded push"
    latest = activity[0]
    who = latest.get("actor") or {}
    if latest.get("after") != sha:
        return f"the branch's newest push is not {sha}"
    if who.get("id") not in authors:
        return f"{who.get('login')} pushed {sha}, not the Featured pins workflow"
    if latest.get("activity_type") not in ("push", "force_push", "branch_creation"):
        return f"{sha} came from a {latest.get('activity_type')}"
    return None


def mismatched(added, head, recomputed):
    """The added versions whose hash on the branch is not the one their tag hashes to."""
    return [v for v in added if recomputed.get(v) != head[v]]


def recompute(tool, base_text, plugin, exclude, source, tags):
    """(the plugin's versions after aoe-featured-pins pins its releases, bar the tags in `exclude`, onto main's index,
    {tag: why its pin needs a review here}).

    Both come from one copy of `tags`, so a tag that moves meanwhile cannot show a manifest other than the hashed one.
    """
    with tempfile.TemporaryDirectory() as d:
        index, copy, url = Path(d) / "featured.toml", Path(d) / "copy", f"https://github.com/{source}.git"
        subprocess.run(["git", "init", "-q", "--bare", copy], check=True)
        subprocess.run(["git", "-C", copy, "fetch", "-q", "--depth=1", url, *(f"refs/tags/{t}:refs/tags/{t}" for t in tags)], check=True)
        held = {tag: why for tag in tags if (why := needs_review(copy, tag))}
        # The tool's clone of `url` reads the copy too.
        env = {**os.environ, "GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": f"url.file://{copy}.insteadOf", "GIT_CONFIG_VALUE_0": url}
        index.write_text(base_text)
        # A release it fails to hash is left out, so its pin does not match.
        skip = [arg for tag in exclude for arg in ("--exclude", tag)]
        subprocess.run([tool, "--index", str(index), "--only", plugin, *skip], check=False, env=env)
        return tomllib.loads(index.read_text())["plugins"][plugin].get("versions", {}), held


def api(path, paginate=True):
    args = ["gh", "api", *(["--paginate", "--slurp"] if paginate else []), path]
    out = json.loads(subprocess.run(args, check=True, capture_output=True, text=True).stdout)
    pages = out if paginate else [out]
    return [x for p in pages for x in (p if isinstance(p, list) else [p])]


def raw(repo, sha):
    return subprocess.run(["gh", "api", "-H", "Accept: application/vnd.github.raw", f"repos/{repo}/contents/{INDEX}?ref={sha}"],
                          check=True, capture_output=True, text=True).stdout


def last_jobs(repo, sha):
    """The jobs of each workflow's last attempt on `sha`, or None while a run is unfinished.

    Not the check runs: a job gets one only when it starts, so a rerun shows the old result until then. A job that a
    rerun kept is listed under the new attempt too. A cancelled run says nothing, since its waiting jobs end as skipped.
    """
    runs = [r for page in api(f"repos/{repo}/actions/runs?head_sha={sha}&per_page=100") for r in page["workflow_runs"]]
    if any(r["status"] != "completed" for r in runs):
        return None
    # Two events can start two runs in one second, of which one cancels the other.
    age = lambda r: (r["run_started_at"], r["conclusion"] != "cancelled", r["id"])
    last = {r["workflow_id"]: r for r in sorted(runs, key=age)}.values()
    return [j for r in last if r["conclusion"] != "cancelled"
            for page in api(f"repos/{repo}/actions/runs/{r['id']}/jobs?filter=latest&per_page=100")
            for j in page["jobs"] if j["run_attempt"] == r["run_attempt"]]


def pinned_on_main(plugin, revision):
    """Every version of `plugin` that main's index has ever pinned up to `revision`, which main may have reached since
    the checkout."""
    git = lambda *args: subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout
    if git("rev-parse", "--is-shallow-repository").strip() != "false":
        raise SystemExit("the checkout is shallow, so a withdrawn pin would go unseen")
    git("fetch", "-q", "origin", revision)
    versions = set()
    for commit in git("log", "--format=%H", "--diff-filter=AM", "FETCH_HEAD", "--", INDEX).split():
        try:
            entry = tomllib.loads(git("show", f"{commit}:{INDEX}")).get("plugins", {}).get(plugin, {})
        except tomllib.TOMLDecodeError:
            continue
        versions |= set(entry.get("versions", {}))
    return versions


def barred(repo, plugin, revision):
    """{version: why} for the versions of `plugin` that only a maintainer may pin again: a pin PR closed unmerged held
    them, or main pinned them by `revision`, which bars those it no longer has."""
    owner = repo.split("/")[0]
    why = {}
    for pr in api(f"repos/{repo}/pulls?state=closed&base=main&head={owner}:{urllib.parse.quote(BRANCH + plugin)}&per_page=100"):
        if pr["merged_at"] is None and (pr["head"]["repo"] or {}).get("full_name") == repo:
            entry = tomllib.loads(raw(repo, pr["head"]["sha"]))["plugins"].get(plugin, {})
            why |= dict.fromkeys(entry.get("versions", {}), f"was in #{pr['number']}, which was closed")
    return why | dict.fromkeys(pinned_on_main(plugin, revision), "was pinned before and removed from main")


def barred_pins(repo, plugin, main_text, local_text):
    """{version: why} for the barred versions that `local_text` adds to main's entry."""
    pins = lambda text: tomllib.loads(text)["plugins"][plugin].get("versions", {}).keys()
    new, why = pins(local_text) - pins(main_text), barred(repo, plugin, "main")
    return {v: why[v] for v in sorted(new & why.keys())}


def stable_tags(source):
    """The tags of a plugin repository's published stable releases."""
    return [r["tag_name"] for r in api(f"repos/{source}/releases")
            if not r["draft"] and not r["prerelease"] and VERSION.match(r["tag_name"].removeprefix("v"))]


def on_branch(source, ref, branch):
    """Whether `branch` of `source` holds the commit of `ref`."""
    try:
        return api(f"repos/{source}/compare/{ref}...{branch}", paginate=False)[0]["behind_by"] == 0
    except subprocess.CalledProcessError as e:
        # GitHub answers 404 for two histories that never meet, as it does for a ref that is missing.
        if "No common ancestor between" in e.stderr:
            return False
        raise


def ineligible(source, branch, tags, barred):
    """{tag: why} for the release tags of `source` that only a maintainer may pin, `barred` versions among them."""
    why = {}
    named = [t.removeprefix("v") for t in tags]
    for tag in tags:
        ref = urllib.parse.quote(tag, safe="")
        if tag.removeprefix("v") in barred:
            why[tag] = barred[tag.removeprefix("v")]
        elif named.count(tag.removeprefix("v")) > 1:
            why[tag] = "is one of two tags for its version"
        # A same-named branch wins over the tag, in the compare below and in the clone that is hashed.
        elif any(r["ref"] == f"refs/heads/{tag}" for r in api(f"repos/{source}/git/matching-refs/heads/{ref}")):
            why[tag] = "shares its name with a branch"
        # The approval rule covers the default branch, so a tag elsewhere never came under it.
        elif not on_branch(source, ref, branch):
            why[tag] = f"is not on {branch}"
    return why


def default_branch(source):
    return api(f"repos/{source}", paginate=False)[0]["default_branch"]


def requires_approval(source, branch):
    """Whether a ruleset of `source` asks for an approving review on `branch`."""
    return any(r["type"] == "pull_request" and r["parameters"]["required_approving_review_count"] > 0
               for r in api(f"repos/{source}/rules/branches/{branch}"))


def needs_review(repo, tag):
    """Why the pin of this release in the local git `repo` has to be reviewed here, or None.

    Reads a checkout made like aoe-featured-pins': `.gitattributes` can make it differ from the committed file.
    """
    try:
        with tempfile.TemporaryDirectory() as d:
            subprocess.run(["git", "-c", "core.autocrlf=false", "clone", "-q", "--depth=1", "--branch", tag, "--", f"file://{repo}", d],
                           check=True, capture_output=True)
            manifest = tomllib.loads(Path(d, MANIFEST).read_text(encoding="utf-8"))
        return "asks for web_images" if any(ui.get("web_images") for ui in manifest.get("ui", [])) else None
    except (subprocess.CalledProcessError, OSError, ValueError, TypeError, AttributeError):
        return f"has no readable {MANIFEST}"


def order(version):
    """Sorts versions as the semver crate does, build metadata included: 1.0.0 < +1 < +01 < +2 < +2.1 < +10 < +a."""
    core, _, build = version.partition("+")
    core, prerelease, _ = core.partition("-")
    numbers = tuple(map(int, core.split(".")))
    part = lambda p: (0, int(p or 0), len(p)) if not p or p.isdigit() else (1, p)
    # A prerelease comes before each build of its version, and only a pin can be one.
    return numbers if prerelease else (*numbers, *map(part, build.split(".")))


def unpinned(versions, tags):
    """The release tags above the newest pinned version, which are the ones aoe-featured-pins would add."""
    newest = max((order(v) for v in versions if VERSION.match(re.sub(r"^([^+-]*)-[^+]*", r"\1", v))), default=())
    return [t for t in tags if order(t.removeprefix("v")) > newest]


def list_ineligible(repo, plugin):
    """Prints the tags to leave out of `plugin`'s pin PR, with the reasons on stderr."""
    entry = tomllib.loads(Path(INDEX).read_text())["plugins"][plugin]
    # No other source merges itself, so a maintainer reads all of its pins.
    if not entry["source"].startswith(SOURCE):
        return
    source = entry["source"][len("gh:"):].split("@")[0]
    tags = unpinned([*entry.get("versions", {}), *entry.get("revoked", [])], stable_tags(source))
    if tags:
        for tag, why in ineligible(source, default_branch(source), tags, barred(repo, plugin, "main")).items():
            print(f"::warning title=Featured pins::{plugin} {tag} {why}, so it is left out; pin it by hand if it should be featured.", file=sys.stderr)
            print(tag)


def decide(repo, number, sha, authors=None, tool=None):
    """(exit code, reason) for one PR at head `sha`."""
    pr = api(f"repos/{repo}/pulls/{number}")[0]
    plugin = pr["head"]["ref"][len(BRANCH):]
    if (pr["state"] != "open" or pr["base"]["ref"] != "main" or pr["head"]["repo"]["full_name"] != repo
            or not pr["head"]["ref"].startswith(BRANCH) or (authors and pr["user"]["id"] not in authors)):
        return 1, "not a Featured pins PR"
    if pr["draft"]:
        return 2, "a draft: it waits until it is ready"
    if pr["head"]["sha"] != sha:
        return 2, f"the head moved past {sha}"
    files = api(f"repos/{repo}/pulls/{number}/files")
    if [f["filename"] for f in files] != [INDEX]:
        return 1, f"changes files other than {INDEX}"
    compare = api(f"repos/{repo}/compare/main...{sha}")[0]
    base_text = raw(repo, compare["merge_base_commit"]["sha"])
    main_text = raw(repo, compare["base_commit"]["sha"])
    added, problems = index_changes(base_text, raw(repo, sha), plugin)
    if problems:
        return 1, "; ".join(problems)
    # The squash applies the branch's change to main, so it must land on the entry it was cut from.
    if table(main_text, plugin) != table(base_text, plugin):
        return 1, f"{plugin} changed on main since the branch was cut"
    source = tomllib.loads(main_text)["plugins"][plugin]["source"][len("gh:"):].split("@")[0]
    published = stable_tags(source)
    tags = [t for t in published if t.removeprefix("v") in added]
    missing = [v for v in added if v not in {t.removeprefix("v") for t in tags}]
    if missing:
        return 1, f"{', '.join(missing)} is not a published release of {source}"
    branch = default_branch(source)
    if not requires_approval(source, branch):
        return 1, f"{source} does not require an approval on {branch}, so its pins need a review here"
    refused = ineligible(source, branch, tags, barred(repo, plugin, compare["base_commit"]["sha"]))
    if refused:
        return 1, "; ".join(f"{tag} {why}" for tag, why in refused.items())
    reviews = {}
    for r in api(f"repos/{repo}/pulls/{number}/reviews"):
        if r["state"] in ("APPROVED", "CHANGES_REQUESTED", "DISMISSED"):
            reviews[r["user"]["login"]] = r["state"]
    if "CHANGES_REQUESTED" in reviews.values():
        return 1, "a reviewer requested changes"
    rules = api(f"repos/{repo}/rules/branches/main")
    required = [c for r in rules if r["type"] == "required_status_checks"
                for c in r["parameters"]["required_status_checks"]]
    state = check_states(required, last_jobs(repo, sha))
    if state == "wait":
        return 2, "required checks are still running"
    if state != "ok":
        return 1, state
    if authors:
        why = last_push(api(f"repos/{repo}/activity?ref=refs/heads/{pr['head']['ref']}&per_page=1", paginate=False), sha, authors)
        if why:
            return 1, why
    if tool:
        head = tomllib.loads(raw(repo, sha))["plugins"][plugin]["versions"]
        # The releases the publisher left out stay out here too: one that fails to hash stops the ones above it.
        pinned = tomllib.loads(main_text)["plugins"][plugin].get("versions", {})
        others = [t for t in unpinned(pinned, published) if t not in tags]
        hashes, held = recompute(tool, main_text, plugin, others, source, tags)
        wrong = mismatched(added, head, hashes)
        if wrong:
            return 1, f"{', '.join(wrong)} does not hash to the pinned tree"
        if held:
            return 1, f"{'; '.join(f'{tag} {why}' for tag, why in held.items())}, so this PR needs a review here"
    return 0, f"pins {', '.join(added)} of {plugin}"


def publish_step():
    """The script of the publisher's step that pushes the pin branch and opens its PR."""
    lines = (Path(__file__).parents[1] / "workflows/featured-pins.yml").read_text().splitlines()
    start = lines.index("        run: |", lines.index("      - name: Open or update the pin pull request")) + 1
    body = itertools.takewhile(lambda line: not line.strip() or line.startswith(" " * 10), lines[start:])
    return "\n".join(line[10:] for line in body)


# Answers `gh` for `publish`. The pin PR counts as closed from the `closes`th read of the closed PRs on.
FAKE_GH = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
args, d = " ".join(sys.argv[1:]), Path(os.environ["FAKE"])
with open(d / "calls", "a") as f:
    f.write(args + "\\n")
if "pulls?state=closed" in args:
    reads = (d / "calls").read_text().count("pulls?state=closed")
    pr = {"number": 7, "merged_at": None, "head": {"sha": "c1", "repo": {"full_name": "o/r"}}}
    print(json.dumps([[pr] if reads >= int(os.environ["CLOSES"]) else []]))
elif "contents/" in args:
    print((d / "closed.toml").read_text(), end="")
elif args.startswith("pr list"):
    print(os.environ["OPEN"])
"""


def publish(main_text, local_text, closed_text, carried, closes, open_pr, withdrawn):
    """(whether it pushed, whether it opened a PR, exit code) of the publisher's step, against a local remote."""
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        work, pin, tools = d / "work", d / "pin", d / "tools"
        for path in (work / "plugins", work / ".github/scripts", pin, tools):
            path.mkdir(parents=True)
        (work / INDEX).write_text(main_text)
        (work / ".github/scripts/check-pin-pr.py").write_text(Path(__file__).read_text())
        for path, text in ((d / "main.toml", main_text), (d / "closed.toml", closed_text), (d / "calls", ""),
                           (pin / "acme.a.toml", local_text), (pin / "acme.a.md", "- tree\n"), (pin / "acme.a.time", "1\n"),
                           (tools / "gh", FAKE_GH)):
            path.write_text(text)
        (tools / "gh").chmod(0o755)
        env = {"PATH": f"{tools}:{os.environ['PATH']}", "HOME": str(d), "GIT_CONFIG_NOSYSTEM": "1", "RUNNER_TEMP": str(d),
               "GITHUB_REPOSITORY": "o/r", "TOKEN": "t", "BRANCH": "featured-pin/acme.a", "ID": "acme.a", "PIN": str(pin),
               "CARRIED": carried, "FAKE": str(d), "CLOSES": str(closes), "OPEN": open_pr}
        git = lambda *args: subprocess.run(["git", *args], cwd=work, env=env, check=True, capture_output=True, text=True).stdout
        git("init", "-q", "--bare", str(d / "remote"))
        git("init", "-q")
        git("add", ".")
        commit = lambda: git("-c", "user.name=t", "-c", "user.email=t", "commit", "-qam", "main")
        commit()
        git("remote", "add", "origin", str(d / "remote"))
        git("branch", "checkout")
        for text in (local_text, main_text) if withdrawn else ():
            (work / INDEX).write_text(text)
            commit()
        git("push", "-q", "origin", "HEAD:refs/heads/main")
        git("reset", "-q", "--hard", "checkout")
        step = subprocess.run(["bash", "-c", publish_step()], cwd=work, env=env, capture_output=True, text=True)
        return "featured-pin/" in git("ls-remote", "origin"), "pr create" in (d / "calls").read_text(), step.returncode


def own_git():
    """The environment in which git reads no setting of the machine, such as one that signs commits."""
    return {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1", "PATH": os.environ["PATH"],
            **{f"GIT_{who}_{what}": "t" for who in ("AUTHOR", "COMMITTER") for what in ("NAME", "EMAIL")}}


def check_release(manifest, moved_to, attributes):
    """What `recompute` says about v1.1.0 with this manifest, when the tag moves to a tree with `moved_to` before the
    tool hashes it: (the hash of the manifest the tool saw, why it is held). None stands for no manifest."""
    source = "agent-of-empires/plugin-a"
    with tempfile.TemporaryDirectory() as d:
        remote, tool = Path(d, "remote"), Path(d, "tool")
        git = lambda *args: subprocess.run(["git", "-C", d, *args], check=True, capture_output=True, text=True, env=own_git()).stdout.strip()
        git("init", "-q", str(remote))
        commits = []
        for text in (manifest, moved_to):
            (remote / MANIFEST).unlink(missing_ok=True)
            if text is not None:
                (remote / MANIFEST).write_text(text)
            git("-C", str(remote), "add", "-A")
            # After the manifest, which is then committed as written here.
            (remote / ".gitattributes").write_text(attributes)
            git("-C", str(remote), "add", ".gitattributes")
            attributes += "\n"
            git("-C", str(remote), "commit", "-qm", "release", "--allow-empty")
            commits.append(git("-C", str(remote), "rev-parse", "HEAD"))
        git("-C", str(remote), "tag", "v1.1.0", commits[0])
        # Hashes the manifest instead of the tree, from a clone by tag like aoe-featured-pins.
        tool.write_text(f"""#!/bin/sh
git -C '{remote}' tag -f v1.1.0 {commits[1]} > /dev/null
git clone -q --depth 1 --branch v1.1.0 -- https://github.com/{source}.git '{d}/tree' 2> /dev/null
touch '{d}/tree/{MANIFEST}'
printf '[plugins."acme.a"]\\nversions = {{"1.1.0" = "%s"}}\\n' "$(sha256sum < '{d}/tree/{MANIFEST}' | cut -c1-64)" > "$2"
""")
        tool.chmod(0o755)
        github = {"GIT_CONFIG_COUNT": "1", "GIT_CONFIG_KEY_0": f"url.file://{remote}.insteadOf",
                  "GIT_CONFIG_VALUE_0": f"https://github.com/{source}.git"}
        with patch.dict(os.environ, {**own_git(), **github}):
            versions, held = recompute(tool, "", "acme.a", [], source, ["v1.1.0"])
    return versions["1.1.0"], held.get("v1.1.0")


def self_test():
    base = ('# header\n[plugins."acme.a"]\nsource = "gh:agent-of-empires/plugin-a"\n'
            'versions = {"1.0.0" = "sha256:' + "a" * 64 + '"}\n\n[plugins."acme.b"]\nsource = "gh:x/b"\nversions = {}\n')
    pin = '"1.1.0" = "sha256:' + "b" * 64 + '"'
    added = base.replace('"}\n\n', '", ' + pin + '}\n\n', 1)
    cases = [
        ("adds one pin", added, "acme.a", ["1.1.0"], []),
        ("adds nothing", base, "acme.a", [], ["no version is added"]),
        ("changes a comment", added.replace("# header", "# other"), "acme.a", [], ["changes more"]),
        ("changes the source", added.replace("plugin-a", "plugin-x"), "acme.a", [], ["changes more"]),
        ("moves a pin", added.replace("a" * 64, "c" * 64), "acme.a", [], ["1.0.0 changed"]),
        ("adds a prerelease", added.replace("1.1.0", "1.1.0-rc.1"), "acme.a", [], ["not a stable"]),
        ("adds build metadata", added.replace("1.1.0", "1.1.0+build.1"), "acme.a", ["1.1.0+build.1"], []),
        ("adds a bad hash", added.replace("b" * 64, "z" * 64), "acme.a", [], ["no sha256"]),
        ("a plugin from elsewhere", base.replace("versions = {}", "versions = {" + pin + "}"), "acme.b", [], ["not an gh:"]),
        ("another plugin's line", added, "acme.b", [], ["not an gh:"]),
    ]
    bad = []
    for name, head, plugin, want_added, want in cases:
        got_added, got = index_changes(base, head, plugin)
        if got_added != want_added or len(got) != len(want) or not all(w in g for w, g in zip(want, got)):
            bad.append(f"{name}: {got_added} {got}")
    # One workflow run: its jobs are (name, result), or (name, result, attempt) for one GitHub lists from another attempt.
    def workflow(*jobs, id=1, workflow=1, status="completed", conclusion="success", attempt=1, started="01"):
        return {"id": id, "workflow_id": workflow, "status": status, "conclusion": conclusion, "run_attempt": attempt,
                "run_started_at": started, "jobs": [{"name": j[0], "conclusion": j[1], "run_attempt": (*j, attempt)[2]} for j in jobs]}

    clippy, both = ("Clippy", "success"), ["Clippy", "Vitest"]
    states = [
        ("all green", both, [workflow(clippy), workflow(("Vitest", "skipped"), id=2, workflow=2)], "ok"),
        ("one missing", both, [workflow(clippy)], "wait"),
        ("one failed", both, [workflow(clippy, ("Vitest", "failure"), conclusion="failure")], "Vitest is failure"),
        ("a job that is not required failed", ["Clippy"], [workflow(clippy, ("MSRV", "failure"), conclusion="failure")], "ok"),
        ("one of two jobs of a name failed", ["Clippy"], [workflow(clippy), workflow(("Clippy", "failure"), id=2, workflow=2)], "Clippy is failure"),
        ("a check that GitHub Actions must report", [{"context": "Clippy", "integration_id": 15368}], [workflow(clippy)], "ok"),
        ("a check that another app must report", [{"context": "Clippy", "integration_id": 1}], [workflow(clippy)], "Clippy must come from app 1"),
        ("no required checks", [], [workflow(clippy)], "main requires no checks"),
        ("no run", ["Clippy"], [], "wait"),
        ("a rerun that still runs", ["Clippy"], [workflow(clippy, status="in_progress", conclusion=None, attempt=2)], "wait"),
        ("a new run that waits", ["Clippy"], [workflow(id=2, status="queued", conclusion=None, started="02"), workflow(clippy)], "wait"),
        ("a rerun that kept a job", both, [workflow(clippy, ("Vitest", "success"), attempt=2)], "ok"),
        ("a job of an earlier attempt only", both, [workflow(("Vitest", "success"), (*clippy, 1), attempt=2)], "wait"),
        ("a new run after a failed one", ["Clippy"], [workflow(("Clippy", "failure"), conclusion="failure"), workflow(clippy, id=2, started="02")], "ok"),
        ("a failed rerun of an older run", ["Clippy"], [workflow(("Clippy", "failure"), attempt=2, started="03"), workflow(clippy, id=2, started="02")], "Clippy is failure"),
        ("a new run that failed to start", ["Clippy"], [workflow(clippy), workflow(id=2, conclusion="startup_failure", started="02")], "wait"),
        ("a cancelled run, which skips its waiting jobs", ["Clippy"], [workflow(("Clippy", "skipped"), conclusion="cancelled")], "wait"),
        ("an older run that was cancelled", ["Clippy"], [workflow(("Clippy", "skipped"), conclusion="cancelled"), workflow(clippy, id=2, started="02")], "ok"),
        ("one cancelled by another of the same second", ["Clippy"], [workflow(id=2, conclusion="cancelled"), workflow(clippy)], "ok"),
    ]
    listed = lambda runs: {"repos/o/r/actions/runs?head_sha=s1&per_page=100": {"workflow_runs": runs},
                           **{f"repos/o/r/actions/runs/{r['id']}/jobs?filter=latest&per_page=100": {"jobs": r["jobs"]} for r in runs}}
    for name, required, runs, want in states:
        with patch.dict(globals(), api=lambda path: [listed(runs)[path]]):
            got = check_states([{"context": c} if isinstance(c, str) else c for c in required], last_jobs("o/r", "s1"))
        if not got.startswith(want):
            bad.append(f"{name}: {got}")
    pushed = lambda kind="force_push", who=1, after="s1": [{"activity_type": kind, "actor": {"login": "bot", "id": who}, "after": after}]
    pushes = [
        ("the bot's push", pushed(), None),
        ("the older author's push", pushed(who=2), None),
        ("a push by another account that took the login", pushed(who=3), "bot pushed s1, not"),
        ("a newer push", pushed(after="s2"), "is not s1"),
        ("a merge from the page", pushed(kind="merge_queue_merge"), "came from a"),
        ("no activity", [], "no recorded push"),
    ]
    for name, activity, want in pushes:
        got = last_push(activity, "s1", [1, 2])
        if (got is None) != (want is None) or (want and want not in got):
            bad.append(f"{name}: {got}")
    good, swapped = "sha256:" + "b" * 64, "sha256:" + "d" * 64
    hashes = [
        ("the tag's hash", {"1.1.0": good}, {"1.1.0": good}, []),
        ("a swapped hash", {"1.1.0": swapped}, {"1.1.0": good}, ["1.1.0"]),
        ("a release that did not hash", {"1.1.0": good}, {}, ["1.1.0"]),
    ]
    bad += [f"{name}: {mismatched(['1.1.0'], head, again)}" for name, head, again, want in hashes
            if mismatched(["1.1.0"], head, again) != want]
    pr = {"state": "open", "draft": False, "user": {"login": "bot", "id": 3}, "base": {"ref": "main"},
          "head": {"ref": "featured-pin/acme.a", "sha": "s1", "repo": {"full_name": "o/r"}}}
    with patch.dict(globals(), api=lambda path: [pr]):
        opened = [decide("o/r", 1, "s2", authors=ids)[1] for ids in ([1, 2], [1, 3])]
    if opened != ["not a Featured pins PR", "the head moved past s2"]:
        bad.append(f"the PR's author: {opened}")
    checks = lambda app: [{"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "Clippy", "integration_id": app}]}}]
    # Each branch was cut from `base`; main is where it is now. `want` is the reason given.
    metadata = added.replace("1.1.0", "1.1.0+build.1")
    tag, changed = "v1.1.0", "acme.a changed on main since"
    prs = [
        ("main is where the branch started", base, added, tag, "pins 1.1.0"),
        ("a generated pin with build metadata", base, metadata, "v1.1.0+build.1", "pins 1.1.0+build.1"),
        ("build metadata the release lacks", base, metadata, tag, "is not a published release"),
        ("main pinned another plugin since the branch", base.replace("versions = {}", "versions = {" + pin + "}"), added, tag, "pins 1.1.0"),
        ("main changed the source since the branch", base.replace("plugin-a", "plugin-new"), added, tag, changed),
        ("main pinned this plugin since the branch", base.replace('"}\n\n', '", ' + pin.replace("1.1.0", "1.0.1") + '}\n\n', 1), added, tag, changed),
        ("a tag off the plugin's main", base, added, tag, "v1.1.0 is not on main"),
        ("a branch named like the tag", base, added, tag, "shares its name with a branch"),
        ("a pin that main withdrew", base, added, tag, "was pinned before and removed"),
        ("a pin PR with this release was closed", base, added, tag, "was in #7, which was closed"),
        ("two tags for one version", base, added, tag, "is one of two tags"),
        ("a plugin repository with no rules", base, added, tag, "does not require an approval"),
        ("a rule that asks for no approval", base, added, tag, "does not require an approval"),
        ("a page that asks for web_images", base, added, tag, "v1.1.0 asks for web_images"),
        ("a check that another app must report", base, added, tag, "must come from app 1"),
    ]
    review = lambda count: [{"type": "deletion"}, {"type": "pull_request", "parameters": {"required_approving_review_count": count}}]
    head_hash = "sha256:" + "b" * 64
    for name, main_text, head_text, tag, want in prs:
        a, ref = "repos/agent-of-empires/plugin-a", urllib.parse.quote(tag, safe="")
        responses = {
            "repos/o/r/pulls/1": pr, "repos/o/r/pulls/1/files": [{"filename": INDEX}],
            "repos/o/r/compare/main...s1": {"merge_base_commit": {"sha": "b1"}, "base_commit": {"sha": "m1"}},
            a: {"default_branch": "main"}, f"{a}/releases": [
                {"tag_name": t, "draft": False, "prerelease": False}
                for t in ([tag, "1.1.0"] if name == "two tags for one version" else [tag, "v1.2.0"])],
            f"{a}/rules/branches/main": {"a plugin repository with no rules": [], "a rule that asks for no approval": review(0)}.get(name, review(1)),
            # The endpoint matches by prefix, so a longer branch name is always there.
            f"{a}/git/matching-refs/heads/{ref}": [
                {"ref": f"refs/heads/{tag}-fix"}, *([{"ref": f"refs/heads/{tag}"}] if name == "a branch named like the tag" else [])],
            f"{a}/compare/{ref}...main": {"behind_by": 2 if name == "a tag off the plugin's main" else 0},
            "repos/o/r/pulls/1/reviews": [], "repos/o/r/rules/branches/main": checks(1 if name.startswith("a check that") else 15368),
            **listed([workflow(clippy)]),
        }
        # A merged one, a fork's and, in its own case, one closed unmerged, each with 1.1.0.
        closed = lambda number, merged, full_name: {
            "number": number, "merged_at": merged, "head": {"sha": "c1", "repo": {"full_name": full_name}}}
        responses["repos/o/r/pulls?state=closed&base=main&head=o:featured-pin/acme.a&per_page=100"] = [
            closed(5, "2026", "o/r"), closed(6, None, "fork/r"),
            *([closed(7, None, "o/r")] if name == "a pin PR with this release was closed" else [])]
        texts = {"b1": base, "m1": main_text, "s1": head_text, "c1": added}
        held = {tag: "asks for web_images"} if name == "a page that asks for web_images" else {}
        fakes = {
            "api": lambda path, paginate=True: (lambda v: v if isinstance(v, list) else [v])(responses[path]),
            "raw": lambda repo, ref: texts[ref],
            "recompute": lambda tool, text, plugin, exclude, source, tags: (
                {"1.1.0": head_hash} if exclude == ["v1.2.0"] and tags == [tag] else {}, held),
            "pinned_on_main": lambda plugin, main: {"1.1.0"} if (name, main) == ("a pin that main withdrew", "m1") else {"1.0.0"}}
        try:
            with patch.dict(globals(), fakes):
                code, why = decide("o/r", 1, "s1", tool="tool" if tag == "v1.1.0" else None)
        except KeyError as e:
            code, why = None, f"asked for {e}"
        if code != (0 if want.startswith("pins") else 1) or want not in why:
            bad.append(f"{name}: {code} {why}")
    with tempfile.TemporaryDirectory() as d:
        git = lambda *args: subprocess.run(["git", "-C", d, *args], check=True, capture_output=True, env=own_git())
        git("init", "-q", "-b", "main")
        Path(d, "plugins").mkdir()
        here = os.getcwd()
        try:
            for text in (base, added, base):
                Path(d, INDEX).write_text(text)
                git("add", INDEX)
                git("commit", "-qm", "index")
                if text == base and not Path(d, "job").exists():
                    git("clone", "-q", d, "job")
            main = git("rev-parse", "HEAD").stdout.decode().strip()
            os.chdir(Path(d, "job"))
            with patch.dict(os.environ, own_git()):
                past = [pinned_on_main("acme.a", main), pinned_on_main("acme.b", main)]
                fakes = {"api": lambda path, paginate=True: [], "stable_tags": lambda source: ["v1.1.0", "v1.0.0"], "default_branch": lambda source: "main"}
                with patch.dict(globals(), fakes), redirect_stderr(StringIO()), redirect_stdout(StringIO()) as left_out:
                    list_ineligible("o/r", "acme.a")
        finally:
            os.chdir(here)

    # v1.1.0 shares no commit with main, v1.2.0 is on it.
    def compared(error):
        def fake(path, paginate=True):
            if "/compare/v1.1.0..." in path:
                raise subprocess.CalledProcessError(1, "gh", stderr=f"gh: {error} (HTTP 404)")
            return [{"behind_by": 0}] if "/compare/" in path else []
        try:
            with patch.dict(globals(), api=fake):
                return ineligible("acme/a", "main", ["v1.1.0", "v1.2.0"], {})
        except subprocess.CalledProcessError:
            return "stopped"

    lists = [
        ("a tag with a history of its own", compared("No common ancestor between v1.1.0 and main."), {"v1.1.0": "is not on main"}),
        ("a tag that could not be looked up", compared("Not Found"), "stopped"),
        ("generation leaves it out", left_out.getvalue(), "v1.1.0\n"),
        ("a pin withdrawn since the checkout is in the history", past, [{"1.0.0", "1.1.0"}, set()]),
        ("only releases from the newest pin up", unpinned({"1.2.0": "", "1.10.0": ""}, ["v1.2.0", "v1.3.0", "1.10.1", "v1.10.0", "v1.10.0+b.1"]), ["1.10.1", "v1.10.0+b.1"]),
        ("nothing pinned yet", unpinned({}, ["v0.0.0"]), ["v0.0.0"]),
        ("no older build of the newest pin", unpinned({"1.2.0+2": ""}, ["v1.2.0", "v1.2.0+1", "v1.2.0+2", "v1.2.0+10", "v1.2.1"]), ["v1.2.0+10", "v1.2.1"]),
        ("nothing below a pinned prerelease", unpinned({"1.0.0": "", "2.0.0-rc.1": ""}, ["v1.1.0", "v2.0.0", "v2.0.0+a-b"]), ["v2.0.0", "v2.0.0+a-b"]),
        ("builds in the semver crate's order", sorted(["1.0.0+a", "1.0.0+10", "1.0.0+2.1", "1.0.0+2", "1.0.0+01", "1.0.0+1", "1.0.0+0", "1.0.0"], key=order),
         ["1.0.0", "1.0.0+0", "1.0.0+1", "1.0.0+01", "1.0.0+2", "1.0.0+2.1", "1.0.0+10", "1.0.0+a"]),
        # branch, base, local, branch_later, snapshot_later
        ("a newer branch pin is kept", lost_pins({"1": "a", "2": "b"}, {"1": "a"}, {"1": "a"}, True, False), ["2"]),
        ("overlapping reads keep it too", lost_pins({"1": "a", "2": "b"}, {"1": "a"}, {"1": "a"}, False, False), ["2"]),
        ("a later full read drops it", lost_pins({"1": "a", "2": "b"}, {"1": "a"}, {"1": "a", "3": "c"}, False, True), []),
        ("a moved tag, the branch read it later", lost_pins({"2": "b"}, {}, {"2": "c"}, True, False), ["2"]),
        ("a moved tag, this run read it later", lost_pins({"2": "b"}, {}, {"2": "c"}, False, True), []),
    ]
    bad += [f"{name}: {got}" for name, got, want in lists if got != want]
    # The branch was cut from `base` with `added`; `local` is a later run's pin set on main.
    edited = added.replace('source = "gh:agent-of-empires/plugin-a"\n', 'source = "gh:agent-of-empires/plugin-a"\nsuggestions = ["x"]\n')
    carry = [
        ("the same pin set", added, added, True),
        ("another plugin pinned on main", added, added.replace("versions = {}", "versions = {" + pin + "}"), True),
        ("the entry edited on main", added, edited, False),
        ("a tag that moved", added, added.replace("b" * 64, "d" * 64), False),
        ("no branch", "", added, False),
    ]
    bad += [f"{name}: {carries(branch, local, 'acme.a')}" for name, branch, local, want in carry
            if carries(branch, local, "acme.a") != want]
    # The generated pin set adds 1.1.0. The pin PR that holds it closes before the publisher's first or
    # second look at the closed PRs, or not before it is done. The last value: main pinned and withdrew it since.
    pushed_and_opened = [
        ("no pin PR was closed", added, "false", 9, "", False, (True, True, 0)),
        ("its pin PR closed since the pins were generated", added, "false", 1, "", False, (False, False, 0)),
        ("it closed, and the branch carries the pins", added, "true", 1, "", False, (False, False, 0)),
        ("it closed during the push", added, "false", 2, "", False, (True, False, 0)),
        ("it closed, and a later run opened the next one", added, "false", 1, "8", False, (False, False, 0)),
        ("main pinned and withdrew it since", added, "false", 9, "", True, (False, False, 0)),
        ("main did, and its pin PR is open", added, "false", 9, "8", True, (False, False, 0)),
        ("the closed one held only what main has", base, "false", 1, "", False, (True, True, 0)),
    ]
    for name, closed_text, carried, closes, open_pr, withdrawn, want in pushed_and_opened:
        got = publish(base, added, closed_text, carried, closes, open_pr, withdrawn)
        if got != want:
            bad.append(f"publish, {name}: pushed, opened, exit {got}")
    plain = '[[ui]]\nslot = "page"\nweb_images = false\n'
    asks, unreadable = plain + '[[ui]]\nslot = "page"\nweb_images = true\n', f"has no readable {MANIFEST}"
    # The checkout writes the yen sign as a backslash, which makes this key `web_images`.
    escaped, yen = asks.replace("web_images = true", '"\\u0077eb_images" = true'), f"{MANIFEST} working-tree-encoding=ISO646-JP"
    # The manifest at the tag, the one it moves to, .gitattributes, the manifest as checked out, why it is held.
    releases = [
        ("no page asks for web_images", plain, plain, "", plain, None),
        ("a page asks for web_images", asks, asks, "", asks, "asks for web_images"),
        ("a page asks only once checked out", escaped.replace("\\", "\u00a5"), plain, yen, escaped, "asks for web_images"),
        ("a manifest that does not parse", "[[ui", "[[ui", "", "[[ui", unreadable),
        ("no manifest", None, None, "", "", unreadable),
        ("the tag moves to a page that asks before it is hashed", plain, asks, "", plain, None),
        ("the tag moves away from one", asks, plain, "", asks, "asks for web_images"),
    ]
    for name, manifest, moved_to, attributes, checkout, why in releases:
        got = check_release(manifest, moved_to, attributes)
        if got != (hashlib.sha256(checkout.encode()).hexdigest(), why):
            bad.append(f"release, {name}: {got}")
    for line in bad:
        print(f"FAIL {line}")
    total = len(cases) + len(states) + len(pushes) + len(hashes) + len(prs) + len(lists) + len(carry) + len(pushed_and_opened) + len(releases)
    print(f"{total - len(bad)} of {total} cases pass")
    return 1 if bad else 0


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--self-test", action="store_true")
    p.add_argument("--pr", type=int)
    p.add_argument("--sha")
    p.add_argument("--repo")
    p.add_argument("--author", type=int, nargs="+", metavar="USER_ID")
    p.add_argument("--recompute", metavar="AOE_FEATURED_PINS")
    p.add_argument("--ineligible", metavar="PLUGIN_ID")
    p.add_argument("--barred", metavar="PLUGIN_ID")
    p.add_argument("--main", type=Path)
    p.add_argument("--index", type=Path)
    a = p.parse_args()
    if a.self_test:
        return self_test()
    if a.ineligible:
        return list_ineligible(a.repo, a.ineligible)
    if a.barred:
        found = barred_pins(a.repo, a.barred, a.main.read_text(), a.index.read_text())
        print("; ".join(f"{v} {why}" for v, why in found.items()))
        return 0
    if bool(a.author) == bool(a.recompute):
        p.error("give one of --author and --recompute")
    # The merge job reads no manifest: the first job did, in the tree this head's hash names.
    code, why = decide(a.repo, a.pr, a.sha, a.author, a.recompute)
    print(f"#{a.pr}: {why}")
    return code


if __name__ == "__main__":
    sys.exit(main())
