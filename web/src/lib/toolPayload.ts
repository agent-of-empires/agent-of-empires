// How a tool call's input and output are shown: values as a key/value tree,
// long texts as sections rendered by what they hold. Pure, so the cards only lay it out.

import { hasAnsi } from "./ansi";

export type SectionKind = "markdown" | "diff" | "code" | "text";

/** A JSON value laid out for reading: scalars as text, arrays as lists, objects as key/value maps.
 *  `more` stands for the items left out once a level or the whole tree is full. */
export type ValueNode =
  | { t: "text"; s: string; long: boolean }
  | { t: "list"; items: ValueNode[]; inline: boolean }
  | { t: "map"; entries: { key: string; value: ValueNode }[] }
  | { t: "json"; s: string }
  | { t: "more"; n: number };

/** A long text, rendered by what it holds. */
export interface PayloadSection {
  /** The value's name. */
  key: string;
  /** Heading shown above it. */
  label: string;
  kind: SectionKind;
  text: string;
  language?: string;
}

/** Any other value, laid out as a tree. */
export interface PayloadValue {
  key: string;
  label: string;
  kind: "value";
  value: ValueNode;
}

export type PayloadItem = PayloadSection | PayloadValue;

/** Input and output alike: one item per top-level key, in the payload's order.
 *  `list` holds a top-level JSON array, which has no keys to make items of; `json` marks text that parsed as JSON. */
export interface PayloadView {
  items: PayloadItem[];
  list?: ValueNode;
  json?: true;
}

const PROSE_KEYS = new Set([
  "body",
  "comment",
  "description",
  "instructions",
  "markdown",
  "message",
  "notes",
  "plan",
  "prompt",
  "reason",
  "summary",
]);
const DIFF_KEYS = new Set(["diff", "patch"]);
const CODE_KEYS = new Map([
  ["cmd", "bash"],
  ["command", "bash"],
  ["script", "bash"],
  ["sql", "sql"],
]);
const ARGV_KEYS = new Set(["argv", "cmd", "command"]);

const FIELD_MAX = 160;
const PILL_MAX = 40;
const INLINE_LIST_MAX = 120;
const MAX_DEPTH = 8;
const LEVEL_MAX = 100;
const TREE_MAX = 1500;
const MARKDOWN_MAX = 20_000;
const DEEP_JSON_MAX = 2_000;

const isShort = (s: string) => s.length <= FIELD_MAX && !s.includes("\n");

// JSON.parse source text access (ES2025): keeps a number's exact digits where a double would round them.
const RAW_JSON = JSON as typeof JSON & {
  rawJSON?: (text: string) => object;
  isRawJSON?: (value: unknown) => boolean;
};
type Reviver = (key: string, value: unknown, context?: { source?: string }) => unknown;
const keepNumberSource: Reviver = (_key, value, context) =>
  typeof value === "number" && context?.source !== undefined && String(value) !== context.source && RAW_JSON.rawJSON
    ? RAW_JSON.rawJSON(context.source)
    : value;

/** JSON.parse that keeps numbers a double cannot hold exactly as their source text, where the browser supports it.
 *  `JSON.stringify` writes such a number back unchanged. */
export function parseExact(text: string): unknown {
  return JSON.parse(text, keepNumberSource as Parameters<typeof JSON.parse>[1]);
}

const rawSource = (value: unknown): string | null =>
  RAW_JSON.isRawJSON?.(value) ? (value as { rawJSON: string }).rawJSON : null;

export function looksLikeDiff(text: string): boolean {
  if (/^diff --git /m.test(text)) return true;
  const lines = text.split("\n");
  const hunk = lines.some((l) => /^@@ -\d/.test(l));
  const changed = lines.some((l) => /^[+-]/.test(l));
  const headers = lines.some((l) => l.startsWith("--- ")) && lines.some((l) => l.startsWith("+++ "));
  return (hunk && changed) || headers;
}

// Words bash reads as syntax, not a program name, when they come first.
const SHELL_RESERVED = new Set(
  "case coproc do done elif else esac fi for function if in select then time until while".split(" "),
);

