import { useEffect, useRef } from "react";
import { exceedsTouchSlop } from "../../lib/longPress";

/** Opens after a 500ms hold unless the finger moves past the touch slop. */
export function useLongPress(enabled: boolean, onLongPress: (x: number, y: number) => void) {
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const fired = useRef(false);
  const start = useRef<{ x: number; y: number } | null>(null);
  const gesture = useRef<AbortController | null>(null);

  useEffect(
    () => () => {
      if (timer.current) clearTimeout(timer.current);
      gesture.current?.abort();
    },
    [],
  );

  const clear = () => {
    if (timer.current) {
      clearTimeout(timer.current);
      timer.current = null;
    }
  };

  const release = () => {
    fired.current = false;
    gesture.current?.abort();
  };

  // `fired` swallows the held gesture's own click, which no press precedes; the next press anywhere is a new gesture.
  const hold = () => {
    release();
    fired.current = true;
    const next = new AbortController();
    gesture.current = next;
    for (const press of ["pointerdown", "keydown"])
      window.addEventListener(press, release, { capture: true, signal: next.signal });
  };

  const handlers = {
    onTouchStart: (e: React.TouchEvent) => {
      clear();
      release();
      if (!enabled) return;
      const touch = e.touches[0];
      if (!touch) return;
      const x = touch.clientX;
      const y = touch.clientY;
      start.current = { x, y };
      timer.current = setTimeout(() => {
        hold();
        onLongPress(x, y);
      }, 500);
    },
    onTouchMove: (e: React.TouchEvent) => {
      const touch = e.touches[0];
      if (!touch || !start.current) return;
      if (exceedsTouchSlop(start.current, { x: touch.clientX, y: touch.clientY })) clear();
    },
    onTouchEnd: (e: React.TouchEvent) => {
      clear();
      if (fired.current) e.preventDefault();
    },
    onTouchCancel: clear,
  };

  return { handlers, fired };
}
