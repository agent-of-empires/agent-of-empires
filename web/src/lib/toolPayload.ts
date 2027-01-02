// How a tool call's input and output are shown: one item per field at every depth, long texts as sections
// rendered by what they hold. Pure, so the cards only lay it out.

import { hasAnsi } from "./ansi";

export type SectionKind = "markdown" | "diff" | "code" | "text";

/** A plain value: a scalar as text, a list of scalars as a list, anything past the depth limit as JSON.
 *  `more` stands for the items left out once a level or the whole payload is full. */
export type ValueNode =
  | { t: "text"; s: string; long: boolean }
  | { t: "list"; items: ValueNode[]; inline: boolean }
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

/** A plain value. */
export interface PayloadValue {
  key: string;
  label: string;
  kind: "value";
  value: ValueNode;
}

/** A run of consecutive plain values, shown together as one key/value table. Keyed by its first value. */
export interface PayloadFields {
  key: string;
  kind: "fields";
  entries: PayloadValue[];
}

/** An object, or a list holding more than plain values, laid out like the payload itself. List entries are
 *  keyed by their index. */
export interface PayloadGroup {
  key: string;
  label: string;
  kind: "group";
  items: PayloadItem[];
}

export type PayloadItem = PayloadSection | PayloadFields | PayloadGroup;

/** Input and output alike: items in the payload's order, plain values grouped into tables between the rest.
 *  `list` holds a top-level array of plain values, which has no keys to make items of; `json` marks text that
 *  parsed as JSON. */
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

// Only a complete hunk can own a line that looks like a closing fence.
function completeHunkEnd(text: string, start: number, before: number, after: number): number | undefined {
  while (start < text.length && (before > 0 || after > 0)) {
    const prefix = text[start];
    if (prefix === " " && before > 0 && after > 0) {
      before--;
      after--;
    } else if (prefix === "-" && before > 0) {
      before--;
    } else if (prefix === "+" && after > 0) {
      after--;
    } else if (!text.startsWith("\\ No newline at end of file", start)) {
      break;
    }
    const end = text.indexOf("\n", start);
    start = end < 0 ? text.length : end + 1;
  }
  return before === 0 && after === 0 ? start : undefined;
}

