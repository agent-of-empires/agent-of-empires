export interface TabWidth {
  /** Without its title, or with it when it has no icon to stand in. */
  short: number;
  /** What showing its title adds. */
  title: number;
}

/** Which tabs show in a bar `avail` px wide, and whether the unselected ones keep their titles. Titles go first,
 *  then tabs from the end, behind a `more` control. The selected tab always shows, and may have to be cut.
 *  `titles` is false where only the selected tab may have one; `menu` is the width of that control when some tab
 *  is behind it regardless, or 0. */
export function fitTabs(
  tabs: TabWidth[],
  selected: number,
  avail: number,
  { gap, more, titles, menu }: { gap: number; more: number; titles: boolean; menu: number },
): { titles: boolean; shown: Set<number> } {
  const all = new Set(tabs.keys());
  const total = (widths: number[]) =>
    widths.reduce((sum, w) => sum + w, 0) + gap * Math.max(0, widths.length - 1) + (menu ? gap + menu : 0);
  if (titles && total(tabs.map((t) => t.short + t.title)) <= avail) return { titles: true, shown: all };

  const widths = tabs.map((t, i) => t.short + (i === selected ? t.title : 0));
  if (total(widths) <= avail) return { titles: false, shown: all };

  const shown = new Set(selected >= 0 ? [selected] : []);
  let used = more + (widths[selected] ?? -gap) + gap;
  for (const [i, w] of widths.entries()) {
    if (i === selected) continue;
    if (used + gap + w > avail) break;
    used += gap + w;
    shown.add(i);
  }
  return { titles: false, shown };
}
