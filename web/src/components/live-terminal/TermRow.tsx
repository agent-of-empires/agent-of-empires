import { Fragment, memo, type CSSProperties, type ReactNode } from "react";
import type { AnsiSegment } from "../../lib/ansi";
import { segStyle } from "./segStyle";
import { clusterSpanAt, findCursorCharIndex, isHttpUrl, splitCellRuns, textWidth } from "../../lib/liveTermLines";

/** An inline box exactly `cells` wide, so a fallback font's advance error cannot shift later glyphs. */
function fixedBoxStyle(cells: number, base: CSSProperties | undefined): CSSProperties {
  return { ...base, display: "inline-block", width: `calc(var(--term-cell, 1em) * ${cells})` };
}

function runSpan(key: string | number, text: string, fixed: boolean, cells: number, base: CSSProperties | undefined) {
  return (
    <span key={key} style={fixed ? fixedBoxStyle(cells, base) : base}>
      {text}
    </span>
  );
}

// The cursor is a cell in the text flow: filled while the input is focused, a hollow outline otherwise.
const CURSOR_FOCUSED: CSSProperties = {
  backgroundColor: "var(--term-cursor, #f59e0b)",
  color: "var(--term-bg, #1f1f1f)",
};
const CURSOR_BLURRED: CSSProperties = { outline: "1px solid var(--term-cursor, #f59e0b)", outlineOffset: "-1px" };

function cursorSpan(key: string | number, text: string, base: CSSProperties | undefined, focused: boolean) {
  return (
    <span
      key={key}
      data-live-cursor
      className={focused ? "animate-term-cursor-blink" : undefined}
      style={{ ...fixedBoxStyle(textWidth(text), base), ...(focused ? CURSOR_FOCUSED : CURSOR_BLURRED) }}
    >
      {text}
    </span>
  );
}

/** `nodes` inside an anchor when `seg` links an http(s) target. */
function linked(seg: AnsiSegment, key: string | number, nodes: ReactNode[]) {
  if (!seg.url || !isHttpUrl(seg.url)) return <Fragment key={key}>{nodes}</Fragment>;
  return (
    <a key={key} href={seg.url} target="_blank" rel="noopener noreferrer" className="underline cursor-pointer">
      {nodes}
    </a>
  );
}

/** A row with no cursor. Plain JSX, not a component, so the cursor arriving keeps the row's <div> and its links mounted. */
function linkedRow(segs: AnsiSegment[]) {
  if (segs.length === 0) return <div> </div>; // keep empty rows at full height
  return (
    <div>
      {segs.map((seg, i) =>
        linked(
          seg,
          `s${i}`,
          splitCellRuns(seg.text).map((run, k) =>
            runSpan(`${i}-${k}`, run.text, run.fixed, run.cells, segStyle(seg.style)),
          ),
        ),
      )}
    </div>
  );
}

/** One visual row. The cursor row walks terminal cells, wide glyphs taking two. */
export const Row = memo(function Row({
  segs,
  cursorCol,
  focused = false,
}: {
  segs: AnsiSegment[];
  cursorCol: number | null;
  focused?: boolean;
}) {
  if (cursorCol == null) return linkedRow(segs);
  const row: ReactNode[] = [];
  let col = 0;
  let placed = false;
  let key = 0;
  for (const [i, seg] of segs.entries()) {
    const out: ReactNode[] = [];
    for (const run of splitCellRuns(seg.text)) {
      const end = col + run.cells;
      const base = segStyle(seg.style);
      const idx =
        !placed && cursorCol >= col && cursorCol < end ? findCursorCharIndex(run.text, cursorCol - col) : null;
      if (idx == null) {
        out.push(runSpan(key++, run.text, run.fixed, run.cells, base));
      } else {
        placed = true;
        const chars = [...run.text];
        // The cursor takes the whole grapheme cluster, so no combining tail is stranded in a sibling.
        const [clusterStart, clusterEnd] = clusterSpanAt(run.text, idx);
        const pre = chars.slice(0, clusterStart).join("");
        const post = chars.slice(clusterEnd).join("");
        if (clusterStart > 0) out.push(runSpan(key++, pre, run.fixed, textWidth(pre), base));
        out.push(cursorSpan(key++, chars.slice(clusterStart, clusterEnd).join(""), base, focused));
        if (clusterEnd < chars.length) out.push(runSpan(key++, post, run.fixed, textWidth(post), base));
      }
      col = end;
    }
    row.push(linked(seg, `s${i}`, out));
  }
  if (!placed) {
    // Past the row's text: pad with a boxed run of spaces, then a boxed blank cursor cell.
    if (cursorCol > col) row.push(runSpan("pad", " ".repeat(cursorCol - col), true, cursorCol - col, undefined));
    row.push(cursorSpan("cursor", " ", undefined, focused));
  }
  return <div>{row}</div>;
});
