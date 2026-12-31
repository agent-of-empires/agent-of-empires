/* eslint-disable no-control-regex -- this file's whole job is to match ESC sequences */
// ANSI SGR and OSC 8 hyperlink parser for tool output and the live terminal. One pass carries style and link target as a single state.

// CSI (`m` is SGR, other final bytes dropped) or OSC terminated by BEL/ST (code 8 is a hyperlink, other codes dropped with their payload).
const TOKEN = /\[([\d;?]*)([a-zA-Z])|\]([0-9]+)(?:;([^\x07]*))?(?:\\|\x07)/g;

export interface AnsiStyle {
  fg?: string;
  bg?: string;
  bold?: boolean;
  dim?: boolean;
  italic?: boolean;
  underline?: boolean;
  inverse?: boolean;
}

export interface AnsiSegment {
  text: string;
  style: AnsiStyle;
  url?: string;
}

/** What can outlive a line: tmux resets style only on change, and links span lines. */
export interface AnsiState {
  style: AnsiStyle;
  url?: string;
}

// A real sequence, not just a quoted `ESC [` prefix, so markdown still reaches Shiki. Hyperlink-only output counts.
const HAS_ANSI = /\[[\d;?]*[a-zA-Z]|\][0-9]+(?:;[^\x07]*)?(?:\\|\x07)/;

export function hasAnsi(text: string): boolean {
  return HAS_ANSI.test(text);
}

/** The text as drawn: CSI and OSC sequences dropped, so a hyperlink keeps only its label. */
export function stripAnsi(text: string): string {
  return text.replace(TOKEN, "");
}

/** Keep only the text after the last `\r` in each line so progress bars show their final state; CRLF is preserved. */
export function collapseCarriageReturns(text: string): string {
  if (text.indexOf("\r") < 0) return text;
  return text
    .split("\n")
    .map((line) => {
      const hadCrlf = line.endsWith("\r");
      const body = hadCrlf ? line.slice(0, -1) : line;
      const idx = body.lastIndexOf("\r");
      const collapsed = idx >= 0 ? body.slice(idx + 1) : body;
      return hadCrlf ? `${collapsed}\r` : collapsed;
    })
    .join("\n");
}

/** The 16 ANSI colours: the theme's terminal palette, with VS Code Dark+ before it loads. */
const FG: Record<number, string> = {
  30: "var(--term-color-0, #000000)",
  31: "var(--term-color-1, #cd3131)",
  32: "var(--term-color-2, #0dbc79)",
  33: "var(--term-color-3, #e5e510)",
  34: "var(--term-color-4, #2472c8)",
  35: "var(--term-color-5, #bc3fbc)",
  36: "var(--term-color-6, #11a8cd)",
  37: "var(--term-color-7, #e5e5e5)",
  90: "var(--term-color-8, #666666)",
  91: "var(--term-color-9, #f14c4c)",
  92: "var(--term-color-10, #23d18b)",
  93: "var(--term-color-11, #f5f543)",
  94: "var(--term-color-12, #3b8eea)",
  95: "var(--term-color-13, #d670d6)",
  96: "var(--term-color-14, #29b8db)",
  97: "var(--term-color-15, #ffffff)",
};
const BG: Record<number, string> = {
  40: "var(--term-color-0, #000000)",
  41: "var(--term-color-1, #cd3131)",
  42: "var(--term-color-2, #0dbc79)",
  43: "var(--term-color-3, #e5e510)",
  44: "var(--term-color-4, #2472c8)",
  45: "var(--term-color-5, #bc3fbc)",
  46: "var(--term-color-6, #11a8cd)",
  47: "var(--term-color-7, #e5e5e5)",
  100: "var(--term-color-8, #666666)",
  101: "var(--term-color-9, #f14c4c)",
  102: "var(--term-color-10, #23d18b)",
  103: "var(--term-color-11, #f5f543)",
  104: "var(--term-color-12, #3b8eea)",
  105: "var(--term-color-13, #d670d6)",
  106: "var(--term-color-14, #29b8db)",
  107: "var(--term-color-15, #ffffff)",
};

