/** What the phone typing bar shows: the text sent to the pane since the line was last submitted or rewritten. */
export interface TypedLine {
  /** Sent text; a paste may add line breaks. */
  text: string;
  /** An IME composition not yet committed, so not yet sent. */
  composing: string;
}

export type TypedLineEvent =
  /** The hidden input's diff, as the pane received it. */
  | { type: "edit"; deleted: number; data: string }
  | { type: "paste"; text: string }
  | { type: "composing"; text: string }
  /** Submitted, or rewritten by a key whose effect on the line can't be known (Esc, arrows, Tab, Ctrl chords). */
  | { type: "clear" };

export const EMPTY_TYPED_LINE: TypedLine = { text: "", composing: "" };

export function typedLineReducer(line: TypedLine, event: TypedLineEvent): TypedLine {
  switch (event.type) {
    case "edit": {
      // Code points, as the pane deletes them; text typed before the buffer last cleared is gone already.
      const chars = Array.from(line.text);
      const kept = chars.slice(0, Math.max(0, chars.length - event.deleted)).join("");
      return { text: kept + event.data, composing: "" };
    }
    case "paste":
      return { text: line.text + event.text.replace(/\r\n?/g, "\n"), composing: "" };
    case "composing":
      return line.composing === event.text ? line : { ...line, composing: event.text };
    case "clear":
      return line.text || line.composing ? EMPTY_TYPED_LINE : line;
  }
}

/** One line for the bar: a multi-line paste shows as its line count and its last line. */
export function typedLineDisplay({ text, composing }: TypedLine): string {
  const shown = text + composing;
  const lines = shown.split("\n");
  return lines.length > 1 ? `${lines.length} lines · ${lines.at(-1)}` : shown;
}

/** A key bar or other out-of-band send: Backspaces then printable text edit the line; anything else rewrites it. */
export function typedLineEventForKeys(data: string): TypedLineEvent {
  const deleted = /^\x7f*/.exec(data)![0].length;
  const rest = data.slice(deleted);
  // eslint-disable-next-line no-control-regex
  return /[\x00-\x1f\x7f]/.test(rest) ? { type: "clear" } : { type: "edit", deleted, data: rest };
}
