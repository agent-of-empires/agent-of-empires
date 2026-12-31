import { useCallback, useEffect, useMemo, useRef, useState } from "react";

/** Longest a tap shows as pending when no newer mode arrives, as when the agent ignored the key. */
export const CYCLE_PENDING_MAX_MS = 6000;
/** List refetches after a sent tap: the Daemon reads the mode line on its 0.5 to 2 s status tick, and the list
 *  poll that carries agent_mode runs only every 3 s. */
export const CYCLE_REFETCH_AFTER_MS = [1000, 2500] as const;

interface Tap {
  sessionId: string;
  /** The mode the list showed when the tap was sent. */
  mode: string | undefined;
}

/**
 * Whether the active Session's last sent Cycle mode tap is still pending: until the list carries a different
 * agent_mode for it, or the cap passes, so a stale "Now:" never invites another tap. Each sent tap refetches the list
 * shortly after.
 */
export function useCycleModeTap(refresh: () => void, sessionId: string | undefined, mode: string | undefined) {
  const [tap, setTap] = useState<Tap | null>(null);
  // The first different mode completes the tap, so a later return to the old mode isn't pending again.
  if (tap && tap.sessionId === sessionId && tap.mode !== mode) setTap(null);
  const timers = useRef<ReturnType<typeof setTimeout>[]>([]);
  const refreshRef = useRef(refresh);
  useEffect(() => {
    refreshRef.current = refresh;
  }, [refresh]);
  const clearTimers = () => {
    timers.current.forEach(clearTimeout);
    timers.current = [];
  };
  useEffect(() => clearTimers, []);

  const onSent = useCallback((sentId: string, sentMode: string | undefined) => {
    clearTimers();
    for (const ms of CYCLE_REFETCH_AFTER_MS) timers.current.push(setTimeout(() => refreshRef.current(), ms));
    // With no mode read there is no newer one to wait for, so the item keeps showing no current mode.
    if (sentMode === undefined) return setTap(null);
    setTap({ sessionId: sentId, mode: sentMode });
    timers.current.push(setTimeout(() => setTap(null), CYCLE_PENDING_MAX_MS));
  }, []);

  const pending = !!tap && tap.sessionId === sessionId && tap.mode === mode;
  return useMemo(() => ({ onSent, pending }), [onSent, pending]);
}
