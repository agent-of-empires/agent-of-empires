import type { FreeTextOptions } from "./agentProfile";

const NUMBER = /^\d+\.\s+/;

/** A row without a box border on either side, and its leading spaces. A marker that is the border keeps borders. */
function unboxed(row: string, keepBorders: boolean): { text: string; indent: number } {
  const inner = (keepBorders ? row : row.replace(/^\s*│/, (m) => " ".repeat(m.length)).replace(/│\s*$/, "")).trimEnd();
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
  const keepBorders = spec.selected.includes("│");
  for (let i = rows.length - 1; i >= 0; i--) {
    const { text, indent } = unboxed(rows[i]!, keepBorders);
    if (!text.startsWith(spec.selected)) continue;
    const parts = [text.slice(spec.selected.length).trimStart().replace(NUMBER, "")];
    // A continuation row sits deeper than the marker and starts no option of its own.
    for (const next of rows.slice(i + 1)) {
      const row = unboxed(next, keepBorders);
      if (!row.text || row.indent <= indent || row.text.startsWith(spec.selected) || NUMBER.test(row.text)) break;
      parts.push(row.text);
    }
    const option = parts.join(" ");
    return spec.labels.some((label) => option.startsWith(label));
  }
  return false;
}
