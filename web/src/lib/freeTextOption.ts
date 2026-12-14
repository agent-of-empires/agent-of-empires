import type { FreeTextOptions } from "./agentProfile";
import { textWidth } from "./liveTermLines";

const NUMBER = /^\d+\.\s+/;
const OPTION_NUMBER = /^\d+\./;

const BORDERED = /^\s*│.*│\s*$/;
const FRAME_EDGE = /^\s*[╭┌╰└├].*[╮┐╯┘┤]\s*$/;

/** A row's start, one column per leading whitespace character, and its end in terminal cells. */
function edges(row: string): string {
  const drawn = row.trimEnd();
  return `${drawn.length - drawn.trimStart().length}:${textWidth(drawn)}`;
}

/** The rows inside a box: a run of rows bordered at both ends in the same two columns that is two rows or more, or
 *  meets a frame edge spanning those columns. Any other bordered row is matched as drawn, since a `│` marker and a
 *  label ending in `│` look like borders. */
function boxedRows(rows: readonly string[]): ReadonlySet<number> {
  const boxed = new Set<number>();
  const framedBy = (row: string | undefined, at: string) =>
    row !== undefined && FRAME_EDGE.test(row) && edges(row) === at;
  for (let start = 0; start < rows.length;) {
    if (!BORDERED.test(rows[start]!)) {
      start++;
      continue;
    }
    const at = edges(rows[start]!);
    let end = start + 1;
    while (end < rows.length && BORDERED.test(rows[end]!) && edges(rows[end]!) === at) end++;
    if (end - start >= 2 || framedBy(rows[start - 1], at) || framedBy(rows[end], at))
      for (let i = start; i < end; i++) boxed.add(i);
    start = end;
  }
  return boxed;
}

/** Whether `text` starts with `marker` as a marker, not as the start of an option's own `<digits>.` number. */
function startsWithMarker(text: string, marker: string): boolean {
  return text.startsWith(marker) && marker.length >= (OPTION_NUMBER.exec(text)?.[0].length ?? 0);
}

/** A row without its box borders when `boxed`, and its leading spaces. */
function unboxed(row: string, boxed: boolean): { text: string; indent: number } {
  const inner = (boxed ? row.replace(/^\s*│/, (m) => " ".repeat(m.length)).replace(/│\s*$/, "") : row).trimEnd();
  const text = inner.trimStart();
  return { text, indent: inner.length - text.length };
}

/** Where a marked row's number and text start: the marker in cells, whitespace one column a character. */
function markedColumns(text: string, indent: number, marker: string): { number?: number; text: number } | null {
  if (!startsWithMarker(text, marker)) return null;
  const rest = text.slice(marker.length);
  const afterMarker = indent + textWidth(marker) + rest.length - rest.trimStart().length;
  const number = NUMBER.exec(rest.trimStart())?.[0];
  return number ? { number: afterMarker, text: afterMarker + number.length } : { text: afterMarker };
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
  const raw = joinSoftWraps(screenRows, wrapped);
  const boxed = boxedRows(raw);
  const marker = spec.selected;
  const rows = raw.map((row, i) => {
    const { text, indent } = unboxed(row, boxed.has(i));
    return { text, indent, marked: markedColumns(text, indent, marker) };
  });
  // The row after marked row `j`'s option: its continuation sits deeper and starts no option of its own; a row at the
  // option's text column continues it even when it starts with the marker's characters or a number.
  const optionEnd = (j: number) => {
    const { indent, marked } = rows[j]!;
    let end = j + 1;
    for (; end < rows.length; end++) {
      const row = rows[end]!;
      const startsOption = row.indent !== marked!.text && (row.marked || NUMBER.test(row.text));
      if (!row.text || row.indent <= indent || startsOption) break;
    }
    return end;
  };
  for (let i = rows.length - 1; i >= 0; i--) {
    const { text, indent, marked } = rows[i]!;
    if (!marked) continue;
    // The option list holding this row: the rows up to a blank one either side.
    let top = i;
    while (top > 0 && rows[top - 1]!.text) top--;
    let end = i + 1;
    while (end < rows.length && rows[end]!.text) end++;
    // A marker as long as an option number ("2." over "2. Yes") also starts an unhighlighted option, whose number sits
    // in another marked row's number column; a row inside an earlier option continues it.
    const notMarker = rows.slice(top, end).some(({ marked: other }, k) => {
      const j = top + k;
      return j !== i && other && (other.number === indent || (j < i && optionEnd(j) > i));
    });
    if (notMarker) continue;
    const continuation = rows.slice(i + 1, optionEnd(i)).map((row) => row.text);
    const option = [text.slice(marker.length).trimStart().replace(NUMBER, ""), ...continuation].join(" ");
    return spec.labels.some((label) => option.startsWith(label));
  }
  return false;
}
