import { useCallback, useEffect, useState } from "react";
import { useServerDown } from "../lib/connectionState";
import type { StreamOutage } from "./useSessionStatusStream";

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

/** Whether to say live updates are delayed. Dismiss hides the outage it was pressed in, through any restarted grace. */
export function useLiveUpdatesStatus(outage: StreamOutage | null): { delayed: boolean; dismiss: () => void } {
  const serverDown = useServerDown();
  const since = outage?.since ?? null;
  const graceFrom = outage?.graceFrom ?? null;
  const [overdueFrom, setOverdueFrom] = useState<number | null>(null);
  const [dismissedSince, setDismissedSince] = useState<number | null>(null);

  useEffect(() => {
    if (graceFrom === null) return;
    // The timer firing is the fact: it runs on a monotonic clock and can fire a millisecond early by Date.now().
    const due = Math.max(0, graceFrom + DELAYED_AFTER_MS - Date.now());
    const timer = setTimeout(() => setOverdueFrom(graceFrom), due);
    return () => clearTimeout(timer);
  }, [graceFrom]);

  const state = liveUpdatesState({
    overdue: graceFrom !== null && overdueFrom === graceFrom,
    serverDown,
    dismissed: since !== null && dismissedSince === since,
  });
  const dismiss = useCallback(() => setDismissedSince(since), [since]);
  return { delayed: state === "delayed", dismiss };
}
