import { useCallback, useEffect, useRef } from "react";

/** Monotonic token so a late switch read cannot overwrite a newer switch action. */
export function useSwitchViewSeq() {
  const seqRef = useRef(0);
  const begin = useCallback(() => ++seqRef.current, []);
  const supersede = useCallback(() => {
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
