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
 * A sent Cycle mode tap is pending until the session list carries a different agent_mode, or the cap passes, so a
 * stale "Now:" never invites another tap. Each sent tap refetches the list shortly after.
 */
export function useCycleModeTap(refresh: () => void) {
  const [tap, setTap] = useState<Tap | null>(null);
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

  const onSent = useCallback((sessionId: string, mode: string | undefined) => {
    clearTimers();
    setTap({ sessionId, mode });
    for (const ms of CYCLE_REFETCH_AFTER_MS) timers.current.push(setTimeout(() => refreshRef.current(), ms));
    timers.current.push(setTimeout(() => setTap(null), CYCLE_PENDING_MAX_MS));
  }, []);

  const isPending = useCallback(
    (sessionId: string, mode: string | undefined) => tap?.sessionId === sessionId && tap.mode === mode,
    [tap],
  );
  return useMemo(() => ({ onSent, isPending }), [onSent, isPending]);
}
