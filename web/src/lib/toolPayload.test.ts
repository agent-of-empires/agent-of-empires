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

/** Nodes an item list holds, groups and list entries included. */
const count = (items: PayloadItem[]): number =>
  items.reduce(
    (s, i) =>
      s +
      1 +
      (i.kind === "group" ? count(i.items) : i.kind === "value" && i.value.t === "list" ? i.value.items.length : 0),
    0,
  );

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
    expect((objectView(parsed, none).items as PayloadValue[]).map((i) => i.value)).toEqual([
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
  it("makes one item per visible key in order: values as trees, long texts and argv lists as sections", () => {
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
        i.kind === "value" ? [i.key, i.value.t] : [i.key, i.kind, i.language, i.kind === "code" ? i.text : undefined],
      ),
    ).toEqual([
      ["owner", "text"],
      ["labels", "list"],
      ["body", "markdown", undefined, undefined],
      ["patch", "diff", undefined, undefined],
      ["script", "code", "bash", "ls\npwd"],
      ["command", "code", "bash", "bash '/tmp/run me.sh'"],
      ["notes_file", "text", undefined, undefined],
      ["content", "text", undefined, undefined],
    ]);
  });

  it("lays out a nested object or a list of objects by the same rules as the top level, at every depth", () => {
    const shape = (items: PayloadItem[]): unknown[] =>
      items.map((i) =>
        i.kind === "group" ? [i.key, shape(i.items)] : [i.key, i.kind === "value" ? i.value.t : i.kind],
      );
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
      },
      none,
    );
    expect(shape(view.items)).toEqual([
      [
        "session",
        [
          ["id", "text"],
          [
            "agent_pane",
            [
              ["state", "text"],
              ["tmux_session", "text"],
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
                      ["kind", "text"],
                      ["index", "text"],
                    ],
                  ],
                ],
              ],
            ],
          ],
          ["tags", "list"],
          ["empty", "json"],
          ["none", "list"],
          ["log", "text"],
        ],
      ],
      [
        "steps",
        [
          [
            "0",
            [
              ["name", "text"],
              ["command", "code"],
            ],
          ],
        ],
      ],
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
    expect(item.kind === "value" && item.value.t).toBe("json");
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
    const wide = objectView(Object.fromEntries(Array.from({ length: 101 }, (_, i) => [`k${i}`, i])), none);
    expect(wide.items).toHaveLength(101);
    expect(wide.items.at(-1)).toEqual({ key: "…", label: "…", kind: "value", value: { t: "more", n: 1 } });
    const deep = objectView(
      Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`k${i}`, Array(15).fill(0)])),
      none,
    ).items as PayloadValue[];
    expect(count(deep)).toBeLessThanOrEqual(1500 + deep.length);
    expect(deep.at(-1)?.value.t).toBe("more");

    const grid = Array.from({ length: 100 }, () => Array.from({ length: 100 }, () => ({ n: 1 })));
    expect(count(objectView({ grid }, none).items)).toBeLessThan(1700);
  });

  it("counts long texts against the per-level cap like any other value", () => {
    const view = objectView(
      Object.fromEntries(Array.from({ length: 101 }, (_, i) => [`k${i}`, "x".repeat(200)])),
      none,
    );
    expect(view.items).toHaveLength(101);
    expect(view.items.at(-1)).toEqual({ key: "…", label: "…", kind: "value", value: { t: "more", n: 1 } });
  });

  it.each([
    ["## Why\n\n- a point", true, "markdown"],
    ["## Why\n\n- a point", false, "text"],
    ["[ERROR]: timeout\nretrying", false, "text"],
    ["\x1b[31mred\x1b[0m\nmore", true, "text"],
    [`${"*".repeat(20_001)}\n`, true, "text"],
  ])("renders a prose-named %j with prose %s as %s", (body, prose, kind) => {
    expect(objectView({ message: body }, none, prose).items[0]!.kind).toBe(kind);
  });

  it("treats an unnamed string holding a diff as a diff", () => {
    expect(objectView({ change: `--- a/x\n+++ b/x\n${"y".repeat(160)}` }, none).items[0]!.kind).toBe("diff");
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
    ["\x1b[31mred\x1b[0m\n", true, "text", "\x1b[31mred\x1b[0m\n"],
    ["*".repeat(20_001), true, "text", "*".repeat(20_001)],
  ])("%j with prose %s is one %s section", (raw, prose, kind, text) => {
    expect(outputView(raw, prose)).toEqual({ items: [{ key: kind, label: kind, kind, text }] });
  });
});
