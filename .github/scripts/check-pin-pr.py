#!/usr/bin/env python3
"""Decide whether a Featured pins PR may merge itself.

    python3 .github/scripts/check-pin-pr.py --pr <number> --sha <head> --repo <owner/repo> --author <login>
    python3 .github/scripts/check-pin-pr.py --self-test

Exit 0: it may merge. 2: not yet (checks still running, or a draft). 1: never
as it stands (any other change, a failed check, a change request). It reads the
PR through the API as data and runs nothing from it.

A PR qualifies when it comes from this repository's `featured-pin/<id>` branch,
was opened by `--author` (the token the Featured pins workflow pushes with),
changes only `plugins/featured.toml`, and there only adds versions to the
`<id>` entry, each a published stable release of that entry's
`gh:agent-of-empires/...` source. Every other byte of the file must stay as it was.
"""
import argparse
import json
import re
import subprocess
import sys
import tomllib

INDEX = "plugins/featured.toml"
BRANCH = "featured-pin/"
SOURCE = "gh:agent-of-empires/"
VERSION = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
HASH = re.compile(r"^sha256:[0-9a-f]{64}$")
PASSING = {"success", "skipped", "neutral"}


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


def check_states(required, runs):
    """'ok', 'wait' or the first failure, from the required contexts and the head's check runs."""
    for ctx in required:
        mine = [r for r in runs if r["name"] == ctx["context"]
                and ctx.get("integration_id") in (None, (r.get("app") or {}).get("id"))]
        if not mine:
            return "wait"
        latest = max(mine, key=lambda r: r.get("started_at") or "")
        if latest["status"] != "completed":
            return "wait"
        if latest["conclusion"] not in PASSING:
            return f"{ctx['context']} is {latest['conclusion']}"
    return "ok"


def api(path):
    out = subprocess.run(["gh", "api", "--paginate", "--slurp", path], check=True, capture_output=True, text=True).stdout
    pages = json.loads(out)
    return [x for p in pages for x in (p if isinstance(p, list) else [p])]


def raw(repo, sha):
    return subprocess.run(["gh", "api", "-H", "Accept: application/vnd.github.raw", f"repos/{repo}/contents/{INDEX}?ref={sha}"],
                          check=True, capture_output=True, text=True).stdout


def decide(repo, number, sha, author):
    """(exit code, reason) for one PR at head `sha`."""
    pr = api(f"repos/{repo}/pulls/{number}")[0]
    plugin = pr["head"]["ref"][len(BRANCH):]
    if (pr["state"] != "open" or pr["base"]["ref"] != "main" or pr["head"]["repo"]["full_name"] != repo
            or not pr["head"]["ref"].startswith(BRANCH) or pr["user"]["login"] != author):
        return 1, "not a Featured pins PR"
    if pr["draft"]:
        return 2, "a draft: it waits until it is ready"
    if pr["head"]["sha"] != sha:
        return 2, f"the head moved past {sha}"
    files = api(f"repos/{repo}/pulls/{number}/files")
    if [f["filename"] for f in files] != [INDEX]:
        return 1, f"changes files other than {INDEX}"
    base = api(f"repos/{repo}/compare/main...{sha}")[0]["merge_base_commit"]["sha"]
    added, problems = index_changes(raw(repo, base), raw(repo, sha), plugin)
    if problems:
        return 1, "; ".join(problems)
    source = tomllib.loads(raw(repo, base))["plugins"][plugin]["source"][len("gh:"):].split("@")[0]
    published = {r["tag_name"].removeprefix("v") for r in api(f"repos/{source}/releases")
                 if not r["draft"] and not r["prerelease"]}
    missing = [v for v in added if v not in published]
    if missing:
        return 1, f"{', '.join(missing)} is not a published release of {source}"
    reviews = {}
    for r in api(f"repos/{repo}/pulls/{number}/reviews"):
        if r["state"] in ("APPROVED", "CHANGES_REQUESTED", "DISMISSED"):
            reviews[r["user"]["login"]] = r["state"]
    if "CHANGES_REQUESTED" in reviews.values():
        return 1, "a reviewer requested changes"
    rules = api(f"repos/{repo}/rules/branches/main")
    required = [c for r in rules if r["type"] == "required_status_checks"
                for c in r["parameters"]["required_status_checks"]]
    runs = [r for page in api(f"repos/{repo}/commits/{sha}/check-runs?per_page=100") for r in page["check_runs"]]
    state = check_states(required, runs)
    if state == "wait":
        return 2, "required checks are still running"
    if state != "ok":
        return 1, state
    return 0, f"pins {', '.join(added)} of {plugin}"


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
        ("adds a bad hash", added.replace("b" * 64, "z" * 64), "acme.a", [], ["no sha256"]),
        ("a plugin from elsewhere", base.replace("versions = {}", "versions = {" + pin + "}"), "acme.b", [], ["not an gh:"]),
        ("another plugin's line", added, "acme.b", [], ["not an gh:"]),
    ]
    bad = []
    for name, head, plugin, want_added, want in cases:
        got_added, got = index_changes(base, head, plugin)
        if got_added != want_added or len(got) != len(want) or not all(w in g for w, g in zip(want, got)):
            bad.append(f"{name}: {got_added} {got}")
    ok = {"context": "Clippy"}
    app = {"context": "Vitest", "integration_id": 15368}
    run = lambda name, status="completed", conclusion="success", app_id=15368, at="1": {
        "name": name, "status": status, "conclusion": conclusion, "app": {"id": app_id}, "started_at": at}
    states = [
        ("all green", [ok, app], [run("Clippy"), run("Vitest", conclusion="skipped")], "ok"),
        ("one missing", [ok, app], [run("Clippy")], "wait"),
        ("one running", [ok], [run("Clippy", status="in_progress", conclusion=None)], "wait"),
        ("a rerun wins", [ok], [run("Clippy", conclusion="failure"), run("Clippy", at="2")], "ok"),
        ("one failed", [ok], [run("Clippy", conclusion="failure")], "Clippy is failure"),
        ("another app's run", [app], [run("Vitest", app_id=1)], "wait"),
    ]
    bad += [f"{name}: {check_states(req, runs)}" for name, req, runs, want in states if check_states(req, runs) != want]
    for line in bad:
        print(f"FAIL {line}")
    print(f"{len(cases) + len(states) - len(bad)} of {len(cases) + len(states)} cases pass")
    return 1 if bad else 0


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--self-test", action="store_true")
    p.add_argument("--pr", type=int)
    p.add_argument("--sha")
    p.add_argument("--repo")
    p.add_argument("--author")
    a = p.parse_args()
    if a.self_test:
        return self_test()
    code, why = decide(a.repo, a.pr, a.sha, a.author)
    print(f"#{a.pr}: {why}")
    return code


if __name__ == "__main__":
    sys.exit(main())
