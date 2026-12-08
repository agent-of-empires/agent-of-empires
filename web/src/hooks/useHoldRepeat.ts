import { useCallback, useEffect, useRef } from "react";
import type { MouseEvent as ReactMouseEvent, PointerEvent as ReactPointerEvent } from "react";

export const HOLD_REPEAT_DELAY_MS = 400;
export const HOLD_REPEAT_INTERVAL_MS = 80;

/**
 * A tap fires once on click; holding fires after `HOLD_REPEAT_DELAY_MS` and then every
 * `HOLD_REPEAT_INTERVAL_MS` until release. Tapping on click rather than pointerdown keeps a
 * swipe that starts on the key (the browser cancels the pointer) from sending anything. While
 * `disabled`, a press arms nothing and a held one stops, so a reconnect never resumes it.
 */
export function useHoldRepeat(fire: () => void, disabled = false) {
  const fireRef = useRef(fire);
  useEffect(() => {
    fireRef.current = fire;
  }, [fire]);
  const delayRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const intervalRef = useRef<ReturnType<typeof setInterval> | null>(null);
  // Set once a hold has fired or `disabled` ended the press, so the click that ends its gesture does
  // not fire. Any click clears it, and the next pointerdown starts a new gesture.
  const heldRef = useRef(false);

  const stop = useCallback(() => {
    if (delayRef.current) clearTimeout(delayRef.current);
    if (intervalRef.current) clearInterval(intervalRef.current);
    delayRef.current = null;
    intervalRef.current = null;
  }, []);
  useEffect(() => stop, [stop]);
  // The cleanup runs when `disabled` turns on.
  useEffect(() => {
    if (disabled) return;
    return () => {
      if (delayRef.current || intervalRef.current) heldRef.current = true;
      stop();
    };
  }, [disabled, stop]);

  // Only a primary press (a touch, a pen, the left button) holds; a right or middle button is not an activation.
  const onPointerDown = useCallback(
    (e: ReactPointerEvent) => {
      if (e.button > 0) return;
      stop();
      heldRef.current = disabled;
      if (disabled) return;
      delayRef.current = setTimeout(() => {
        heldRef.current = true;
        fireRef.current();
        intervalRef.current = setInterval(() => fireRef.current(), HOLD_REPEAT_INTERVAL_MS);
      }, HOLD_REPEAT_DELAY_MS);
    },
    [disabled, stop],
  );

  const onClick = useCallback((e: ReactMouseEvent) => {
    e.preventDefault();
    // A pointer gesture's click has detail >= 1. A click-only activation (keyboard, assistive
    // tech) has 0 and is never that gesture's trailing click, so it always fires.
    const trailing = heldRef.current && e.detail > 0;
    heldRef.current = false;
    if (!trailing) fireRef.current();
  }, []);

  return {
    onPointerDown,
    onPointerUp: stop,
    // No click follows a cancel, so the next keyboard activation must not be swallowed.
    onPointerCancel: () => {
      stop();
      heldRef.current = false;
    },
    onPointerLeave: stop,
    onClick,
    // A long press must not open the iOS callout or the context menu.
    onContextMenu: (e: ReactMouseEvent) => e.preventDefault(),
  };
}
