// Turns an agent reply into something worth hearing. Markdown chrome, code,
// tables and links become short cues, and long prose is chunked so a phone can
// speak it without one enormous utterance.

import type { ActivityRow } from "./acpTypes";

const CODE_CUE = "Code omitted.";
const TABLE_CUE = "Table omitted.";
const LINK_CUE = "a link";
const PATH_CUE = "a file path";

/** Inline code naming a path or an identifier too long to read stays a cue. */
function speakableInlineCode(code: string): string {
  const trimmed = code.trim();
  if (!trimmed) return "";
  if (/[\\/]/.test(trimmed) || /^[\w.-]+\.[a-z0-9]{1,5}$/i.test(trimmed) || trimmed.length > 40) {
    return PATH_CUE;
  }
  return trimmed;
}

export function speakableText(markdown: string): string {
  let text = markdown.replace(/\r\n?/g, "\n");

  text = text.replace(/<!--[\s\S]*?-->/g, " ");
  text = text.replace(/```[^\n]*\n[\s\S]*?```/g, ` ${CODE_CUE} `);
  text = text.replace(/```[\s\S]*?```/g, ` ${CODE_CUE} `);
  // A table is a header row plus a delimiter row, then body rows.
  text = text.replace(/(^|\n)[ \t]*\|[^\n]*(?:\n[ \t]*\|[^\n]*)+/g, `$1${TABLE_CUE}`);
  text = text.replace(/<((?:https?|mailto):[^>\s]+)>/g, LINK_CUE);
  text = text.replace(/<\/?[a-zA-Z][^>]*>/g, " ");
  text = text.replace(/!\[[^\]]*\]\([^)]*\)/g, " ");
  text = text.replace(/\[([^\]]*)\]\([^)]*\)/g, "$1");
  text = text.replace(/\[(\^[^\]]*)\]/g, "");
  text = text.replace(/https?:\/\/\S+/g, LINK_CUE);
  text = text.replace(/`([^`]+)`/g, (_match, code: string) => speakableInlineCode(code));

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
  for (const row of tail.slice(start)) {
    if (row.kind !== "message" || !row.text) continue;
    if (reply && row.messageStart) reply += "\n\n";
    reply += row.text;
  }
  return reply.trim() ? reply : null;
}

/** The reply as utterances, or an empty list when nothing is left to say. */
export function spokenReply(markdown: string, maxChars = 280): string[] {
  return splitForSpeech(speakableText(markdown), maxChars);
}