function palette256(n: number): string {
  if (n < 16) {
    const ordered = [
      FG[30],
      FG[31],
      FG[32],
      FG[33],
      FG[34],
      FG[35],
      FG[36],
      FG[37],
      FG[90],
      FG[91],
      FG[92],
      FG[93],
      FG[94],
      FG[95],
      FG[96],
      FG[97],
    ];
    return ordered[n] ?? "#888888";
  }
  if (n < 232) {
    const i = n - 16;
    const r = Math.floor(i / 36) * 51;
    const g = Math.floor((i % 36) / 6) * 51;
    const b = (i % 6) * 51;
    return `rgb(${r}, ${g}, ${b})`;
  }
  const v = (n - 232) * 10 + 8;
  return `rgb(${v}, ${v}, ${v})`;
}

function applySgr(style: AnsiStyle, params: number[]): AnsiStyle {
  if (params.length === 0) return {};
  const next: AnsiStyle = { ...style };
  let i = 0;
  while (i < params.length) {
    const c = params[i];
    if (c === 0) {
      for (const k of Object.keys(next) as (keyof AnsiStyle)[]) {
        delete next[k];
      }
      i++;
    } else if (c === 1) {
      next.bold = true;
      i++;
    } else if (c === 2) {
      next.dim = true;
      i++;
    } else if (c === 3) {
      next.italic = true;
      i++;
    } else if (c === 4) {
      next.underline = true;
      i++;
    } else if (c === 7) {
      next.inverse = true;
      i++;
    } else if (c === 22) {
      delete next.bold;
      delete next.dim;
      i++;
    } else if (c === 23) {
      delete next.italic;
      i++;
    } else if (c === 24) {
      delete next.underline;
      i++;
    } else if (c === 27) {
      delete next.inverse;
      i++;
    } else if (c === 39) {
      delete next.fg;
      i++;
    } else if (c === 49) {
      delete next.bg;
      i++;
    } else if (c !== undefined && FG[c]) {
      next.fg = FG[c];
      i++;
    } else if (c !== undefined && BG[c]) {
      next.bg = BG[c];
      i++;
    } else if (c === 38 || c === 48) {
      // 38;5;n (256-color) or 38;2;r;g;b (truecolor).
      const target: "fg" | "bg" = c === 38 ? "fg" : "bg";
      const mode = params[i + 1];
      if (mode === 5) {
        next[target] = palette256(params[i + 2] ?? 0);
        i += 3;
      } else if (mode === 2) {
        next[target] = `rgb(${params[i + 2] ?? 0}, ${params[i + 3] ?? 0}, ${params[i + 4] ?? 0})`;
        i += 5;
      } else {
        i++;
      }
    } else {
      i++;
    }
  }
  return next;
}

/** Resumable core of [`parseAnsi`], threading style and link state across lines. */
export function parseAnsiFrom(text: string, initial: AnsiState): { segs: AnsiSegment[]; exit: AnsiState } {
  const clean = collapseCarriageReturns(text);
  const segs: AnsiSegment[] = [];
  let last = 0;
  let style: AnsiStyle = { ...initial.style };
  let url = initial.url;
  // A dropped sequence leaves the state untouched, so surrounding text stays one span.
  let restyled = true;
  const emit = (chunk: string) => {
    if (chunk.length === 0) return;
    const prev = segs[segs.length - 1];
    if (!restyled && prev) {
      prev.text += chunk;
      return;
    }
    segs.push({ text: chunk, style: { ...style }, url });
    restyled = false;
  };
  for (const m of clean.matchAll(TOKEN)) {
    const idx = m.index ?? 0;
    emit(clean.slice(last, idx));
    last = idx + m[0].length;
    if (m[2] !== undefined) {
      if (m[2] !== "m") continue;
      const raw = m[1] ?? "";
      style = applySgr(style, raw === "" ? [] : raw.split(";").map((n) => Number(n)));
      restyled = true;
      continue;
    }
    if (m[3] !== "8") continue;
    const payload = m[4] ?? "";
    const sep = payload.indexOf(";");
    // An empty URI closes the link; a second open retargets; an unclosed link runs to the end.
    url = (sep >= 0 ? payload.slice(sep + 1) : "") || undefined;
    restyled = true;
  }
  emit(clean.slice(last));
  return { segs, exit: { style, url } };
}

export function parseAnsi(text: string): AnsiSegment[] {
  return parseAnsiFrom(text, { style: {} }).segs;
}
