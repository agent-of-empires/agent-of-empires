// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import {
  LineParseCache,
  ansiToLines,
  clusterSpanAt,
  findCursorCharIndex,
  isHttpUrl,
  lineText,
  linkifyLine,
  linkifyWrappedRuns,
  splitCellRuns,
  splitUrls,
  textWidth,
  wrapLine,
  type WrappedRunCache,
} from "./liveTermLines";

const ZWJ = "\u200D";
const FLAG_US = "\u{1F1FA}\u{1F1F8}";
const FAMILY = `\u{1F468}${ZWJ}\u{1F469}${ZWJ}\u{1F467}`;
const DEV = `\u{1F9D1}${ZWJ}\u{1F4BB}`;
const seg = (text: string, fg?: string) => ({ text, style: fg ? { fg } : {} });
const texts = (rows: ReturnType<typeof wrapLine>) => rows.map((r) => lineText(r));

describe("ansiToLines", () => {
  it.each([
    ["one\ntwo\nthree\n", ["one", "two", "three"]],
    ["prompt\n\n\n", ["prompt", "", ""]],
    ["", [""]],
  ])("splits %j into rows, dropping the capture terminator", (content, expected) => {
    expect(ansiToLines(content).map(lineText)).toEqual(expected);
  });

  it("carries SGR style across newlines", () => {
    const lines = ansiToLines("\x1b[31mred\nstill-red\x1b[0m plain\n");
    expect(lines).toHaveLength(2);
    expect(lines[0]![0]!.style.fg).toBeTruthy();
    expect(lines[1]![0]!.text).toBe("still-red");
    expect(lines[1]![0]!.style.fg).toBe(lines[0]![0]!.style.fg);
    expect(lines[1]![1]!.text).toBe(" plain");
    expect(lines[1]![1]!.style.fg).toBeUndefined();
  });

  it.each([
    ["https://example.com/pull/8", true],
    ["http://localhost:3000", true],
    ["HTTPS://EXAMPLE.COM", true],
    ["javascript:alert(1)", false],
    ["vscode://file/etc/passwd", false],
    ["ssh://host", false],
    ["file:///etc/passwd", false],
    ["mailto:a@b.c", false],
    ["https://example.com/\u001B]8;;x", false],
    ["https://", false],
  ])("isHttpUrl(%j) is %s", (url, expected) => {
    expect(isHttpUrl(url)).toBe(expected);
  });
});

describe("hyperlinks across lines", () => {
  const spanning = "\x1b]8;;https://example.com\x1b\\first\nsecond\x1b]8;;\x1b\\\nplain\n";
  const expected = [
    [{ text: "first", style: {}, url: "https://example.com" }],
    [{ text: "second", style: {}, url: "https://example.com" }],
    [{ text: "plain", style: {} }],
  ];

  it("carries a link target onto each line, with or without the cache", () => {
    expect(ansiToLines(spanning)).toEqual(expected);
    expect(new LineParseCache().lines(spanning)).toEqual(expected);
  });

  it("keys the cache on the open link, not just the style", () => {
    const content = ["same", "\x1b]8;;https://example.com\x1b\\", "same", "\x1b]8;;\x1b\\", "same", ""].join("\n");
    const rows = new LineParseCache().lines(content);
    expect([rows[0], rows[2], rows[4]]).toEqual([
      [{ text: "same", style: {} }],
      [{ text: "same", style: {}, url: "https://example.com" }],
      [{ text: "same", style: {} }],
    ]);
  });
});

describe("wrapLine", () => {
  it.each([
    ["within the limit", [seg("hello world")], 80],
    ["zero cols", [seg("abcdef")], 0],
    ["infinite cols", [seg("abcdef")], Number.POSITIVE_INFINITY],
    ["a mark that fits", [seg("e\u0301x")], 2],
  ])("is the identity %s", (_name, line, cols) => {
    expect(wrapLine(line, cols)).toEqual([line]);
  });

  it("returns one empty row for an empty line", () => {
    expect(wrapLine([], 10)).toEqual([[]]);
  });

  it("keeps a hyperlink target on every wrapped row", () => {
    const url = "https://example.com/long";
    expect(wrapLine([{ text: "aaaabbbb", style: {}, url }], 4)).toEqual([
      [{ text: "aaaa", style: {}, url }],
      [{ text: "bbbb", style: {}, url }],
    ]);
  });

  it("hard-wraps at the column boundary preserving styles", () => {
    const rows = wrapLine([seg("aaaa", "red"), seg("bbbb")], 3);
    expect(texts(rows)).toEqual(["aaa", "abb", "bb"]);
    expect([rows[0]![0]!.style.fg, rows[1]![0]!.style.fg, rows[1]![1]!.style.fg]).toEqual(["red", "red", undefined]);
  });

  it.each([
    ["an emoji surrogate pair", "a\u{1F600}\u{1F600}", 2, ["a", "\u{1F600}", "\u{1F600}"]],
    ["two-cell CJK", "你好世界", 4, ["你好", "世界"]],
    ["CJK that fits in code units", "你好世", 4, ["你好", "世"]],
    ["a combining mark with its base", "e\u0301x", 1, ["e\u0301", "x"]],
  ])("wraps %s whole", (_name, text, cols, expected) => {
    expect(texts(wrapLine([seg(text)], cols))).toEqual(expected);
  });

  it.each([2, 3, 4])("never splits a cluster at %s cols", (cols) => {
    const text = `${DEV}\u{1F44D}`;
    expect(
      wrapLine([seg(text)], cols)
        .flat()
        .map((s) => s.text)
        .join(""),
    ).toBe(text);
  });
});

