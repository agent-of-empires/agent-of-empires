import { describe, expect, it } from "vitest";

import {
  objectView,
  outputView,
  parseExact,
  shellJoin,
  valueNode,
  type PayloadItem,
  type PayloadSection,
  type PayloadValue,
} from "./toolPayload";

const none = () => false;
const text = (s: string, long = false) => ({ t: "text", s, long });

const valueCount = (v: PayloadValue) => 1 + (v.value.t === "list" ? v.value.items.length : 0);

/** Nodes an item list holds, groups, table rows and list entries included. */
const count = (items: PayloadItem[]): number =>
  items.reduce(
    (s, i) =>
      s +
      (i.kind === "group"
        ? 1 + count(i.items)
        : i.kind === "fields"
          ? i.entries.reduce((n, e) => n + valueCount(e), 0)
          : 1),
    0,
  );

/** Items as `[key, kind]`, a group as `[key, items]`, a table as `["fields", [key, value type][]]`. */
const shape = (items: PayloadItem[]): unknown[] =>
  items.map((i) =>
    i.kind === "group"
      ? [i.key, shape(i.items)]
      : i.kind === "fields"
        ? ["fields", i.entries.map((e) => [e.key, e.value.t])]
        : [i.key, i.kind],
  );

const values = (items: PayloadItem[]) => items.flatMap((i) => (i.kind === "fields" ? i.entries : []));

const MORE: PayloadValue = { key: "…", label: "…", kind: "value", value: { t: "more", n: 1 } };

describe("valueNode", () => {
  it("lays out scalars as text, short lists inline, longer lists as rows and an empty object as {}", () => {
    expect([3, true, null, ["a", "b"], ["x".repeat(50)], {}].map((v) => valueNode(v))).toEqual([
      text("3"),
      text("true"),
      text("null"),
      { t: "list", items: [text("a"), text("b")], inline: true },
      { t: "list", items: [text("x".repeat(50))], inline: false },
      { t: "json", s: "{}" },
    ]);
  });

  it("caps a list, counting what it leaves out", () => {
    const wide = valueNode(Array.from({ length: 500 }, (_, i) => i));
    expect(wide.t === "list" && wide.items.length).toBe(101);
    expect(wide.t === "list" && wide.items.at(-1)).toEqual({ t: "more", n: 400 });
  });
});

