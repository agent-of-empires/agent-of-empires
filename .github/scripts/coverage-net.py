#!/usr/bin/env python3
"""Check a PR that only deletes tests. Temporary, for the test cleanup.

    coverage-net.py product BASE HEAD
        Fail if anything but test code changed.
    coverage-net.py compare BASE HEAD BASE_LCOV HEAD_LCOV
        List the product lines BASE's tests reach and HEAD's do not, as Markdown.
    coverage-net.py --self-test
"""
import collections
import os
import re
import subprocess
import sys

LITERAL = re.compile(
    r'//[^\n]*|/\*|(?:b|c)?r(#*)"|(?:b|c)?"(?:\\.|[^"\\])*"'
    r"|b?'(?:\\(?:x..|u\{[^}]*\}|.)|[^\\'\n])'",
    re.S,
)
CFG_TEST = re.compile(r"#\s*\[\s*cfg\s*\(\s*(?:test\s*\)|all\s*\(\s*test\b)")
# Other attributed code, such as a field or a match arm, ends at its comma.
ITEM = re.compile(
    r"\s*(?:pub\b|(?:default|unsafe|async|const|extern|static|fn|impl|mod|struct|enum|union|trait|type|use|let"
    r"|if|for|while|loop|match)\b|[\w:]+!\s*\{|macro_rules|[{])"
)
TEST_PATH = re.compile(
    r"^tests/|^[\w-]+/tests/|^web/tests/|\.(test|spec)\.[cm]?[jt]sx?$|(^|/)__(tests|mocks|snapshots)__/|^web/src/test-setup\.ts$"
)


def blank(text):
    """Blank comments and literals, keeping every offset and newline."""
    out, pos = [], 0
    while match := LITERAL.search(text, pos):
        start, end = match.span()
        if match[0] == "/*":
            depth = 1
            while depth and end < len(text):
                if text.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif text.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                else:
                    end += 1
        elif match[1] is not None:
            close = text.find('"' + match[1], end)
            end = len(text) if close < 0 else close + 1 + len(match[1])
        out += [text[pos:start], re.sub(r"[^\n]", " ", text[start:end])]
        pos = end
    return "".join(out) + text[pos:]


def item_end(code, pos):
    """The end of the code an attribute at `pos` covers."""
    depth, is_item = 0, ITEM.match(code, pos)
    while pos < len(code):
        char = code[pos]
        if char in "([{":
            if depth == 0:
                is_block = is_item or code[max(0, pos - 9) : pos].rstrip().endswith("=>")
            depth += 1
        elif char in ")]}":
            depth -= 1
            if depth < 0:
                return pos
            if depth == 0 and char == "}" and is_block:
                return pos + 1
        elif depth == 0 and (char == ";" or char == "," and not is_item):
            return pos + 1
        pos += 1
    return pos


def attribute_end(code, pos):
    depth = 0
    for pos in range(code.index("[", pos), len(code)):
        depth += (code[pos] == "[") - (code[pos] == "]")
        if depth == 0:
            return pos + 1
    return len(code)


def test_spans(text):
    """Line ranges of the `#[cfg(test)]` items, and the modules they declare."""
    code, spans, modules, done = blank(text), [], [], 0
    for match in CFG_TEST.finditer(code):
        if match.start() < done:
            continue
        item = attribute_end(code, match.start())
        while following := re.compile(r"\s*(?=#\s*\[)").match(code, item):
            item = attribute_end(code, following.end())
        done = item_end(code, item)
        spans.append((code.count("\n", 0, match.start()), code.count("\n", 0, done - 1) + 1))
        if declared := re.match(r"\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;", code[item:done]):
            path = re.search(r'path\s*=\s*"([^"]+)"', text[match.start() : item])
            modules.append((declared[1], path and path[1]))
    return spans, modules


def module_files(parent, name, path, files):
    folder, base = os.path.split(parent)
    if path:
        found = [os.path.normpath(os.path.join(folder, path))]
    else:
        inner = folder if base in ("mod.rs", "lib.rs", "main.rs") else os.path.join(folder, base[:-3])
        found = [f"{inner}/{name}.rs", f"{inner}/{name}/mod.rs"]
    return [file for file in found if file in files]