it.each<[string, number, number | null]>([
  ["hello", 4, 4],
  ["hello", 5, null],
  ["你好", 4, null],
  ["你好世界", 2, 1],
  ["a\u{1F600}", 1, 1],
  ["a\u{1F600}", 2, 1],
  ["e\u0301x", 1, 2],
  [FLAG_US, 0, 0],
  [FLAG_US, 1, 0],
  [FLAG_US, 2, null],
])("findCursorCharIndex(%j, %s) is %s", (text, col, expected) => {
  expect(findCursorCharIndex(text, col)).toBe(expected);
});

it.each([
  ["no links here", [{ text: "no links here", url: null }]],
  ["https://github.com/o/r/pull/1", [{ text: "https://github.com/o/r/pull/1", url: "https://github.com/o/r/pull/1" }]],
  [
    "open http://localhost:3000 now",
    [
      { text: "open ", url: null },
      { text: "http://localhost:3000", url: "http://localhost:3000" },
      { text: " now", url: null },
    ],
  ],
  [
    "see https://example.com/a).",
    [
      { text: "see ", url: null },
      { text: "https://example.com/a", url: "https://example.com/a" },
      { text: ").", url: null },
    ],
  ],
  [
    "https://github.com/o/r를 확인",
    [
      { text: "https://github.com/o/r를", url: "https://github.com/o/r를" },
      { text: " 확인", url: null },
    ],
  ],
  [
    "https://a.com and https://b.com",
    [
      { text: "https://a.com", url: "https://a.com" },
      { text: " and ", url: null },
      { text: "https://b.com", url: "https://b.com" },
    ],
  ],
  ["localhost:3000 is up", [{ text: "localhost:3000 is up", url: null }]],
])("splitUrls(%j)", (text, expected) => {
  expect(splitUrls(text)).toEqual(expected);
});

describe("linkifyLine", () => {
  const URL = "https://github.example.com/trusted-environments/control-plane/issues/1375";
  const links = (rows: ReturnType<typeof wrapLine>) =>
    rows.flatMap((r) => r.filter((s) => s.url).map((s) => [s.text, s.url]));

  it("links a URL split across style segments with the full href", () => {
    const line = linkifyLine([seg("see https://github.example.com/trusted-", "red"), seg("environments/x).")]);
    expect(line.map((s) => [s.text, s.url, s.style.fg])).toEqual([
      ["see ", undefined, "red"],
      ["https://github.example.com/trusted-", "https://github.example.com/trusted-environments/x", "red"],
      ["environments/x", "https://github.example.com/trusted-environments/x", undefined],
      [").", undefined, undefined],
    ]);
  });

  it("keeps the text of a URL that continues from a shorter earlier segment", () => {
    const line = linkifyLine([seg("https://", "red"), seg("example.com/path", "blue")]);
    expect(line.map((s) => [s.text, s.url, s.style.fg])).toEqual([
      ["https://", "https://example.com/path", "red"],
      ["example.com/path", "https://example.com/path", "blue"],
    ]);
    expect(lineText(line)).toBe("https://example.com/path");
  });

  it("keeps the full href on every row after a client-side wrap", () => {
    const rows = wrapLine(linkifyLine([seg(`(${URL}). Per the spec`)]), 40);
    expect(rows.length).toBeGreaterThan(1);
    const found = links(rows);
    expect(new Set(found.map(([, url]) => url))).toEqual(new Set([URL]));
    expect(found.map(([text]) => text).join("")).toBe(URL);
  });

  it("leaves an OSC 8 segment untouched and does not scan across it", () => {
    const osc = { text: "https://label.example", style: {}, url: "https://target.example" };
    const line = [seg("https://a.example/x"), osc, seg("/y https://b.example")];
    expect(linkifyLine(line).map((s) => [s.text, s.url])).toEqual([
      ["https://a.example/x", "https://a.example/x"],
      ["https://label.example", "https://target.example"],
      ["/y ", undefined],
      ["https://b.example", "https://b.example"],
    ]);
  });

  it("does not overwrite a non-http OSC 8 target with a URL in its label", () => {
    const mail = { text: "see https://label.example", style: {}, url: "mailto:a@b.example" };
    const line = [seg("x"), mail, seg("y")];
    expect(linkifyLine(line)).toEqual(line);
  });

  it("returns the line unchanged when it has no URL", () => {
    const line = [seg("plain", "red"), seg(" text")];
    expect(linkifyLine(line)).toBe(line);
  });
});

