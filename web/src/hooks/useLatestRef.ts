import { useCallback, useEffect, useLayoutEffect, useRef, type RefObject } from "react";

/** A ref that tracks `value` after each commit, for stable callbacks that need the latest value. */
export function useLatestRef<T>(value: T): RefObject<T> {
  const ref = useRef(value);
  useEffect(() => {
    ref.current = value;
  }, [value]);
  return ref;
}

/** Reads the latest value from stable callbacks without exposing the ref to render. */
export function useLatestReader<T>(value: T): () => T {
  const ref = useRef(value);
  useLayoutEffect(() => {
    ref.current = value;
  }, [value]);
  return useCallback(() => ref.current, []);
}
