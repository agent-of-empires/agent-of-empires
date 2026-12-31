/** How many leading items of a row fit in `avail` px, with `gap` between shown items and, when some are left
 *  out, room for a `more` control after them. Zero-width items render nothing, so they cost no space or gap. */
export function fitCount(widths: number[], avail: number, gap: number, more: number): number {
  // Sub-pixel layout can put the measured box a fraction under the width it was given.
  const room = avail + 0.5;
  if (naturalWidth(widths, gap) <= room) return widths.length;
  let used = 0;
  let count = 0;
  for (const [i, w] of widths.entries()) {
    if (w > 0) {
      const next = used + (used > 0 ? gap : 0) + w;
      if (next + gap + more > room) break;
      used = next;
    }
    count = i + 1;
  }
  return count;
}

/** The row's width with every item shown. */
export function naturalWidth(widths: number[], gap: number): number {
  const shown = widths.filter((w) => w > 0);
  return shown.reduce((sum, w) => sum + w, 0) + gap * Math.max(0, shown.length - 1);
}
