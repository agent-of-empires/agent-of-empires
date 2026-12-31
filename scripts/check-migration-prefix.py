#!/usr/bin/env python3
"""Fail if a PR rewrites a migration that a release or nightly already shipped (#6339).

Users upgrade by running the MIGRATIONS table of the new binary against data written
by an older one. Reusing a number, renaming an entry or dropping one makes that
upgrade skip or misrun a step. So the (version, name) pairs of MIGRATIONS in the
newest stable tag (`vMAJOR.MINOR.PATCH`) and the newest nightly tag
(`nightly-YYYYMMDD`) must each be an exact prefix of the table in the working tree.
Head versions must also be strictly increasing.

The table is read by a fail-closed parser: exactly one `const MIGRATIONS` table whose
entries are `(number, "name", path::to::run),` (rustfmt may wrap them), plus whole-line
comments and blank lines. Anything else, including `#[cfg]` entries, is an error.

Missing stable or nightly tags fail unless --allow-missing-tags is given.
--fetch-tags lists tags with `git ls-remote` and fetches only the two selected ones
(depth 1), for shallow CI checkouts.

Usage:
    python3 scripts/check-migration-prefix.py [--allow-missing-tags] [--fetch-tags] [--self-test]
"""

import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
TABLE_FILE = "src/migrations/mod.rs"

DECLARATION = "const MIGRATIONS: &[Migration] = &["
ENTRY = re.compile(r'\(\s*(\d+)\s*,\s*"([^"\\]*)"\s*,\s*[A-Za-z_][A-Za-z0-9_:]*\s*,?\s*\)\s*,')
STABLE_TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
NIGHTLY_TAG = re.compile(r"^nightly-(\d{8})$")


class CheckError(Exception):
    pass


def parse_table(text, source):
    starts = [i for i, line in enumerate(text.splitlines()) if line.strip() == DECLARATION]
    if len(starts) != 1:
        raise CheckError(f"{source}: expected exactly one `{DECLARATION}`, found {len(starts)}")
    lines = text.splitlines()[starts[0] + 1 :]
    try:
        end = next(i for i, line in enumerate(lines) if line.rstrip() == "];")
    except StopIteration:
        raise CheckError(f"{source}: MIGRATIONS table has no closing `];`")

    body = "\n".join(
        line for line in lines[:end] if line.strip() and not line.lstrip().startswith("//")
    )
    entries = []
    pos = 0
    while pos < len(body):
        if body[pos].isspace():
            pos += 1
            continue
        m = ENTRY.match(body, pos)
        if not m:
            snippet = body[pos:].splitlines()[0].strip()
            raise CheckError(f"{source}: unrecognised line in MIGRATIONS table: {snippet!r}")
        entries.append((int(m.group(1)), m.group(2)))
        pos = m.end()
    return entries


def check_increasing(entries):
    errors = []
    for (pv, pn), (v, n) in zip(entries, entries[1:]):
        if v == pv:
            errors.append(f"duplicate version {v} ({pn!r} and {n!r})")
        elif v < pv:
            errors.append(f"version {v} ({n!r}) follows {pv} ({pn!r}); versions must increase")
    return errors


def check_prefix(tag, tagged, head):
    for i, (v, n) in enumerate(tagged):
        if i >= len(head):
            return [f"{tag}: migration {v} {n!r} was removed from the table"]
        hv, hn = head[i]
        if (hv, hn) == (v, n):
            continue
        if hv == v:
            return [f"{tag}: migration {v} was {n!r} and is now {hn!r}; shipped migrations are immutable"]
        return [f"{tag}: position {i + 1} was {v} {n!r} and is now {hv} {hn!r}; append new migrations at the end"]
    return []


def newest_stable(names):
    tags = [(tuple(map(int, m.groups())), n) for n in names if (m := STABLE_TAG.match(n))]
    return max(tags)[1] if tags else None


def newest_nightly(names):
    tags = [(int(m.group(1)), n) for n in names if (m := NIGHTLY_TAG.match(n))]
    return max(tags)[1] if tags else None


def git(*args):
    return subprocess.run(
        ["git", *args], cwd=REPO_ROOT, capture_output=True, text=True, check=True
    ).stdout


def git_remote(*args, seconds=60):
    """git over the network, three short tries: a stalled connection holds it for 300 s."""
    for last in (False, False, True):
        # timeout(1) also ends git's transport helper, which would keep our pipes open.
        run = subprocess.run(
            ["timeout", str(seconds), "git", *args], cwd=REPO_ROOT, capture_output=True, text=True, check=last
        )
        if run.returncode == 0:
            return run.stdout


def list_tags(fetch):
    if fetch:
        out = git_remote("ls-remote", "--tags", "--refs", "origin")
        return [line.split("refs/tags/", 1)[1] for line in out.splitlines() if "refs/tags/" in line]
    return git("tag", "-l").split()


