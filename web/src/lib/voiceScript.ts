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

interface LineBlock {
  /** Blockquote depth the line sits in. */
  quote: number;
  /** The line after its blockquote markers. */
  rest: string;
  /** Columns the line's container puts before its content: a list marker's content
   *  column, or the indentation an enclosing item adds past the three spaces a fence
   *  may carry on its own. */
  container: number;
  /** The line's content, after its blockquote markers and any list marker. */
  content: string;
}

function lineBlock(line: string): LineBlock {
  const quote = (line.match(/^[ \t]*(?:>[ \t]?)*/)?.[0].match(/>/g) ?? []).length;
  const rest = line.replace(/^[ \t]*(?:>[ \t]?)+/, "");
  const marker = /^([ \t]*)(?:[-*+]|\d+[.)])([ \t]+)/.exec(rest);
  if (marker) return { quote, rest, container: marker[0].length, content: rest.slice(marker[0].length) };
  const indent = lineIndent(rest);
  // The three spaces a fence may carry are its own, not its container's.
  return { quote, rest, container: indent > 3 ? indent : 0, content: stripIndent(rest, indent) };
}

/** Drops HTML comments, keeping a marker inside a fence literal: `<!--` in code must not
 *  swallow the closing fence and the prose after it. */
function stripComments(line: string, inComment: { value: boolean }): string {
  let rest = line;
  for (;;) {
    if (inComment.value) {
      const end = rest.indexOf("-->");
      if (end < 0) return "";
      rest = rest.slice(end + 3);
      inComment.value = false;
      continue;
    }
    const start = rest.indexOf("<!--");
    if (start < 0) return rest;
    const end = rest.indexOf("-->", start + 4);
    if (end < 0) {
      inComment.value = true;
      return rest.slice(0, start);
    }
    rest = `${rest.slice(0, start)} ${rest.slice(end + 3)}`;
  }
}

/** Fenced code becomes one cue, whether it is at the top level or inside a blockquote or a
 *  list, and wherever that container ends the fence ends with it. */
function omitFences(text: string): string {
  const lines = text.split("\n");
  const kept: string[] = [];
  const inComment = { value: false };
  // `quote` is how deep the opener sat, so the fence ends with its blockquote. `container`
  // is the indentation its container puts before it, which a closer shares; the three
  // spaces a fence may carry on its own are not part of it.
  let open: { char: string; length: number; quote: number; container: number } | null = null;
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i] ?? "";
    const block = lineBlock(line);
    if (!open) {
      const plain = stripComments(line, inComment);
      const body = lineBlock(plain);
      const run = /^(`{3,}|~{3,})/.exec(body.content.trimEnd())?.[1];
      if (run) {
        open = { char: run[0] ?? "`", length: run.length, quote: body.quote, container: body.container };
        kept.push(CODE_CUE);
        continue;
      }
      kept.push(plain);
      continue;
    }
    if (line.trim() && block.quote < open.quote) {
      // Prose outside the blockquote that opened the fence is not code.
      open = null;
      i -= 1;
      continue;
    }
    if (block.quote > open.quote) continue;
    const indent = lineIndent(block.rest);
    const body = stripIndent(block.rest, open.container + 3).trimEnd();
    const run = /^(`{3,}|~{3,})/.exec(body)?.[1];
    // A closing fence is the same character, at least as long as its opener, and sits
    // within three spaces of the container the opener named.
    if (run && run[0] === open.char && run.length >= open.length && body === run) {
      open = null;
      continue;
    }
    if (line.trim() && indent < open.container) {
      // A line that left the list item is prose, not code.
      open = null;
      i -= 1;
    }
  }
  return kept.join("\n");
}

/** Cells of a table row, outer pipes optional. */
function tableCells(line: string): string[] {
  return line.trim().replace(/^\|/, "").replace(/\|$/, "").split("|");
}

/** The table's column count at `headerAt`, or null when the lines are not a table. */
function tableWidth(lines: string[], headerAt: number): number | null {
  const header = lines[headerAt] ?? "";
  const delimiter = lines[headerAt + 1] ?? "";
  if (!header.includes("|") || !delimiter.includes("|")) return null;
  const cells = tableCells(delimiter);
  if (!cells.every((cell) => /^[ \t]*:?-+:?[ \t]*$/.test(cell))) return null;
  // The rendered table has one column per header cell, so the delimiter must match it.
  return cells.length === tableCells(header).length ? cells.length : null;
}

/** A header row plus a delimiter row of the same width is a table, pipes on the outside or not. */
function omitTables(text: string): string {
  const lines = text.split("\n");
  const kept: string[] = [];
  for (let i = 0; i < lines.length; i += 1) {
    const header = lines[i] ?? "";
    if (tableWidth(lines, i) === null) {
      kept.push(header);
      continue;
    }
    kept.push(TABLE_CUE);
    i += 1;
    // Rows run until a blank line or a line with no cell; neither belongs to the table.
    while (i + 1 < lines.length && (lines[i + 1] ?? "").includes("|") && (lines[i + 1] ?? "").trim()) {
      i += 1;
    }
  }
  return kept.join("\n");
}

export function speakableText(markdown: string): string {
  let text = markdown.replace(/\r\n?/g, "\n");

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

/** Agent prose from `rows`, with an empty message opener still separating paragraphs. */
function proseFrom(rows: ActivityRow[]): string | null {
  let reply = "";
  let pendingBreak = false;
  for (const row of rows) {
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

export interface PromptTurn {
  /** Index of the prompt row the Daemon filed this command under. */
  index: number;
  /** Index of the first row of a later turn, or the row count when none is on screen. */
  end: number;
  /** What the agent said in this turn, or null when it said nothing. */
  reply: string | null;
}

/** The turn a prompt starts, read from the rows as they stand now. Resolved by id on every
 *  call: replay can renumber the transcript, so a saved index would read another turn. */
export function promptTurn(
  activity: ActivityRow[],
  promptId: string,
  /** Prompts that steered this turn instead of starting another. */
  sameTurnIds: ReadonlySet<string> = new Set(),
): PromptTurn | null {
  const id = promptId.trim();
  if (!id) return null;
  const index = activity.findIndex(
    (row) => row.kind === "user_prompt" && (row.id === id || (row.mergedPromptIds ?? []).includes(id)),
  );
  if (index < 0) return null;
  let end = activity.length;
  for (let i = index + 1; i < activity.length; i += 1) {
    const row = activity[i];
    if (row?.kind !== "user_prompt") continue;
    const ids = [row.id, ...(row.mergedPromptIds ?? [])];
    if (ids.some((other) => other === id || sameTurnIds.has(other))) continue;
    end = i;
    break;
  }
  return { index, end, reply: proseFrom(activity.slice(index + 1, end)) };
}

/** The reply as utterances, or an empty list when nothing is left to say. */
export function spokenReply(markdown: string, maxChars = 280): string[] {
  return splitForSpeech(speakableText(markdown), maxChars);
}
