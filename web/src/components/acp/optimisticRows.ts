import type { ActivityRow } from "../../lib/acpTypes";

/** Optimistic rows on the windowed transcript. One still awaiting its answer goes last; a Not sent or Not confirmed one
 *  stays right after the row it was sent after, hidden while that row is outside the window. */
export function withOptimisticRows(
  activity: readonly ActivityRow[],
  windowed: ActivityRow[],
  optimistic: readonly ActivityRow[],
): ActivityRow[] {
  if (optimistic.length === 0) return windowed;
  const serverIds = new Set(activity.map((r) => r.id));
  const pending = optimistic.filter((o) => !serverIds.has(o.id));
  if (pending.length === 0) return windowed;
  const placed = new Map<string | null, ActivityRow[]>();
  const tail: ActivityRow[] = [];
  for (const row of pending) {
    const anchor = row.afterId ?? null;
    if ((row.notSent || row.unconfirmed) && (anchor === null || serverIds.has(anchor)))
      placed.set(anchor, [...(placed.get(anchor) ?? []), row]);
    else tail.push(row);
  }
  if (placed.size === 0) return windowed.concat(tail);
  const fromStart = windowed.length === activity.length;
  const out: ActivityRow[] = fromStart ? [...(placed.get(null) ?? [])] : [];
  for (const row of windowed) out.push(row, ...(placed.get(row.id) ?? []));
  return out.concat(tail);
}
