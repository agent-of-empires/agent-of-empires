import { handoffKey, putBackKey, type ActivityRow } from "../../lib/acpTypes";

export function withoutDismissedLabels(
  rows: readonly ActivityRow[],
  dismissed: readonly string[],
): readonly ActivityRow[] {
  if (dismissed.length === 0) return rows;
  return rows.map((r) => {
    if (!dismissed.includes(handoffKey(r))) return r;
    const { notSent, outcomeUnknown: _unknown, ...row } = r;
    return notSent ? { ...row, neverSent: true } : row;
  });
}

/** Drops the attempts put back into the message box. Applied after `withOptimisticRows`, so a row placed after one
 *  keeps its place. */
export function withoutPutBack(rows: readonly ActivityRow[], dismissed: readonly string[]): readonly ActivityRow[] {
  if (dismissed.length === 0) return rows;
  const gone = new Set(dismissed);
  return rows.filter((r) => !gone.has(putBackKey(r)));
}

/** Optimistic rows on the windowed transcript. A Not sent one whose server row has landed labels that row. One still
 *  awaiting its answer goes last. A Not sent or Not confirmed one stays right after the row it was sent after
 *  (`afterId`; null for an empty transcript, so first), hidden while that row is outside the window or older history
 *  that may hold it can still load. One sent before any history loaded (`afterId` unset), or whose row is gone once all
 *  history is loaded, goes last. */
export function withOptimisticRows(
  activity: readonly ActivityRow[],
  windowed: readonly ActivityRow[],
  optimistic: readonly ActivityRow[],
  olderUnloaded = false,
): readonly ActivityRow[] {
  if (optimistic.length === 0) return windowed;
  const serverIds = new Set(activity.map((r) => r.id));
  const pending = optimistic.filter((o) => !serverIds.has(o.id));
  const refused = new Map(optimistic.filter((o) => o.notSent && serverIds.has(o.id)).map((o) => [o.id, o]));
  if (refused.size > 0)
    windowed = windowed.map((r) => {
      const label = refused.get(r.id);
      return label ? { ...r, notSent: true, sendFailure: label.sendFailure, browserLabel: label.promptSeq ?? null } : r;
    });
  if (pending.length === 0) return windowed;
  const placed = new Map<string | null, ActivityRow[]>();
  const tail: ActivityRow[] = [];
  for (const row of pending) {
    const anchor = row.afterId;
    if (!(row.notSent || row.unconfirmed)) tail.push({ ...row, sending: true });
    else if (anchor === undefined) tail.push(row);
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