function hasUnfencedPatch(text: string): boolean {
  const mail = /^From (?:[\da-f]{40}|[\da-f]{64}) Mon Sep 17 00:00:00 2001\r?\n/.test(text);
  const patchBody =
    /\r?\n(?:index [\da-f]+\.\.[\da-f]+\b|(?:old mode|new file mode|deleted file mode|similarity index|dissimilarity index) |--- [^\r\n]*\r?\n\+\+\+ )/y;
  const hunkHeader = /@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@[^\r\n]*\r?\n/y;

  // Git indents commit messages four spaces. Markdown fences allow at most three.
  const markers = /^(?: {0,3}(`{3,}|~{3,})([^\r\n]*)|diff --(?:git|cc|combined) [^\r\n]*|--- [^\n]*\n\+\+\+ |@@ -\d)/gm;
  let fence = "";
  let mailPatch = false;
  let inHunkUntil = 0;
  for (const match of text.matchAll(markers)) {
    if (match.index < inHunkUntil) continue;
    const [marker, delimiter, info = ""] = match;
    if (!delimiter) {
      if (!fence) return true;
      if (mail && !mailPatch && marker.startsWith("diff --git ")) {
        patchBody.lastIndex = match.index + marker.length;
        mailPatch = patchBody.test(text);
      } else if (mailPatch && marker.startsWith("@@ ")) {
        hunkHeader.lastIndex = match.index;
        const hunk = hunkHeader.exec(text);
        if (hunk) {
          inHunkUntil = completeHunkEnd(text, hunkHeader.lastIndex, Number(hunk[1] ?? 1), Number(hunk[2] ?? 1)) ?? 0;
        }
      }
    } else if (!fence) {
      fence = delimiter;
    } else if (delimiter.startsWith(fence) && !info.trim()) {
      fence = "";
      mailPatch = false;
    }
  }
  // A candidate in a closed example does not count. A commit-message fence can be left open.
  return mailPatch;
}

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

// A parsed big number is an object holding its source text, but reads as the number it is.
const isScalar = (v: unknown) => v === null || typeof v !== "object" || rawSource(v) !== null;
const isPlain = (v: unknown) => isScalar(v) && !(typeof v === "string" && !isShort(v));

/** Whether a value gets one item per field, as the payload does: a non-empty object, or a list holding more than
 *  plain values. */
const hasFields = (v: unknown): v is object =>
  !isScalar(v) &&
  (Array.isArray(v) ? v.length > 0 && !v.every(isPlain) : Object.keys(v as Record<string, unknown>).length > 0);

const fieldsOf = (v: object): [string, unknown][] =>
  Array.isArray(v) ? v.map((x, i) => [String(i), x]) : Object.entries(v as Record<string, unknown>);

/** A plain value; a list keeps at most `LEVEL_MAX` items, and the shared budget caps the whole payload. */
export function valueNode(value: unknown, budget = { left: TREE_MAX }): ValueNode {
  budget.left--;
  const raw = rawSource(value);
  if (raw !== null) return { t: "text", s: raw, long: false };
  if (value === null || typeof value !== "object") {
    const s = typeof value === "string" ? value : String(value);
    return { t: "text", s, long: typeof value === "string" && !isShort(value) };
  }
  if (Array.isArray(value) && value.every(isPlain)) {
    const items: ValueNode[] = [];
    for (const v of value) {
      if (items.length >= LEVEL_MAX || budget.left <= 0) break;
      items.push(valueNode(v, budget));
    }
    const omitted = value.length - items.length;
    const pills = items.every((i) => i.t === "text" && i.s.length <= PILL_MAX);
    const total = items.reduce((n, i) => n + (i.t === "text" ? i.s.length : 0), 0);
    const more: ValueNode[] = omitted > 0 ? [{ t: "more", n: omitted }] : [];
    return { t: "list", items: [...items, ...more], inline: omitted === 0 && pills && total <= INLINE_LIST_MAX };
  }
  const s = JSON.stringify(value, null, 2);
  return { t: "json", s: s.length > DEEP_JSON_MAX ? `${s.slice(0, DEEP_JSON_MAX)}…` : s };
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

/** The fields in order, the same way at every depth: a long text or argv list as a section, an object as a
 *  group of its own items, and each run of other values as one table. All levels share one node budget and
 *  each keeps `LEVEL_MAX` fields; the rest becomes a "more" row. Past `MAX_DEPTH` a value shows as JSON. */
function fieldItems(fields: [string, unknown][], depth: number, budget: { left: number }, prose: boolean) {
  const items: PayloadItem[] = [];
  const add = (item: PayloadItem | PayloadValue) => {
    const last = items.at(-1);
    if (item.kind !== "value") items.push(item);
    else if (last?.kind === "fields") last.entries.push(item);
    else items.push({ key: item.key, kind: "fields", entries: [item] });
  };
  let kept = 0;
  for (const [key, value] of fields) {
    if (kept >= LEVEL_MAX || budget.left <= 0) break;
    add(fieldItem(key, value, depth, budget, prose));
    kept++;
  }
  if (kept < fields.length) add({ key: "…", label: "…", kind: "value", value: { t: "more", n: fields.length - kept } });
  return items;
}

function fieldItem(
  key: string,
  value: unknown,
  depth: number,
  budget: { left: number },
  prose: boolean,
): PayloadItem | PayloadValue {
  if (typeof value === "string" && !isShort(value)) {
    budget.left--;
    return stringSection(key, value, prose);
  }
  if (isArgv(key, value)) {
    budget.left--;
    return argvSection(key, value);
  }
  if (depth + 1 < MAX_DEPTH && hasFields(value)) {
    budget.left--;
    return { key, label: key, kind: "group", items: fieldItems(fieldsOf(value), depth + 1, budget, prose) };
  }
  return { key, label: key, kind: "value", value: valueNode(value, budget) };
}

/** The payload's items; hidden keys are left out. A prose-named key renders as markdown only where the payload's
 *  author writes prose (`prose`). */
export function objectView(args: Record<string, unknown>, hide: (key: string) => boolean, prose = true): PayloadView {
  const fields = Object.entries(args).filter(([key]) => !hide(key));
  return { items: fieldItems(fields, 0, { left: TREE_MAX }, prose) };
}

const single = (kind: SectionKind, text: string): PayloadView => ({
  items: [{ key: kind, label: kind, kind, text }],
});

/** A JSON object is laid out like an input, a JSON list by its entries; any other text is one section. A diff is
 *  coloured; other text, a JSON field's included, stays plain unless the tool is known to write markdown
 *  (`prose`). */
export function outputView(raw: string, prose = false): PayloadView {
  const trimmed = raw.trim();
  if (/^[[{]/.test(trimmed)) {
    try {
      const parsed = parseExact(trimmed);
      if (Array.isArray(parsed)) {
        if (!hasFields(parsed)) return { items: [], list: valueNode(parsed), json: true };
        return { items: fieldItems(fieldsOf(parsed), 0, { left: TREE_MAX }, prose), json: true };
      }
      if (parsed !== null && typeof parsed === "object") {
        const view = objectView(parsed as Record<string, unknown>, () => false, prose);
        if (view.items.length > 0) return { ...view, json: true };
      }
    } catch {
      // Not JSON after all; fall through.
    }
  }
  if (looksLikeDiff(trimmed) && (!prose || hasUnfencedPatch(trimmed))) {
    return single("diff", raw);
  }
  return asMarkdown(trimmed, prose) ? single("markdown", trimmed) : single("text", raw);
}