def test_files(files):
    """Rust files that only a `#[cfg(test)]` module reaches."""
    found, queue = set(), []
    for parent, text in files.items():
        if "cfg" in text:
            for name, path in test_spans(text)[1]:
                queue += module_files(parent, name, path, files)
    while queue:
        file = queue.pop()
        if file not in found:
            found.add(file)
            code = blank(files[file])
            for match in re.finditer(r"(?:#\s*\[\s*path\s*=[^\]]*\]\s*)?\bmod\s+(\w+)\s*;", code):
                path = re.search(r'path\s*=\s*"([^"]+)"', files[file][match.start() : match.end()])
                queue += module_files(file, match[1], path and path[1], files)
    return found


def product_lines(path, text, only_tests):
    """(line number, text) of every non-blank product line."""
    if TEST_PATH.search(path) or path in only_tests:
        return []
    skip = set()
    if path.endswith(".rs"):
        for start, end in test_spans(text)[0]:
            skip.update(range(start, end))
    return [(n + 1, line) for n, line in enumerate(text.split("\n")) if n not in skip and line.strip()]


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True).stdout.decode("utf8", "replace")


def read(rev, paths):
    paths = list(paths)
    request = "".join(f"{rev}:{path}\n" for path in paths).encode()
    reply = subprocess.run(["git", "cat-file", "--batch"], input=request, check=True, capture_output=True).stdout
    texts, pos = {}, 0
    for path in paths:
        header = reply.index(b"\n", pos)
        if reply[pos:header].endswith(b" missing"):
            pos = header + 1
            continue
        size = int(reply[pos:header].split()[-1])
        texts[path] = reply[header + 1 : header + 1 + size].decode("utf8", "replace")
        pos = header + size + 2
    return texts


def rust_test_files(rev):
    paths = git("ls-tree", "-r", "--name-only", rev).splitlines()
    return test_files(read(rev, [path for path in paths if path.endswith(".rs")]))


def product_changes(base, head, base_tests, head_tests):
    """Paths whose product lines differ between two {path: text} maps."""
    changed = []
    for path in sorted(base.keys() | head.keys()):
        before = [line for _, line in product_lines(path, base.get(path, ""), base_tests)]
        after = [line for _, line in product_lines(path, head.get(path, ""), head_tests)]
        if before != after:
            changed.append(path)
    return changed


def parse_lcov(text, root):
    hits = collections.defaultdict(lambda: collections.defaultdict(int))
    path = None
    for line in text.splitlines():
        if line.startswith("SF:"):
            path = line[3:].removeprefix(root.rstrip("/") + "/")
        elif line.startswith("DA:") and path:
            number, count = line[3:].split(",")[:2]
            hits[path][int(number)] += int(count)
    return hits


def lost_lines(path, texts, tests, hits):
    """(lines before, lines after, head line numbers no longer reached) for one file."""
    base, head = (product_lines(path, texts[side].get(path, ""), tests[side]) for side in (0, 1))
    if [line for _, line in base] != [line for _, line in head]:
        return None
    before = after = 0
    lost = []
    for (old, _), (new, _) in zip(base, head):
        was, now = hits[0][path].get(old, 0) > 0, hits[1][path].get(new, 0) > 0
        before += was
        after += now
        if was and not now:
            lost.append(new)
    return before, after, lost


def ranges(numbers):
    groups = []
    for number in numbers:
        if groups and number == groups[-1][1] + 1:
            groups[-1][1] = number
        else:
            groups.append([number, number])
    return ", ".join(str(a) if a == b else f"{a}-{b}" for a, b in groups)


def module(path):
    parts = path.split("/")
    return "/".join(parts[: 3 if parts[0] == "web" else 2])


def report(paths, texts, tests, hits):
    totals, files, skipped = collections.defaultdict(lambda: [0, 0, 0]), [], []
    for path in sorted(paths):
        result = lost_lines(path, texts, tests, hits)
        if result is None:
            skipped.append(path)
            continue
        before, after, lost = result
        total = totals[module(path)]
        total[0] += before
        total[1] += after
        total[2] += len(lost)
        if lost:
            files.append(f"- `{path}`: {ranges(lost)}")
    out = ["| Module | Covered before | Covered after | No longer reached |", "|---|---|---|---|"]
    out += [f"| {name} | {a} | {b} | {c} |" for name, (a, b, c) in sorted(totals.items()) if a or b]
    out += ["", "**Lines only the dropped tests reached**", "", *(files or ["None."])]
    if skipped:
        out += ["", "Not compared, product lines differ: " + ", ".join(f"`{path}`" for path in skipped)]
    return "\n".join(out)