/** An argv list as one command line, quoting only the words that need it. */
export function shellJoin(argv: string[]): string {
  return argv
    .map((a, i) => {
      const plain = /^[\w@%+=:,./-]+$/.test(a) && !(i === 0 && (SHELL_RESERVED.has(a) || a.includes("=")));
      return plain ? a : `'${a.replaceAll("'", `'\\''`)}'`;
    })
    .join(" ");
}

/** Builds at most `TREE_MAX` nodes and `LEVEL_MAX` per list or object, so a huge result stays cheap to open. */
export function valueNode(value: unknown, budget = { left: TREE_MAX }): ValueNode {
  return build(value, 0, budget);
}

function build(value: unknown, depth: number, budget: { left: number }): ValueNode {
  budget.left--;
  const raw = rawSource(value);
  if (raw !== null) return { t: "text", s: raw, long: false };
  if (value === null || typeof value !== "object") {
    const s = typeof value === "string" ? value : String(value);
    return { t: "text", s, long: typeof value === "string" && !isShort(value) };
  }
  if (depth >= MAX_DEPTH) {
    const s = JSON.stringify(value, null, 2);
    return { t: "json", s: s.length > DEEP_JSON_MAX ? `${s.slice(0, DEEP_JSON_MAX)}…` : s };
  }
  const pairs: [string, unknown][] = Array.isArray(value)
    ? value.map((v, i) => [String(i), v])
    : Object.entries(value as Record<string, unknown>);
  const kept: { key: string; value: ValueNode }[] = [];
  for (const [key, v] of pairs) {
    if (kept.length >= LEVEL_MAX || budget.left <= 0) break;
    kept.push({ key, value: build(v, depth + 1, budget) });
  }
  const more: ValueNode[] = kept.length < pairs.length ? [{ t: "more", n: pairs.length - kept.length }] : [];
  if (!Array.isArray(value)) {
    return { t: "map", entries: [...kept, ...more.map((m) => ({ key: "…", value: m }))] };
  }
  const items = kept.map((k) => k.value);
  const scalars = items.every((i) => i.t === "text" && !i.long && i.s.length <= PILL_MAX);
  const total = items.reduce((n, i) => n + (i.t === "text" ? i.s.length : 0), 0);
  return { t: "list", items: [...items, ...more], inline: more.length === 0 && scalars && total <= INLINE_LIST_MAX };
}

/** Markdown parsing eats `<tags>`, `[label]: x` lines and indentation, so only text known to be prose gets it,
 *  and only while it is small and free of terminal colours. */
const asMarkdown = (text: string, prose: boolean) => prose && !hasAnsi(text) && text.length <= MARKDOWN_MAX;

function stringSection(key: string, value: string, prose: boolean): PayloadSection {
  const lower = key.toLowerCase();
  if (DIFF_KEYS.has(lower) || looksLikeDiff(value)) return { key, label: key, kind: "diff", text: value };
  const language = CODE_KEYS.get(lower);
  if (language) return { key, label: key, kind: "code", text: value, language };
  if (PROSE_KEYS.has(lower) && asMarkdown(value, prose)) return { key, label: key, kind: "markdown", text: value };
  return { key, label: key, kind: "text", text: value };
}

const isArgv = (key: string, value: unknown): value is string[] =>
  ARGV_KEYS.has(key.toLowerCase()) &&
  Array.isArray(value) &&
  value.length > 0 &&
  value.every((v) => typeof v === "string");

/** `[bash, -c, script]` shows the script itself; quoted into one line it would read as one string. */
function argvSection(key: string, argv: string[]): PayloadSection {
  const [shell, flag, script] = argv;
  if (
    argv.length === 3 &&
    /(^|\/)(ba|da|k|z)?sh$/.test(shell!) &&
    /^-[a-zA-Z]*c$/.test(flag!) &&
    script!.trim() !== ""
  ) {
    return { key, label: `${key} · ${shell} ${flag}`, kind: "code", text: script!, language: "bash" };
  }
  return { key, label: key, kind: "code", text: shellJoin(argv), language: "bash" };
}

/** One item per visible key, in order: a long text as a section, anything else as a value tree.
 *  Items share one node budget and the top level keeps `LEVEL_MAX` of them; the rest becomes a "more" item.
 *  A prose-named key renders as markdown only where the payload's author writes prose (`prose`). */
export function objectView(args: Record<string, unknown>, hide: (key: string) => boolean, prose = true): PayloadView {
  const items: PayloadItem[] = [];
  const budget = { left: TREE_MAX };
  let omitted = 0;
  for (const [key, value] of Object.entries(args)) {
    if (hide(key)) continue;
    if (items.length >= LEVEL_MAX || budget.left <= 0) {
      omitted++;
    } else if (typeof value === "string" && !isShort(value)) {
      budget.left--;
      items.push(stringSection(key, value, prose));
    } else if (isArgv(key, value)) {
      budget.left--;
      items.push(argvSection(key, value));
    } else {
      items.push({ key, label: key, kind: "value", value: valueNode(value, budget) });
    }
  }
  if (omitted > 0) items.push({ key: "…", label: "…", kind: "value", value: { t: "more", n: omitted } });
  return { items };
}

const single = (kind: SectionKind, text: string): PayloadView => ({
  items: [{ key: kind, label: kind, kind, text }],
});

/** A JSON object is laid out like an input; any other text is one section. A diff is coloured; other text,
 *  a JSON field's included, stays plain unless the tool is known to write markdown (`prose`). */
export function outputView(raw: string, prose = false): PayloadView {
  const trimmed = raw.trim();
  if (/^[[{]/.test(trimmed)) {
    try {
      const parsed = parseExact(trimmed);
      if (Array.isArray(parsed)) return { items: [], list: valueNode(parsed), json: true };
      if (parsed !== null && typeof parsed === "object") {
        const view = objectView(parsed as Record<string, unknown>, () => false, prose);
        if (view.items.length > 0) return { ...view, json: true };
      }
    } catch {
      // Not JSON after all; fall through.
    }
  }
  if (looksLikeDiff(trimmed)) return single("diff", raw);
  return asMarkdown(trimmed, prose) ? single("markdown", trimmed) : single("text", raw);
}
