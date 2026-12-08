import type { FreeTextOptions } from "./agentProfile";

const NUMBER = /^\d+\.\s+/;

const BORDERED = /^\s*│.*│\s*$/;
const FRAME_EDGE = /^\s*[╭┌╰└├]/;

/** The rows inside a box: a run of rows with a border at both ends that is two rows or more, or meets a frame edge.
 *  A lone bordered row is matched as drawn, since a `│` marker and a label ending in `│` look the same. */
function boxedRows(rows: readonly string[]): ReadonlySet<number> {
  const boxed = new Set<number>();
  for (let start = 0; start < rows.length;) {
    let end = start;
    while (end < rows.length && BORDERED.test(rows[end]!)) end++;
    if (end === start) {
      start++;
      continue;
    }
    const framed = FRAME_EDGE.test(rows[start - 1] ?? "") || FRAME_EDGE.test(rows[end] ?? "");
    if (end - start >= 2 || framed) for (let i = start; i < end; i++) boxed.add(i);
    start = end;
  }
  return boxed;
}

/** A row without its box borders when `boxed`, and its leading spaces. */
function unboxed(row: string, boxed: boolean): { text: string; indent: number } {
  const inner = (boxed ? row.replace(/^\s*│/, (m) => " ".repeat(m.length)).replace(/│\s*$/, "") : row).trimEnd();
  const text = inner.trimStart();
  return { text, indent: inner.length - text.length };
}

/** Rows the terminal wrapped (`wrapped` lists each row that continues onto the next) as one line each, joined as drawn. */
function joinSoftWraps(rows: readonly string[], wrapped: readonly number[] | undefined): readonly string[] {
  if (!wrapped?.length) return rows;
  const continues = new Set(wrapped);
  const out: string[] = [];
  let line = "";
  rows.forEach((row, i) => {
    line += row;
    if (!continues.has(i)) {
      out.push(line);
      line = "";
    }
  });
  if (line) out.push(line);
  return out;
}

/**
 * Whether the lowest highlighted option on screen is one of `spec`'s free-text choices, by the rule in
 * docs/plugin-api.md (`free_text_options`): the option's wrapped rows joined (rows the terminal wrapped, listed in
 * `wrapped`, without a space), without the marker, a leading `<digits>.` and trailing spaces, starts with a label,
 * case included.
 */
export function highlightsFreeTextOption(
  screenRows: readonly string[],
  spec: FreeTextOptions | null | undefined,
  wrapped?: readonly number[],
): boolean {
  if (!spec?.selected || spec.labels.length === 0) return false;
  const rows = joinSoftWraps(screenRows, wrapped);
  const boxed = boxedRows(rows);
  for (let i = rows.length - 1; i >= 0; i--) {
    const { text, indent } = unboxed(rows[i]!, boxed.has(i));
    if (!text.startsWith(spec.selected)) continue;
    const parts = [text.slice(spec.selected.length).trimStart().replace(NUMBER, "")];
    // A continuation row sits deeper than the marker and starts no option of its own.
    for (let j = i + 1; j < rows.length; j++) {
      const row = unboxed(rows[j]!, boxed.has(j));
      if (!row.text || row.indent <= indent || row.text.startsWith(spec.selected) || NUMBER.test(row.text)) break;
      parts.push(row.text);
    }
    const option = parts.join(" ");
    return spec.labels.some((label) => option.startsWith(label));
  }
  return false;
}