describe("linkifyWrappedRuns", () => {
  const rows = (...t: string[]) => t.map((x) => [seg(x)]);
  const links = (out: Map<number, ReturnType<typeof linkifyLine>>) =>
    [...out].map(([i, r]) => [i, r.filter((s) => s.url).map((s) => [s.text, s.url])]);

  it("links every row of a soft-wrapped URL to the whole href", () => {
    const out = linkifyWrappedRuns(rows("$ echo", "see https://ex.com/a", "b-c/d", "e tail", "$"), [1, 2]);
    expect(links(out)).toEqual([
      [1, [["https://ex.com/a", "https://ex.com/ab-c/de"]]],
      [2, [["b-c/d", "https://ex.com/ab-c/de"]]],
      [3, [["e", "https://ex.com/ab-c/de"]]],
    ]);
    expect(lineText(out.get(3)!)).toBe("e tail");
  });

  it("keeps a row break the server did not flag", () => {
    // Hyphens are URL characters, so with no width to break at only the flag says the row continues.
    expect(linkifyWrappedRuns(rows("https://ex.com/control", "-plane next"), []).size).toBe(0);
    expect(linkifyWrappedRuns(rows("https://ex.com/control", "-plane next"), undefined).size).toBe(0);
  });

  // Claude Code breaks a plain URL itself, two cells short of a 44-column pane, so no row carries a wrap flag.
  const MEDIUM =
    "https://medium.com/@timferriss/scientific-speed-reading-how-to-read-300-faster-in-20-minutes-55f36e4c2cbd";
  const INPUT_ROWS = [
    "\u276f\u00a0https://medium.com/@timferriss/scientifi",
    "  c-speed-reading-how-to-read-300-faster-i",
    "  n-20-minutes-55f36e4c2cbd",
  ];

  it.each([
    [
      "the prompt being typed",
      ["\u2500".repeat(44), ...INPUT_ROWS, "\u2500".repeat(44)],
      MEDIUM,
      [
        [1, "https://medium.com/@timferriss/scientifi"],
        [2, "c-speed-reading-how-to-read-300-faster-i"],
        [3, "n-20-minutes-55f36e4c2cbd"],
      ],
    ],
    [
      "a reply that runs on after the URL",
      ["\u25cf https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc", "  dddd/end, then more", "$"],
      "https://ex.com/aaaaaaaaaa/bbbbbbbbbb/ccccdddd/end",
      [
        [0, "https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc"],
        [1, "dddd/end"],
      ],
    ],
    [
      "a next row that opens on an accented letter",
      ["\u25cf https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc", "  éclair/x", "$"],
      "https://ex.com/aaaaaaaaaa/bbbbbbbbbb/ccccéclair/x",
      [
        [0, "https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc"],
        [1, "éclair/x"],
      ],
    ],
    [
      "a next row that opens on a CJK character",
      ["\u25cf https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc", "  日本/x", "$"],
      "https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc日本/x",
      [
        [0, "https://ex.com/aaaaaaaaaa/bbbbbbbbbb/cccc"],
        [1, "日本/x"],
      ],
    ],
  ] as const)("links every row of a URL the app broke at the edge: %s", (_name, lines, href, pieces) => {
    const out = linkifyWrappedRuns(rows(...lines), [], undefined, 44);
    expect(links(out).filter(([, l]) => l.length > 0)).toEqual(pieces.map(([i, text]) => [i, [[text, href]]]));
    // Each row keeps its own text, indent included.
    for (const [i] of pieces) expect(lineText(out.get(i)!)).toBe(lines[i]);
  });

  it.each([
    ["a row short of the edge", ["see https://ex.com/aaaa", "  more"]],
    ["a URL that ends at the edge before a blank row", ["https://ex.com/" + "a".repeat(27), ""]],
    ["a next row indented past the URL", ["https://ex.com/" + "a".repeat(27), "    x"]],
    ["an OSC 8 link, which carries its own target", null],
    ["a next row back at the margin, like a shell prompt", ["https://ex.com/" + "a".repeat(27), "$ ls"]],
    ["a second URL", ["  https://ex.com/" + "a".repeat(26), "  https://other.test/path"]],
    ["a border below the URL", ["\u276f\u00a0https://ex.com/" + "a".repeat(26), "  \u2500\u2500\u2500"]],
  ])("keeps an unflagged break: %s", (_name, lines) => {
    const input = lines
      ? rows(...lines)
      : [[{ text: "https://ex.com/" + "a".repeat(27), style: {}, url: "https://ex.com/osc" }], [seg("bbb")]];
    expect(linkifyWrappedRuns(input, [], undefined, 44).size).toBe(0);
  });

  it("keeps a broken row's trailing padding out of the URL", () => {
    const input = [[seg("  https://ex.com/" + "a".repeat(25)), seg("  ", "bg")], [seg("  tail")]];
    const out = linkifyWrappedRuns(input, [], undefined, 44);
    expect(links(out)).toEqual([
      [0, [["https://ex.com/" + "a".repeat(25), "https://ex.com/" + "a".repeat(25) + "tail"]]],
      [1, [["tail", "https://ex.com/" + "a".repeat(25) + "tail"]]],
    ]);
    expect(out.get(0)!.at(-1)).toEqual(seg("  ", "bg"));
  });

  it("keeps styles and empty rows in place across a run", () => {
    const out = linkifyWrappedRuns([[seg("https://ex.com/", "red")], [], [seg("x", "blue")]], [0, 1]);
    expect(out.get(0)).toEqual([{ text: "https://ex.com/", style: { fg: "red" }, url: "https://ex.com/x" }]);
    expect(out.get(1)).toEqual([]);
    expect(out.get(2)).toEqual([{ text: "x", style: { fg: "blue" }, url: "https://ex.com/x" }]);
  });

  it("ignores a flag on the last row", () => {
    expect(linkifyWrappedRuns(rows("a", "https://ex.com/a"), [1]).size).toBe(0);
  });

  it("keeps an unchanged run's rows and refreshes a changed one", () => {
    const cache: WrappedRunCache = new WeakMap();
    const lines = rows("$ echo", "see https://ex.com/a", "b-c/d", "e tail", "$");
    const first = linkifyWrappedRuns(lines, [1, 2], cache);
    // A new frame reuses the parsed arrays of the lines it did not change.
    const same = linkifyWrappedRuns([...lines, [seg("next")]], [1, 2], cache);
    for (const i of [1, 2, 3]) expect(same.get(i)).toBe(first.get(i));

    const edited = linkifyWrappedRuns([lines[0]!, lines[1]!, [seg("b-x/d")], lines[3]!, lines[4]!], [1, 2], cache);
    expect(edited.get(1)).not.toBe(first.get(1));
    expect(links(edited)[0]).toEqual([1, [["https://ex.com/a", "https://ex.com/ab-x/de"]]]);

    const shorter = linkifyWrappedRuns(lines, [1], cache);
    expect(shorter.get(1)).not.toBe(first.get(1));
    expect(links(shorter)).toEqual([
      [1, [["https://ex.com/a", "https://ex.com/ab-c/d"]]],
      [2, [["b-c/d", "https://ex.com/ab-c/d"]]],
    ]);
  });
});

