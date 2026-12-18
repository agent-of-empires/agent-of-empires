import type { ActivityRow } from "../../lib/acpTypes";

/** Optimistic rows on the windowed transcript. A Not sent one whose same-id server row has landed (refused after
 *  publishing) labels that row instead of showing twice; a restored one is never a row of its own. One still awaiting its answer goes last. A Not sent or Not confirmed one
 *  stays right after the row it was sent after (`afterId`; null for an empty transcript, so first), hidden while that
 *  row is outside the window or older history that may hold it can still load. One sent before any history loaded
 *  (`afterId` unset), or whose row is gone once all history is loaded, goes last. */
export function withOptimisticRows(
  activity: readonly ActivityRow[],
  windowed: ActivityRow[],
  optimistic: readonly ActivityRow[],
  olderUnloaded = false,
): ActivityRow[] {
  if (optimistic.length === 0) return windowed;
  const serverIds = new Set(activity.map((r) => r.id));
  const pending = optimistic.filter((o) => !serverIds.has(o.id) && !o.restored);
  const refused = new Map(optimistic.filter((o) => o.notSent && serverIds.has(o.id)).map((o) => [o.id, o]));
  if (refused.size > 0)
    windowed = windowed.map((r) => {
      const carrier = r.kind === "user_prompt" ? refused.get(r.id) : undefined;
      return carrier ? { ...r, notSent: true, sendFailure: carrier.sendFailure } : r;
    });
  if (pending.length === 0) return windowed;
  const placed = new Map<string | null, ActivityRow[]>();
  const tail: ActivityRow[] = [];
  for (const row of pending) {
    const anchor = row.afterId;
    if (!(row.notSent || row.unconfirmed) || anchor === undefined) tail.push(row);
    else if (anchor !== null && serverIds.has(anchor)) placed.set(anchor, [...(placed.get(anchor) ?? []), row]);
    else if (olderUnloaded) continue;
    else if (anchor === null) placed.set(null, [...(placed.get(null) ?? []), row]);
    else tail.push(row);
  }
  if (placed.size === 0) return windowed.concat(tail);
  const fromStart = windowed.length === activity.length;
  const out: ActivityRow[] = fromStart ? [...(placed.get(null) ?? [])] : [];
  for (const row of windowed) out.push(row, ...(placed.get(row.id) ?? []));
  return out.concat(tail);
}
