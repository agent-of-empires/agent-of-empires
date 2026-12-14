// Turns an agent reply into something worth hearing. Markdown chrome, code,
// tables and links become short cues, and long prose is chunked so a phone can
// speak it without one enormous utterance.

import type { ActivityRow } from "./acpTypes";

const CODE_CUE = "Code omitted.";
const TABLE_CUE = "Table omitted.";
const LINK_CUE = "a link";
const PATH_CUE = "a file path";
const HOLD_START = "\uE000";
const HOLD_END = "\uE001";

/** Inline code naming a path or an identifier too long to read stays a cue. */
function speakableInlineCode(code: string): string {
  const trimmed = code.trim();
  if (!trimmed) return "";
  if (/[\\/]/.test(trimmed) || /^[\w.-]+\.[a-z0-9]{1,5}$/i.test(trimmed) || trimmed.length > 40) {
    return PATH_CUE;
  }
  return trimmed;
}

/** Drops a blockquote marker or a list bullet, so a fence inside one is still a fence. */
function stripContainer(line: string): string {
  return line.replace(/^[ \t]*(?:>[ \t]?)*[ \t]*(?:(?:[-*+]|\d+[.)])[ \t]+)?/, "");
}

/** A fence's content inside a blockquote carries one `>` per level. */
function stripQuote(line: string): string {
  return line.replace(/^[ \t]*(?:>[ \t]?)+/, "");
}

function quoteDepth(line: string): number {
  return (line.match(/^[ \t]*(?:>[ \t]?)*/)?.[0].match(/>/g) ?? []).length;
}

/** Drops up to `limit` leading spaces or tabs. */
function stripIndent(line: string, limit: number): string {
  let i = 0;
  while (i < limit && (line[i] === " " || line[i] === "\t")) i += 1;
  return line.slice(i);
}

/** Leading spaces or tabs, counted in characters as `stripIndent` removes them. */
function lineIndent(line: string): number {
  let i = 0;
  while (line[i] === " " || line[i] === "\t") i += 1;
  return i;
}

/** The columns a container puts before a fence: a list marker's content column, or the
 *  indentation an enclosing item adds past the three spaces a fence may carry itself. */
function containerIndent(line: string): number {
  const marker = /^([ \t]*)(?:[-*+]|\d+[.)])([ \t]+)/.exec(stripQuote(line));
  return Math.max(marker ? marker[0].length : 0, Math.max(0, lineIndent(line) - 3));
}

/** Fenced code becomes one cue, whether it is at the top level or inside a container. */
function omitFences(text: string): string {
  const kept: string[] = [];
  // `quote` is how deep the opener sat, so the fence ends with its blockquote.
  // `container` is the indentation a container puts before the fence, which its closer
  // shares; the three spaces a fence may carry on its own are not part of it, so a line
  // indented past them stays code instead of closing the fence.
  let open: { char: string; length: number; quote: number; container: number } | null = null;
  for (const line of text.split("\n")) {
    // Prose outside the blockquote that opened the fence is not code.
    if (open && quoteDepth(line) < open.quote && line.trim()) open = null;
    let body: string;
    if (!open) body = stripContainer(line);
    else if (open.quote > 0) body = stripQuote(line);
    // A top-level fence keeps a `>` marker: `> ``` ` is content, not a closer. Its
    // closer sits at the opener's container indentation, plus up to three spaces.
    else body = stripIndent(line, open.container + 3);
    body = body.trimEnd();
    const run = /^(`{3,}|~{3,})/.exec(body)?.[1];
    if (open) {
      // A closing fence is the same character, at least as long as its opener.
      if (run && run[0] === open.char && run.length >= open.length && body === run) open = null;
      continue;
    }
    if (run) {
      open = {
        char: run[0] ?? "`",
        length: run.length,
        quote: quoteDepth(line),
        container: containerIndent(line),
      };
      kept.push(CODE_CUE);
      continue;
    }
    kept.push(line);
  }
  return kept.join("\n");
}

/** Cells of a table delimiter row such as `--- | :---:` or with outer pipes. */
function isTableDelimiter(line: string): boolean {
  const cells = line.trim().replace(/^\|/, "").replace(/\|$/, "").split("|");
  return cells.length > 1 && cells.every((cell) => /^[ \t]*:?-+:?[ \t]*$/.test(cell));
}

/** A header row plus a delimiter row is a table, pipes on the outside or not. */
function omitTables(text: string): string {
  const lines = text.split("\n");
  const kept: string[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const header = lines[i] ?? "";
    if (!header.includes("|") || !isTableDelimiter(lines[i + 1] ?? "")) {
      kept.push(header);
      continue;
    }
    kept.push(TABLE_CUE);
    i += 1;
    while (i + 1 < lines.length && (lines[i + 1] ?? "").includes("|")) i += 1;
  }
  return kept.join("\n");
}