describe("LineParseCache", () => {
  it.each([
    "\x1b[31mred\nstill-red\x1b[0m plain\n",
    "",
    "no-trailing-newline",
    "\x1b[1;38;5;208mbold orange\x1b[0m\nnext\n",
    "a\n\x1b[0m",
    "\x1b[7minverse\x1b[27m\n\x1b[4munder\x1b[24m\n",
  ])("matches ansiToLines for %j, including a repeat frame", (content) => {
    const cache = new LineParseCache();
    expect(cache.lines(content)).toEqual(ansiToLines(content));
    expect(cache.lines(content)).toEqual(ansiToLines(content));
  });

  it("keeps segment-array identity for unchanged and slid lines", () => {
    const cache = new LineParseCache();
    const a = cache.lines("\x1b[32mok\x1b[0m line\nsteady\ntail 1\n");
    const b = cache.lines("\x1b[32mok\x1b[0m line\nsteady\ntail 2\n");
    expect([b[0], b[1]]).toEqual([a[0], a[1]]);
    expect(b[0]).toBe(a[0]);
    expect(b[1]).toBe(a[1]);
    expect(b[2]).not.toBe(a[2]);
    const slid = new LineParseCache();
    const c = slid.lines("alpha\nbeta\ngamma\n");
    const d = slid.lines("beta\ngamma\ndelta\n");
    expect(d[0]).toBe(c[1]);
    expect(d[1]).toBe(c[2]);
  });

  it("does not confuse identical raw lines entered under different SGR state", () => {
    const lines = new LineParseCache().lines("text\n\x1b[31mred\ntext\n");
    expect(lines[0]![0]!.style.fg).toBeUndefined();
    expect(lines[2]![0]!.style.fg).toBeTruthy();
  });

  it("evicts entries unused for two frames", () => {
    const cache = new LineParseCache();
    const a = cache.lines("gone\n");
    cache.lines("other\n");
    cache.lines("another\n");
    const b = cache.lines("gone\n");
    expect(b[0]).toEqual(a[0]);
    expect(b[0]).not.toBe(a[0]);
  });
});

