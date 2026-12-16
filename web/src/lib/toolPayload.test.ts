import { describe, expect, it } from "vitest";

import { inputView, outputView, parseExact, shellJoin, valueNode, type ValueNode } from "./toolPayload";

const none = () => false;
const text = (s: string, long = false) => ({ t: "text", s, long });

describe("valueNode", () => {
  it("lays out scalars, short lists inline, longer lists as rows and objects as maps", () => {
    expect(valueNode({ n: 3, ok: true, nothing: null, tags: ["a", "b"], files: ["x".repeat(50)], empty: {} })).toEqual({
      t: "map",
      entries: [
        { key: "n", value: text("3") },
        { key: "ok", value: text("true") },
        { key: "nothing", value: text("null") },
        { key: "tags", value: { t: "list", items: [text("a"), text("b")], inline: true } },
        { key: "files", value: { t: "list", items: [text("x".repeat(50))], inline: false } },
        { key: "empty", value: { t: "map", entries: [] } },
      ],
    });
  });

  it("falls back to JSON text past the depth limit", () => {
    let deep: unknown = "leaf";
    for (let i = 0; i < 10; i++) deep = [deep];
    let node = valueNode(deep);
    while (node.t === "list") node = node.items[0]!;
    expect(node.t).toBe("json");
  });

  it("caps each level and the whole tree, counting what it leaves out", () => {
    const wide = valueNode(Array.from({ length: 500 }, (_, i) => i));
    expect(wide.t === "list" && wide.items.length).toBe(101);
    expect(wide.t === "list" && wide.items.at(-1)).toEqual({ t: "more", n: 400 });

    const count = (n: ReturnType<typeof valueNode>): number =>
      n.t === "list"
        ? 1 + n.items.reduce((s, i) => s + count(i), 0)
        : n.t === "map"
          ? 1 + n.entries.reduce((s, e) => s + count(e.value), 0)
          : 1;
    const grid = Array.from({ length: 100 }, () => Array.from({ length: 100 }, () => 1));
    expect(count(valueNode(grid))).toBeLessThan(1700);
  });
});

describe("parseExact", () => {
  it("keeps the digits of a number a double would round", () => {
    const parsed = parseExact('{"id":9007199254740993,"n":1.50,"small":3}') as Record<string, unknown>;
    expect(JSON.stringify(parsed)).toBe('{"id":9007199254740993,"n":1.50,"small":3}');
    expect(valueNode(parsed)).toMatchObject({
      entries: [{ value: text("9007199254740993") }, { value: text("1.50") }, { value: text("3") }],
    });
  });
});

describe("shellJoin", () => {
  it.each([
    [["bash", "/tmp/run.sh"], "bash /tmp/run.sh"],
    [["echo", "a b", "it's"], `echo 'a b' 'it'\\''s'`],
    [["time", "--version"], "'time' --version"],
    [["FOO=1", "env"], "'FOO=1' env"],
    [["env", "FOO=1", "time"], "env FOO=1 time"],
  ])("%j", (argv, line) => {
    expect(shellJoin(argv)).toBe(line);
  });
});

describe("inputView", () => {
  it("keeps values in the tree and lifts long texts and argv lists into sections", () => {
    const long = "x".repeat(200);
    const view = inputView(
      {
        _aoe_title: "hidden",
        owner: "acme",
        labels: ["a", "b"],
        body: "## Summary\n\n- one",
        patch: "@@ -1 +1 @@\n-a\n+b",
        script: "ls\npwd",
        command: ["bash", "/tmp/run me.sh"],
        notes_file: long,
        content: "<html>\n</html>",
      },
      (k) => k.startsWith("_aoe_"),
    );
    expect(view.fields.map((f) => [f.key, f.value.t])).toEqual([
      ["owner", "text"],
      ["labels", "list"],
    ]);
    expect(view.sections.map((s) => [s.key, s.kind, s.language, s.kind === "code" ? s.text : undefined])).toEqual([
      ["body", "markdown", undefined, undefined],
      ["patch", "diff", undefined, undefined],
      ["script", "code", "bash", "ls\npwd"],
      ["command", "code", "bash", "bash '/tmp/run me.sh'"],
      ["notes_file", "text", undefined, undefined],
      ["content", "text", undefined, undefined],
    ]);
  });

  it.each([
    [["bash", "-c", "gh run watch 1; echo 'done'"], "command · bash -c", "gh run watch 1; echo 'done'"],
    [["/bin/sh", "-ec", "ls\npwd"], "command · /bin/sh -ec", "ls\npwd"],
    [["bash", "-c", "echo $1", "x"], "command", `bash -c 'echo $1' x`],
    [["python", "-c", "print(1)"], "command", "python -c 'print(1)'"],
  ])("shows %j under %j as %j", (argv, label, text) => {
    const [section] = inputView({ command: argv }, none).sections;
    expect([section!.key, section!.language, section!.text]).toEqual([label, "bash", text]);
  });

  it("shares one node budget and the per-level cap across all input fields", () => {
    const wide = inputView(Object.fromEntries(Array.from({ length: 101 }, (_, i) => [`k${i}`, i])), none);
    expect(wide.fields).toHaveLength(101);
    expect(wide.fields.at(-1)).toEqual({ key: "…", value: { t: "more", n: 1 } });
    const deep = inputView(
      Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`k${i}`, Array(15).fill(0)])),
      none,
    );
    const count = (n: ValueNode): number => 1 + (n.t === "list" ? n.items.reduce((s, i) => s + count(i), 0) : 0);
    expect(deep.fields.reduce((s, f) => s + count(f.value), 0)).toBeLessThanOrEqual(1500 + deep.fields.length);
    expect(deep.fields.at(-1)?.value.t).toBe("more");
  });

  it("treats an unnamed string holding a diff as a diff", () => {
    expect(inputView({ change: `--- a/x\n+++ b/x\n${"y".repeat(160)}` }, none).sections[0]!.kind).toBe("diff");
  });

  it("takes a language only from its own key table, never from an inherited property", () => {
    const section = inputView(
      parseExact(JSON.stringify({ constructor: "x".repeat(200) })) as Record<string, unknown>,
      none,
    ).sections[0]!;
    expect(section.kind).toBe("text");
    expect(section.language).toBeUndefined();
  });
});

describe("outputView", () => {
  it("turns JSON into a tree", () => {
    expect(outputView('  {"a":1}\n')).toEqual({ kind: "tree", node: valueNode({ a: 1 }) });
    expect(outputView("[1, 2]")).toEqual({ kind: "tree", node: valueNode([1, 2]) });
  });

  it.each([
    ["{not json", false, "text", "{not json"],
    ["<testsuite><testcase/></testsuite>", false, "text", "<testsuite><testcase/></testsuite>"],
    ["[ERROR]: timeout", false, "text", "[ERROR]: timeout"],
    ["a:\n  b: 1\n", false, "text", "a:\n  b: 1\n"],
    ["# Title\n\ntext", false, "text", "# Title\n\ntext"],
    ["diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b \n", false, "diff", "diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b \n"],
    ["# Title\n\ntext\n", true, "markdown", "# Title\n\ntext"],
    ["\x1b[31mred\x1b[0m\n", true, "text", "\x1b[31mred\x1b[0m\n"],
    ["*".repeat(20_001), true, "text", "*".repeat(20_001)],
  ])("%j with prose %s is shown as %s", (raw, prose, kind, text) => {
    expect(outputView(raw, prose)).toEqual({ kind, text });
  });
});
