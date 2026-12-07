import type { FreeTextOptions } from "./agentProfile";

const NUMBER = /^\d+\.\s+/;

/** A row without a box border on either side, and its leading spaces. */
function unboxed(row: string): { text: string; indent: number } {
  const inner = row
    .replace(/^\s*│/, (m) => " ".repeat(m.length))
    .replace(/│\s*$/, "")
    .trimEnd();
  const text = inner.trimStart();
  return { text, indent: inner.length - text.length };
}

/**
 * Whether the lowest highlighted option on screen is one of `spec`'s free-text choices, by the rule in
 * docs/plugin-api.md (`free_text_options`): the option's wrapped rows joined, without the marker, a leading
 * `<digits>.` and trailing spaces, starts with a label, case included.
 */
export function highlightsFreeTextOption(rows: readonly string[], spec: FreeTextOptions | null | undefined): boolean {
  if (!spec?.selected || spec.labels.length === 0) return false;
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