export function speakableText(markdown: string): string {
  let text = markdown.replace(/\r\n?/g, "\n");

  text = text.replace(/<!--[\s\S]*?-->/g, " ");
  text = omitFences(text);
  text = omitTables(text);
  // Inline code is set aside first: `Vec<String>` must not read as an HTML tag.
  // The markers are private-use characters, so no Markdown pass can match them.
  const heldCode: string[] = [];
  text = text.replace(/`([^`]+)`/g, (_match, code: string) => {
    heldCode.push(speakableInlineCode(code));
    return `${HOLD_START}${heldCode.length - 1}${HOLD_END}`;
  });
  text = text.replace(/<((?:https?|mailto):[^>\s]+)>/g, LINK_CUE);
  text = text.replace(/<\/?[a-zA-Z][^>]*>/g, " ");
  text = text.replace(/!\[[^\]]*\]\([^)]*\)/g, " ");
  text = text.replace(/\[([^\]]*)\]\([^)]*\)/g, "$1");
  text = text.replace(/\[(\^[^\]]*)\]/g, "");
  text = text.replace(/https?:\/\/\S+/g, LINK_CUE);

  text = text.replace(/^[ \t]{0,3}#{1,6}[ \t]+/gm, "");
  text = text.replace(/^[ \t]*>[ \t]?/gm, "");
  text = text.replace(/^[ \t]*[-*+][ \t]+\[[ xX]\][ \t]+/gm, "");
  text = text.replace(/^[ \t]*([-*+]|\d+[.)])[ \t]+/gm, "");
  text = text.replace(/^[ \t]*([-*_])\1{2,}[ \t]*$/gm, "");
  text = text.replace(/^[ \t]*=+[ \t]*$/gm, "");

  text = text.replace(/\*\*|__|~~/g, "");
  text = text.replace(/\*([^*\n]+)\*/g, "$1");
  text = text.replace(/(^|\s)_([^_\n]+)_(?=\s|$)/g, "$1$2");
  text = text.replace(/\\([\\`*_{}[\]()#+\-.!>~|])/g, "$1");
  text = text.replace(/\uE000(\d+)\uE001/g, (_match, index: string) => heldCode[Number(index)] ?? "");

  // A removed block or a wrapped list item is a pause, not a new paragraph.
  text = text.replace(/[ \t]+/g, " ");
  text = text.replace(/ *\n */g, "\n");
  text = text.replace(/\n{2,}/g, "\u2029");
  text = text.replace(/\n/g, " ");
  text = text.replace(/\u2029/g, "\n\n");
  return text.trim();
}

function hardSplit(sentence: string, maxChars: number): string[] {
  const pieces: string[] = [];
  let rest = sentence;
  while (rest.length > maxChars) {
    const cut = rest.lastIndexOf(" ", maxChars);
    // No space to break on: cut mid-word rather than emit an oversized chunk.
    const at = cut > 0 ? cut : maxChars;
    pieces.push(rest.slice(0, at).trim());
    rest = rest.slice(at).trim();
  }
  if (rest) pieces.push(rest);
  return pieces;
}

/** Paragraphs first, then sentences, packed up to `maxChars` per utterance. */
export function splitForSpeech(text: string, maxChars = 280): string[] {
  const chunks: string[] = [];
  for (const paragraph of text.split(/\n{2,}/)) {
    const trimmed = paragraph.trim();
    if (!trimmed) continue;
    const sentences = trimmed.split(/(?<=[.!?])\s+/).filter((s) => s.trim().length > 0);
    let current = "";
    for (const sentence of sentences.flatMap((s) => hardSplit(s, maxChars))) {
      if (!current) current = sentence;
      else if (current.length + 1 + sentence.length <= maxChars) current += ` ${sentence}`;
      else {
        chunks.push(current);
        current = sentence;
      }
    }
    if (current) chunks.push(current);
  }
  return chunks;
}

/** The text an agent wrote in the turn that starts at `sinceIndex`. */
export function latestAgentReply(activity: ActivityRow[], sinceIndex = 0): string | null {
  const tail = activity.slice(Math.max(0, sinceIndex));
  let start = 0;
  for (let i = tail.length - 1; i >= 0; i -= 1) {
    if (tail[i]?.kind === "user_prompt") {
      start = i + 1;
      break;
    }
  }
  let reply = "";
  let pendingBreak = false;
  for (const row of tail.slice(start)) {
    if (row.kind !== "message") continue;
    // An opener with no text still separates the chunk that follows it.
    if (row.messageStart) pendingBreak = true;
    if (!row.text) continue;
    if (reply && pendingBreak) reply += "\n\n";
    pendingBreak = false;
    reply += row.text;
  }
  return reply.trim() ? reply : null;
}

/** Index of the user prompt carrying `promptId` at or after `fromIndex`, once it lands. */
export function sentPromptIndex(activity: ActivityRow[], fromIndex: number, promptId: string): number | null {
  const id = promptId.trim();
  if (!id) return null;
  for (let i = Math.max(0, fromIndex); i < activity.length; i += 1) {
    const row = activity[i];
    if (row?.kind !== "user_prompt") continue;
    // A drain folds queued rows into one prompt, which carries their ids here.
    if (row.id === id || (row.mergedPromptIds ?? []).includes(id)) return i;
  }
  return null;
}

/** The reply as utterances, or an empty list when nothing is left to say. */
export function spokenReply(markdown: string, maxChars = 280): string[] {
  return splitForSpeech(speakableText(markdown), maxChars);
}