def self_test():
    product = "fn a() {\n    b();\n}\n"
    tests = '\n#[cfg(test)]\n#[rustfmt::skip]\nmod tests {\n    const X: &str = "}";\n    #[test]\n    fn t() {}\n}\n'
    assert test_spans(product + tests)[0] == [(4, 11)]
    assert not product_changes({"src/a.rs": product + tests}, {"src/a.rs": product}, set(), set())
    changed = product.replace("b()", "c()")
    assert product_changes({"src/a.rs": product}, {"src/a.rs": changed}, set(), set()) == ["src/a.rs"]
    assert product_changes({"Cargo.toml": "a"}, {"Cargo.toml": "b"}, set(), set()) == ["Cargo.toml"]
    assert product_changes({"src/a.rs": product}, {}, set(), set()) == ["src/a.rs"]
    # Only the attributed field, arm or item is test code, not what follows it.
    for text, end in (
        ("struct A {\n    #[cfg(test)]\n    x: Vec<u8>,\n    y: u8,\n}\n", 3),
        ("match a {\n    #[cfg(test)]\n    B { .. } => c(1, 2),\n    D => e,\n}\n", 3),
        ("match a {\n    #[cfg(test)]\n    B { .. } => {\n        c(1);\n    }\n    D => e,\n}\n", 5),
        ("enum A {\n    B,\n    #[cfg(test)]\n    C\n}\nfn d() {}\n", 4),
        ("#[cfg(test)]\ntokio::task_local! {\n    static A: u8;\n}\nfn b() {}\n", 4),
        ('#[cfg(all(test, feature = "web"))]\nfn a<T, U>() {\n}\nfn b() {}\n', 3),
    ):
        assert [span[1] for span in test_spans(text)[0]] == [end], text
    # Debug builds ship this item, so it is product code.
    shipped = "#[cfg(any(test, debug_assertions))]\nfn hook() {}\n"
    assert product_changes({"src/a.rs": shipped}, {"src/a.rs": ""}, set(), set()) == ["src/a.rs"]
    for path in ("tests/e2e/a.rs", "web/src/a.test.tsx", "web/src/__tests__/b.ts", "web/tests/c.spec.ts"):
        assert not product_changes({path: "a"}, {}, set(), set()), path
    files = {
        "src/a.rs": "#[cfg(test)]\nmod tests;\nmod b;\n",
        "src/a/tests.rs": "mod deep;\n",
        "src/a/tests/deep.rs": "",
        "src/a/b.rs": "",
    }
    assert test_files(files) == {"src/a/tests.rs", "src/a/tests/deep.rs"}

    # Deleting a test above product code shifts its lines but loses none of them.
    texts = ({"src/a.rs": tests + product}, {"src/a.rs": product})
    shift = tests.count("\n")
    base = parse_lcov(f"SF:/r/src/a.rs\nDA:{shift + 1},1\nDA:{shift + 2},4\nend_of_record\n", "/r")
    for lcov, lost in (("DA:1,1\nDA:2,1", []), ("DA:1,1\nDA:2,0", [2]), ("", [1, 2])):
        head = parse_lcov(f"SF:/r/src/a.rs\n{lcov}\n", "/r")
        assert lost_lines("src/a.rs", texts, (set(), set()), (base, head)) == (2, 2 - len(lost), lost)
    assert ranges([1, 2, 3, 7]) == "1-3, 7"
    print("ok")


def main():
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    command, base, head, *lcov = sys.argv[1:]
    tests = rust_test_files(base), rust_test_files(head)
    if command == "product":
        paths = git("diff", "--name-only", "--no-renames", base, head).splitlines()
        changed = product_changes(read(base, paths), read(head, paths), *tests)
        if changed:
            sys.exit("This PR may only change test code. Product lines changed in:\n" + "\n".join(changed))
        print(f"{len(paths)} changed files, test code only")
    elif command == "compare":
        hits = tuple(parse_lcov(open(path, encoding="utf8").read(), os.getcwd()) for path in lcov)
        paths = hits[0].keys() | hits[1].keys()
        print(report(paths, (read(base, paths), read(head, paths)), tests, hits))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