describe("cell runs and widths", () => {
  it("keeps printable ASCII as flow and coalesces non-ASCII stretches", () => {
    const runs = splitCellRuns("$ ok 한글 ⠋⠙ \u{E0B0}");
    expect(runs.map((r) => r.fixed)).toEqual([false, true, false, true, false, true]);
    expect(runs.filter((r) => r.fixed).map((r) => [r.text, r.cells])).toEqual([
      ["한글", 4],
      ["⠋⠙", 2],
      ["\u{E0B0}", 1],
    ]);
  });

  it.each([
    ["$ ls --color", { text: "$ ls --color", cells: 12, fixed: false }],
    ["سلام", { text: "سلام", cells: 4, fixed: true }],
    [FLAG_US, { text: FLAG_US, cells: 2, fixed: true }],
    ["\u{1F44D}\u{1F3FB}", { text: "\u{1F44D}\u{1F3FB}", cells: 2, fixed: true }],
    [DEV, { text: DEV, cells: 2, fixed: true }],
    ["#\uFE0F\u20E3", { text: "#\uFE0F\u20E3", cells: 2, fixed: false }],
  ])("keeps %j as one run", (text, run) => {
    expect(splitCellRuns(text)).toEqual([run]);
  });

  it.each<[string, number]>([
    ["⚠\uFE0F", 2],
    [FLAG_US, 2],
    [FAMILY, 2],
    ["\u{1F44D}\u{1F3FB}", 2],
    ["\u{1F600}", 2],
    ["\u{1F1EB}", 1],
    ["한", 2],
    ["⠋", 1],
    ["\u{E0B0}", 1],
    ["e\u0301", 1],
    ["\u{1F600}\u{1F3FB}", 4],
    ["漢\u{1F3FB}", 4],
    ["⠋\u{1F3FB}", 3],
    ["a\u{1F3FB}", 3],
    ["\u{1F3FB}", 2],
    ["\uFE0F", 0],
    [ZWJ, 0],
    [`a${ZWJ}b`, 2],
    ["\u20E3", 0],
    ["1\u20E3", 1],
    ["#\uFE0F\u20E3", 2],
  ])("textWidth(%j) matches tmux: %s", (input, expected) => {
    expect(textWidth(input)).toBe(expected);
  });

  it.each([
    "$ ready",
    "가각ᅟ⠋⠙",
    "\u{E0B0}\u{E0B2} powerline",
    "e\u0301glue",
    `${FLAG_US} flag`,
    "arabic 漢\u0301 glue",
    "warn ⚠\uFE0F end",
  ])("runs of %j cover the text and sum to its width", (line) => {
    const runs = splitCellRuns(line);
    expect(runs.reduce((n, r) => n + r.cells, 0)).toBe(textWidth(line));
    expect(runs.map((r) => r.text).join("")).toBe(line);
  });
});

it.each<[string, number, [number, number]]>([
  ["한글", 1, [1, 2]],
  [FLAG_US, 1, [0, 2]],
  ["\u{1F1E9}\u{1F1EA}\u{1F3FB}", 1, [0, 2]],
  ["\u{1F44D}\u{1F3FB}", 0, [0, 2]],
  [`a\u{1F468}${ZWJ}\u{1F469}${ZWJ}\u{1F466}b`, 1, [1, 6]],
  [`a\u{1F468}${ZWJ}\u{1F469}${ZWJ}\u{1F466}b`, 6, [6, 7]],
  [`${FLAG_US}\u{1F1E9}\u{1F1EA}`, 2, [2, 4]],
])("clusterSpanAt(%j, %s) is %o", (text, index, expected) => {
  expect(clusterSpanAt(text, index)).toEqual(expected);
});
