import { useCallback, useEffect, useRef } from "react";

/** Monotonic token so a late switch read cannot overwrite a newer switch action. */
export function useSwitchViewSeq() {
  const seqRef = useRef(0);
  const sessionIdRef = useRef<string | null>(null);
  const begin = useCallback((sessionId: string) => {
    sessionIdRef.current = sessionId;
    return ++seqRef.current;
  }, []);
  // With a Session, supersedes only while the latest switch is that Session's.
  const supersede = useCallback((sessionId?: string) => {
    if (sessionId !== undefined && sessionId !== sessionIdRef.current) return;
    seqRef.current += 1;
  }, []);
  const isCurrent = useCallback((seq: number) => seq === seqRef.current, []);
  useEffect(
    () => () => {
      seqRef.current += 1;
    },
    [],
  );
  return { begin, supersede, isCurrent };
}
