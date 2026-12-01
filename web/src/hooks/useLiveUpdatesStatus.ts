import { useCallback, useEffect, useState } from "react";
import { useServerDown } from "../lib/connectionState";

/** Long enough for the stream's first redials and a phone's resume to pass unseen. */
export const DELAYED_AFTER_MS = 10_000;

export type LiveUpdatesState = "delayed" | "none";

/** `overdue` is whether the stream's current closure has outlasted the grace. An unreachable Daemon is the red
 *  banner's to report. */
export function liveUpdatesState({
  overdue,
  serverDown,
  dismissed,
}: {
  overdue: boolean;
  serverDown: boolean;
  dismissed: boolean;
}): LiveUpdatesState {
  return overdue && !serverDown && !dismissed ? "delayed" : "none";
}

/** Whether to say live updates are delayed. Each `closedSince` is one episode, and Dismiss hides only that one. */
export function useLiveUpdatesStatus(closedSince: number | null): { delayed: boolean; dismiss: () => void } {
  const serverDown = useServerDown();
  const [overdueSince, setOverdueSince] = useState<number | null>(null);
  const [dismissedSince, setDismissedSince] = useState<number | null>(null);

  useEffect(() => {
    if (closedSince === null) return;
    // The timer firing is the fact: it runs on a monotonic clock and can fire a millisecond early by Date.now().
    const due = Math.max(0, closedSince + DELAYED_AFTER_MS - Date.now());
    const timer = setTimeout(() => setOverdueSince(closedSince), due);
    return () => clearTimeout(timer);
  }, [closedSince]);

  const state = liveUpdatesState({
    overdue: closedSince !== null && overdueSince === closedSince,
    serverDown,
    dismissed: closedSince !== null && dismissedSince === closedSince,
  });
  const dismiss = useCallback(() => setDismissedSince(closedSince), [closedSince]);
  return { delayed: state === "delayed", dismiss };
}
