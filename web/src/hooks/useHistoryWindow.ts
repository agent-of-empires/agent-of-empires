import { useCallback, useMemo, useState } from "react";

import type { ActivityRow } from "../lib/acpTypes";
import {
  canLoadEarlierFrom,
  clearHistoryProjection,
  growHistoryWindow,
  historyWindow,
  initialHistoryWindow,
} from "../lib/acpHistoryWindow";
import { useWebSettings } from "./useWebSettings";

export interface HistoryWindowState {
  windowedActivity: readonly ActivityRow[];
  canLoadEarlier: boolean;
  loadEarlier: () => void;
}

export function useHistoryWindow(
  sessionId: string,
  activity: readonly ActivityRow[],
  showClearedTurns: boolean,
): HistoryWindowState {
  const rows = clearHistoryProjection(activity);
  const liveBaseWindow = useWebSettings().settings.structuredHistoryWindow;
  // Captured at open and session switch only, so changing the setting never resizes an open session.
  const [baseWindow, setBaseWindow] = useState(liveBaseWindow);
  const [visibleRows, setVisibleRows] = useState(baseWindow);
  const [windowSessionId, setWindowSessionId] = useState(sessionId);
  // null until first populate, so the initial page lands as the default window, not as growth.
  const [anchorLen, setAnchorLen] = useState<number | null>(null);
  const [anchorRowId, setAnchorRowId] = useState<string | null>(null);
  if (windowSessionId !== sessionId) {
    setWindowSessionId(sessionId);
    setBaseWindow(liveBaseWindow);
    setVisibleRows(initialHistoryWindow(rows, liveBaseWindow));
    setAnchorLen(rows.length > 0 ? rows.length : null);
    setAnchorRowId(null);
  } else if (anchorLen === null) {
    if (rows.length > 0) {
      setAnchorLen(rows.length);
      setVisibleRows(initialHistoryWindow(rows, baseWindow));
    }
  } else if (rows.length !== anchorLen) {
    if (rows.length > anchorLen) {
      setVisibleRows((v) => v + (rows.length - anchorLen));
    }
    setAnchorLen(rows.length);
  }
  const computed = useMemo(
    () => historyWindow(rows, visibleRows, showClearedTurns),
    [rows, visibleRows, showClearedTurns],
  );
  // The start may only move earlier; moving it later shrinks a rendered message (#3707).
  const start = pinnedWindowStart(rows, computed.start, anchorRowId);
  const startRowId = rows[start]?.id ?? null;
  if (startRowId !== anchorRowId && windowSessionId === sessionId) {
    setAnchorRowId(startRowId);
  }
  const canLoadEarlier =
    start === computed.start ? computed.canLoadEarlier : canLoadEarlierFrom(rows, start, showClearedTurns);
  const windowedActivity = useMemo(() => (start === 0 ? rows : rows.slice(start)), [rows, start]);
  const loadEarlier = useCallback(() => setVisibleRows((v) => growHistoryWindow(rows, v, start)), [rows, start]);
  return { windowedActivity, canLoadEarlier, loadEarlier };
}

export function pinnedWindowStart(rows: readonly ActivityRow[], computed: number, anchorRowId: string | null): number {
  if (anchorRowId === null) return computed;
  const pinned = rows.findIndex((r) => r.id === anchorRowId);
  if (pinned < 0) return computed;
  return Math.min(computed, pinned);
}
