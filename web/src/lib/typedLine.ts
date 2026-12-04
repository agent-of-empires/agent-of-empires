import { characterBoundaries } from "./hiddenInputDiff";

/** What the phone typing bar shows: the text sent to the pane since the line was last submitted or rewritten. */
export interface TypedLine {
  /** Sent text; a paste may add line breaks. */
  text: string;
  /** An IME composition not yet committed, so not yet sent. */
  composing: string;
  /** The pane is at a password prompt: nothing typed is kept, and the bar says so instead. */
  masked: boolean;
}

export type TypedLineEvent =
  /** The hidden input's diff, as the pane received it. */
  | { type: "edit"; deleted: number; data: string }
  | { type: "paste"; text: string }
  | { type: "composing"; text: string }
  /** Submitted, or rewritten by a key whose effect on the line can't be known (Esc, arrows, Tab, Ctrl chords). */
  | { type: "clear" }
  /** A password prompt appeared or went away; either way the line starts over. */
  | { type: "mask"; on: boolean };

export const EMPTY_TYPED_LINE: TypedLine = { text: "", composing: "", masked: false };

const isRegionalIndicator = (cp: number | undefined) => cp !== undefined && cp >= 0x1f1e6 && cp <= 0x1f1ff;

/** Flags pair regional indicators from the start of their run, so a window starting inside one would re-pair them. */
function regionalIndicatorRunStart(text: string, at: number): number {
  if (at > 0 && at < text.length && isRegionalIndicator(text.codePointAt(at - 1)) && text.charCodeAt(at) >= 0xdc00)
    at -= 1;
  while (at >= 2 && isRegionalIndicator(text.codePointAt(at - 2))) at -= 2;
  return at;
}

/** Drops the last `count` characters as the hidden input counts them (grapheme clusters), segmenting only the tail
 *  so a long paste isn't re-split on every keystroke. A window's first boundary may fall inside a cluster, so it is
 *  never used as a cut unless the window reaches the start. */
export function dropCharacters(text: string, count: number): string {
  if (count <= 0) return text;
  for (let size = Math.min(text.length, count * 8 + 16); ; size = Math.min(text.length, size * 2)) {
    const start = regionalIndicatorRunStart(text, text.length - size);
    const bounds = [...characterBoundaries(text.slice(start))].sort((a, b) => a - b);
    const keep = bounds.length - 1 - count;
    if (start === 0) return keep <= 0 ? "" : text.slice(0, bounds[keep]!);
    if (keep >= 1) return text.slice(0, start + bounds[keep]!);
  }
}

export function typedLineReducer(line: TypedLine, event: TypedLineEvent): TypedLine {
  switch (event.type) {
    case "edit":
      // Text typed before the buffer last cleared is gone already, so deleting past the start stops there.
      return line.masked
        ? line
        : { ...line, text: dropCharacters(line.text, event.deleted) + event.data, composing: "" };
    case "paste":
      return line.masked ? line : { ...line, text: line.text + event.text.replace(/\r\n?/g, "\n"), composing: "" };
    case "composing":
      return line.masked || line.composing === event.text ? line : { ...line, composing: event.text };
    case "clear":
      return line.text || line.composing ? { ...EMPTY_TYPED_LINE, masked: line.masked } : line;
    case "mask":
      return line.masked === event.on && !line.text && !line.composing
        ? line
        : { ...EMPTY_TYPED_LINE, masked: event.on };
  }
}

/** One line for the bar: a multi-line paste shows as its line count and its last line. */
export function typedLineDisplay({ text, composing }: TypedLine): string {
  const last = text.lastIndexOf("\n");
  if (last < 0) return text + composing;
  let lines = 1;
  for (let i = text.indexOf("\n"); i !== -1; i = text.indexOf("\n", i + 1)) lines++;
  return `${lines} lines · ${text.slice(last + 1)}${composing}`;
}

/** A key bar or other out-of-band send: Backspaces then printable text edit the line; anything else rewrites it. */
export function typedLineEventForKeys(data: string): TypedLineEvent {
  const deleted = /^\x7f*/.exec(data)![0].length;
  const rest = data.slice(deleted);
  // eslint-disable-next-line no-control-regex
  return /[\x00-\x1f\x7f]/.test(rest) ? { type: "clear" } : { type: "edit", deleted, data: rest };
}
