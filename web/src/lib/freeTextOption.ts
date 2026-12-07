import type { FreeTextOptions } from "./agentProfile";

const NUMBER = /^\d+\.\s+/;

/** A row without its box borders, and its leading spaces. Only a border at both ends makes a row boxed, so a label
 *  or marker that is `│` on an unboxed row stays as drawn. */
function unboxed(row: string): { text: string; indent: number } {
  const boxed = /^\s*│.*│\s*$/.test(row);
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
  for (let i = rows.length - 1; i >= 0; i--) {
    const { text, indent } = unboxed(rows[i]!);
    if (!text.startsWith(spec.selected)) continue;
    const parts = [text.slice(spec.selected.length).trimStart().replace(NUMBER, "")];
    // A continuation row sits deeper than the marker and starts no option of its own.
    for (const next of rows.slice(i + 1)) {
      const row = unboxed(next);
      if (!row.text || row.indent <= indent || row.text.startsWith(spec.selected) || NUMBER.test(row.text)) break;
      parts.push(row.text);
    }
    const option = parts.join(" ");
    return spec.labels.some((label) => option.startsWith(label));
  }
  return false;
}