def tag_table(tag):
    try:
        text = git("show", f"{tag}:{TABLE_FILE}")
    except subprocess.CalledProcessError as e:
        raise CheckError(f"cannot read {TABLE_FILE} at {tag}: {e.stderr.strip()}")
    return parse_table(text, tag)


def run(allow_missing, fetch):
    head = parse_table((REPO_ROOT / TABLE_FILE).read_text(), "working tree")
    errors = check_increasing(head)

    names = list_tags(fetch)
    selected = []
    for kind, tag in (("stable", newest_stable(names)), ("nightly", newest_nightly(names))):
        if tag:
            selected.append(tag)
        elif not allow_missing:
            errors.append(f"no {kind} tag found; fetch tags or pass --allow-missing-tags")
    if fetch and selected:
        args = [a for t in selected for a in ("tag", t)]
        git_remote("fetch", "--no-tags", "--depth=1", "origin", *args)

    for tag in selected:
        errors += check_prefix(tag, tag_table(tag), head)

    if errors:
        print(f"{TABLE_FILE}: shipped migrations must stay an exact prefix of MIGRATIONS:")
        for e in errors:
            print(f"  {e}")
        return 1
    print(f"ok: head extends {', '.join(selected) or 'no tags'} ({len(head)} migrations)")
    return 0


def table(*rows):
    return DECLARATION + "\n" + "".join(rows) + "];\n"


def self_test():
    def expect_error(fn, *needles):
        try:
            fn()
        except CheckError as e:
            assert all(n in str(e) for n in needles), str(e)
            return
        raise AssertionError("expected CheckError")

    base = parse_table(
        table(
            "    // comment\n",
            '    (1, "a", v001_a::run),\n',
            "\n",
            "    (\n        2,\n        \"b\",\n        v002_b::run,\n    ),\n",
        ),
        "base",
    )
    assert base == [(1, "a"), (2, "b")], base

    def head_of(*rows):
        return parse_table(table(*rows), "head")

    a = '    (1, "a", m::run),\n'
    b = '    (2, "b", m::run),\n'
    c = '    (3, "c", m::run),\n'

    assert check_prefix("t", base, head_of(a, b, c)) == []
    assert check_prefix("t", base, head_of(a, b)) == []
    assert "now 'x'" in check_prefix("t", base, head_of(a, '    (2, "x", m::run),\n'))[0]
    assert "now 'x'" in check_prefix("t", base, head_of('    (1, "x", m::run),\n', b))[0]
    assert "removed" in check_prefix("t", base, head_of(a))[0]
    assert check_prefix("t", base, head_of(a, c))
    assert check_prefix("t", base, head_of(b, a))

    assert check_increasing(head_of(a, b, c)) == []
    assert "duplicate version 2" in check_increasing(head_of(a, b, '    (2, "d", m::run),\n'))[0]
    assert "must increase" in check_increasing(head_of(b, a))[0]

    expect_error(lambda: parse_table(table(a, "    garbage\n"), "t"), "garbage")
    expect_error(lambda: parse_table(table(a, '    (2, "b", m::run) extra,\n'), "t"), "unrecognised")
    expect_error(lambda: parse_table(table(a, '    #[cfg(unix)]\n'), "t"), "unrecognised")
    expect_error(lambda: parse_table(table(a, '    (2, name, m::run),\n'), "t"), "unrecognised")
    expect_error(lambda: parse_table("fn main() {}\n", "t"), "found 0")
    expect_error(lambda: parse_table(table(a) + table(b), "t"), "found 2")
    expect_error(lambda: parse_table(DECLARATION + "\n" + a, "t"), "closing")

    assert newest_stable(["v1.9.0", "v1.26.0", "v1.10.0", "v1.26.0-rc1", "nightly-20261130"]) == "v1.26.0"
    assert newest_stable(["v1.9.9", "v1.9.10"]) == "v1.9.10"
    assert newest_stable(["nightly-20261130", "foo"]) is None
    assert newest_nightly(["nightly-20261129", "nightly-20261130", "nightly-20260101", "v1.0.0"]) == "nightly-20261130"
    assert newest_nightly(["v1.0.0"]) is None

    # A git whose first call never answers.
    path = os.environ["PATH"]
    with tempfile.TemporaryDirectory() as tmp:
        fake = Path(tmp) / "git"
        fake.write_text(f'#!/bin/sh\nmkdir "{tmp}/stalled" 2>/dev/null && sleep 8 && exit 1\necho ok\n')
        fake.chmod(0o755)
        os.environ["PATH"] = f"{tmp}:{path}"
        try:
            assert git_remote("ls-remote", seconds=1) == "ok\n"
        finally:
            os.environ["PATH"] = path
    print("self-test ok")


def main():
    args = sys.argv[1:]
    if "--self-test" in args:
        self_test()
        return 0
    unknown = set(args) - {"--allow-missing-tags", "--fetch-tags"}
    if unknown:
        print(__doc__)
        return 2
    try:
        return run("--allow-missing-tags" in args, "--fetch-tags" in args)
    except CheckError as e:
        print(f"error: {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
