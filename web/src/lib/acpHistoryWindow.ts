import type { ActivityRow } from "./acpTypes";

// Recent rows painted on open; older rows stay in state until "Load earlier".
export const DEFAULT_HISTORY_WINDOW = 150;

export const HISTORY_WINDOW_STEP = 150;

/** User turns anchor the window's top so it never opens mid-turn. */
function isUserTurnBoundary(row: ActivityRow): boolean {
  return row.kind === "user_prompt" || row.kind === "user_diff_comments";
}

/** First user turn in `[from, to)`, or -1. */
function firstUserBoundaryIndex(rows: readonly ActivityRow[], from: number, to: number): number {
  for (let i = from; i < to; i += 1) {
    if (isUserTurnBoundary(rows[i]!)) return i;
  }
  return -1;
}

export function lastUserBoundaryIndex(rows: readonly ActivityRow[]): number {
  for (let i = rows.length - 1; i >= 0; i -= 1) {
    if (isUserTurnBoundary(rows[i]!)) return i;
  }
  return -1;
}

/** The default window, widened to include the whole last turn so a tool-heavy turn never opens cut off. */
export function initialHistoryWindow(
  rows: readonly ActivityRow[],
  defaultWindow: number = DEFAULT_HISTORY_WINDOW,
): number {
  rows = clearHistoryProjection(rows);
  const boundary = lastUserBoundaryIndex(rows);
  if (boundary < 0) return defaultWindow;
  return Math.max(defaultWindow, rows.length - boundary);
}

/** Pull `start` back to the top-level `Task` so sub-agent children never render as orphan cards, even if that exceeds the cap. */
function snapBackToSubagentParent(rows: readonly ActivityRow[], start: number): number {
  let s = start;
  while (s > 0) {
    const parentId = rows[s]?.tool?.parent_tool_call_id;
    if (!parentId) break;
    let parentIdx = -1;
    for (let i = s - 1; i >= 0; i -= 1) {
      if (rows[i]!.kind === "tool_start" && rows[i]!.tool?.id === parentId) {
        parentIdx = i;
        break;
      }
    }
    if (parentIdx < 0) break;
    s = parentIdx;
  }
  return s;
}

/** Render start for `visibleRows`: never below the cap, snapped forward to a user turn, then back to a sub-agent parent. 0 when everything fits. */
export function historyWindowStart(rows: readonly ActivityRow[], visibleRows: number): number {
  rows = clearHistoryProjection(rows);
  if (visibleRows <= 0) return 0;
  const cap = Math.max(0, rows.length - visibleRows);
  if (cap === 0) return 0;
  const boundary = firstUserBoundaryIndex(rows, cap, rows.length);
  return snapBackToSubagentParent(rows, boundary < 0 ? cap : boundary);
}

/** `snapBackToSubagentParent` for every row, in one pass. */
function subagentRoots(rows: readonly ActivityRow[]): number[] {
  const toolStarts = new Map<string, number>();
  const roots: number[] = [];
  for (let i = 0; i < rows.length; i += 1) {
    const { kind, tool } = rows[i]!;
    const parent = tool?.parent_tool_call_id ? toolStarts.get(tool.parent_tool_call_id) : undefined;
    roots.push(parent === undefined ? i : roots[parent]!);
    if (kind === "tool_start" && tool) toolStarts.set(tool.id, i);
  }
  return roots;
}

/**
 * `visibleRows` for one "Load earlier": a single step inside a long turn would snap forward to `start` again.
 * Each step scans only the rows it exposes, since a retained turn has no size limit.
 */
export function growHistoryWindow(rows: readonly ActivityRow[], visibleRows: number, start: number): number {
  let grown = visibleRows + HISTORY_WINDOW_STEP;
  let scanned = rows.length;
  let boundary = -1;
  let roots: number[] | undefined;
  for (; grown < rows.length; grown += HISTORY_WINDOW_STEP) {
    const cap = rows.length - grown;
    const exposed = firstUserBoundaryIndex(rows, cap, scanned);
    if (exposed >= 0) boundary = exposed;
    scanned = cap;
    // A user turn is never a sub-agent child, so only a cut without one can snap back.
    if (boundary >= 0 ? boundary < start : cap < start || (roots ??= subagentRoots(rows))[cap]! < start) break;
  }
  return grown;
}

const clearProjections = new WeakMap<readonly ActivityRow[], readonly ActivityRow[]>();

/** Immutable state arrays share one display view; journal chronology stays untouched. */
export function clearHistoryProjection(rows: readonly ActivityRow[]): readonly ActivityRow[] {
  const cached = clearProjections.get(rows);
  if (cached) return cached;
  if (!rows.some((row) => row.kind === "session_cleared" && row.clearAfterSeq != null)) {
    clearProjections.set(rows, rows);
    return rows;
  }
  const clears = rows.filter((row) => row.kind === "session_cleared");
  const suffixCuts = new Float64Array(clears.length);
  let minimum = Infinity;
  for (let i = clears.length - 1; i >= 0; i -= 1) {
    minimum = Math.min(minimum, clears[i]!.clearAfterSeq ?? Infinity);
    suffixCuts[i] = minimum;
  }
  const epochs: ActivityRow[][] = Array.from({ length: clears.length + 1 }, () => []);
  let seenClears = 0;
  for (const row of rows) {
    if (row.kind === "session_cleared") {
      seenClears += 1;
      continue;
    }
    let target = seenClears;
    if (row.seq != null) {
      // The last later cut below this sequence owns its logical display epoch.
      let end = clears.length;
      while (target < end) {
        const middle = Math.floor((target + end) / 2);
        if (suffixCuts[middle]! < row.seq) target = middle + 1;
        else end = middle;
      }
    }
    epochs[target]!.push(row);
  }
  const projected: ActivityRow[] = [];
  for (let i = 0; i < epochs.length; i += 1) {
    for (const row of epochs[i]!) projected.push(row);
    if (i < clears.length) projected.push(clears[i]!);
  }
  clearProjections.set(rows, projected);
  clearProjections.set(projected, projected);
  return projected;
}

/** The fold pins to the last `/clear`; the message tree, runtime key, and banner all measure from here. */
export function lastClearIndex(rows: readonly ActivityRow[]): number {
  rows = clearHistoryProjection(rows);
  for (let i = rows.length - 1; i >= 0; i -= 1) {
    if (rows[i]!.kind === "session_cleared") return i;
  }
  return -1;
}

export interface HistoryWindow {
  start: number;
  /** False when only pre-`/clear` rows remain, since the banner reveals those. */
  canLoadEarlier: boolean;
}

export function historyWindow(
  rows: readonly ActivityRow[],
  visibleRows: number,
  showClearedTurns: boolean,
): HistoryWindow {
  const start = historyWindowStart(rows, visibleRows);
  return { start, canLoadEarlier: canLoadEarlierFrom(rows, start, showClearedTurns) };
}

export function canLoadEarlierFrom(rows: readonly ActivityRow[], start: number, showClearedTurns: boolean): boolean {
  const clearIndex = showClearedTurns ? -1 : lastClearIndex(rows);
  return clearIndex < 0 ? start > 0 : start > clearIndex;
}