describe("parseExact", () => {
  it("keeps the digits of a number a double would round", () => {
    const parsed = parseExact('{"id":9007199254740993,"n":1.50,"small":3}') as Record<string, unknown>;
    expect(JSON.stringify(parsed)).toBe('{"id":9007199254740993,"n":1.50,"small":3}');
    expect(values(objectView(parsed, none).items).map((i) => i.value)).toEqual([
      text("9007199254740993"),
      text("1.50"),
      text("3"),
    ]);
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

describe("objectView", () => {
  it("keeps visible keys in order: runs of plain values as tables, long texts and argv lists as sections", () => {
    const long = "x".repeat(200);
    const view = objectView(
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
    expect(
      view.items.map((i) =>
        i.kind === "fields"
          ? ["fields", i.entries.map((e) => [e.key, e.value.t])]
          : i.kind === "group"
            ? [i.key, "group"]
            : [i.key, i.kind, i.language, i.kind === "code" ? i.text : undefined],
      ),
    ).toEqual([
      [
        "fields",
        [
          ["owner", "text"],
          ["labels", "list"],
        ],
      ],
      ["body", "markdown", undefined, undefined],
      ["patch", "diff", undefined, undefined],
      ["script", "code", "bash", "ls\npwd"],
      ["command", "code", "bash", "bash '/tmp/run me.sh'"],
      ["notes_file", "text", undefined, undefined],
      ["content", "text", undefined, undefined],
    ]);
  });

  it("lays out a nested object or a list of objects by the same rules as the top level, at every depth", () => {
    const view = objectView(
      {
        session: {
          id: "9e20",
          agent_pane: { state: "absent", tmux_session: null },
          auxiliary: [{ target: { kind: "host", index: 0 } }],
          tags: ["a"],
          empty: {},
          none: [],
          log: "word ".repeat(50),
        },
        steps: [{ name: "vet", command: ["bash", "-c", "go vet ./..."] }],
        fresh: true,
      },
      none,
    );
    expect(shape(view.items)).toEqual([
      [
        "session",
        [
          ["fields", [["id", "text"]]],
          [
            "agent_pane",
            [
              [
                "fields",
                [
                  ["state", "text"],
                  ["tmux_session", "text"],
                ],
              ],
            ],
          ],
          [
            "auxiliary",
            [
              [
                "0",
                [
                  [
                    "target",
                    [
                      [
                        "fields",
                        [
                          ["kind", "text"],
                          ["index", "text"],
                        ],
                      ],
                    ],
                  ],
                ],
              ],
            ],
          ],
          [
            "fields",
            [
              ["tags", "list"],
              ["empty", "json"],
              ["none", "list"],
            ],
          ],
          ["log", "text"],
        ],
      ],
      [
        "steps",
        [
          [
            "0",
            [
              ["fields", [["name", "text"]]],
              ["command", "code"],
            ],
          ],
        ],
      ],
      ["fields", [["fresh", "text"]]],
    ]);
  });

  it("shows JSON once nesting passes the depth limit", () => {
    let deep: unknown = "leaf";
    for (let i = 0; i < 10; i++) deep = { k: deep };
    let item = objectView({ deep }, none).items[0]!;
    let depth = 0;
    while (item.kind === "group") {
      item = item.items[0]!;
      depth++;
    }
    expect(depth).toBe(7);
    expect(item.kind === "fields" && item.entries[0]!.value.t).toBe("json");
  });

  it.each([
    [["bash", "-c", "gh run watch 1; echo 'done'"], "command · bash -c", "gh run watch 1; echo 'done'"],
    [["/bin/sh", "-ec", "ls\npwd"], "command · /bin/sh -ec", "ls\npwd"],
    [["bash", "-c", "echo $1", "x"], "command", `bash -c 'echo $1' x`],
    [["python", "-c", "print(1)"], "command", "python -c 'print(1)'"],
  ])("shows %j under %j as %j", (argv, label, text) => {
    const [section] = objectView({ command: argv }, none).items as PayloadSection[];
    expect([section!.key, section!.label, section!.language, section!.text]).toEqual(["command", label, "bash", text]);
  });

  it("shares one node budget and the per-level cap across all input fields", () => {
    const wide = values(
      objectView(Object.fromEntries(Array.from({ length: 101 }, (_, i) => [`k${i}`, i])), none).items,
    );
    expect(wide).toHaveLength(101);
    expect(wide.at(-1)).toEqual(MORE);
    const deep = objectView(
      Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`k${i}`, Array(15).fill(0)])),
      none,
    ).items;
    expect(count(deep)).toBeLessThanOrEqual(1500 + values(deep).length);
    expect(values(deep).at(-1)?.value.t).toBe("more");

    const grid = Array.from({ length: 100 }, () => Array.from({ length: 100 }, () => ({ n: 1 })));
    expect(count(objectView({ grid }, none).items)).toBeLessThan(1700);
  });

  it("counts long texts against the per-level cap like any other value", () => {
    const view = objectView(
      Object.fromEntries(Array.from({ length: 101 }, (_, i) => [`k${i}`, "x".repeat(200)])),
      none,
    );
    expect(view.items).toHaveLength(101);
    expect(view.items.at(-1)).toEqual({ key: "…", kind: "fields", entries: [MORE] });
  });

  it("takes a language only from its own key table, never from an inherited property", () => {
    const section = objectView(
      parseExact(JSON.stringify({ constructor: "x".repeat(200) })) as Record<string, unknown>,
      none,
    ).items[0] as PayloadSection;
    expect(section.kind).toBe("text");
    expect(section.language).toBeUndefined();
  });
});

describe("outputView", () => {
  it("lays out a JSON object exactly like an input, a list of plain values as one list, any other list by entry", () => {
    const result = { number: 7, body: "## Why\n\n- point", tags: ["a"] };
    expect(outputView(`  ${JSON.stringify(result)}\n`)).toEqual({ ...objectView(result, none, false), json: true });
    expect(outputView("[1, 2]")).toEqual({ items: [], list: valueNode([1, 2]), json: true });
    expect(outputView('[{"a":1},"b"]')).toEqual({ ...objectView({ 0: { a: 1 }, 1: "b" }, none, false), json: true });
  });

  it.each([
    ["{}", false, "text", "{}"],
    ["{not json", false, "text", "{not json"],
    ["<testsuite><testcase/></testsuite>", false, "text", "<testsuite><testcase/></testsuite>"],
    ["[ERROR]: timeout", false, "text", "[ERROR]: timeout"],
    ["a:\n  b: 1\n", false, "text", "a:\n  b: 1\n"],
    ["# Title\n\ntext", false, "text", "# Title\n\ntext"],
    ["diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b \n", false, "diff", "diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b \n"],
    ["# Title\n\ntext\n", true, "markdown", "# Title\n\ntext"],
    ["Fix:\n```diff\n--- a/x\n+++ b/x\n```", true, "markdown", "Fix:\n```diff\n--- a/x\n+++ b/x\n```"],
    ["--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b", true, "diff", "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b"],
    [
      "Index: x\n===\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b",
      true,
      "diff",
      "Index: x\n===\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b",
    ],
    [
      "diff -u a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b",
      true,
      "diff",
      "diff -u a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b",
    ],
    [
      "--- \nFix:\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
      true,
      "markdown",
      "--- \nFix:\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
    ],
    [
      "Index: see below\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
      true,
      "markdown",
      "Index: see below\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
    ],
    [
      "Only in a: y\nBinary files a/z and b/z differ\ndiff -r a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b",
      true,
      "diff",
      "Only in a: y\nBinary files a/z and b/z differ\ndiff -r a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b",
    ],
    [
      "Index: changes\n===\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
      true,
      "markdown",
      "Index: changes\n===\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
    ],
    [
      "Only in a: y\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
      true,
      "markdown",
      "Only in a: y\n```diff\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n```",
    ],
    ["\x1b[31mred\x1b[0m\n", true, "text", "\x1b[31mred\x1b[0m\n"],
    ["*".repeat(20_001), true, "text", "*".repeat(20_001)],
  ])("%j with prose %s is one %s section", (raw, prose, kind, text) => {
    expect(outputView(raw, prose)).toEqual({ items: [{ key: kind, label: kind, kind, text }] });
  });
});
