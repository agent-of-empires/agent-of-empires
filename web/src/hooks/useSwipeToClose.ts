import { useRef, type RefObject, type TouchEvent } from "react";

const SWIPE_CLOSE_PX = 72;

/** Drags the sheet with a finger on its header and closes it past `SWIPE_CLOSE_PX`. */
export function useSwipeToClose(menuRef: RefObject<HTMLElement | null>, onClose: (() => void) | undefined) {
  const startY = useRef<number | null>(null);
  const offset = (dy: number, animate: boolean) => {
    const el = menuRef.current;
    if (!el) return;
    el.style.transition = animate ? "transform 150ms ease-out" : "";
    el.style.transform = dy > 0 ? `translateY(${dy}px)` : "";
  };
  if (!onClose) return {};
  return {
    onTouchStart: (e: TouchEvent) => {
      startY.current = e.touches[0]?.clientY ?? null;
    },
    onTouchMove: (e: TouchEvent) => {
      const y = e.touches[0]?.clientY;
      if (startY.current == null || y == null) return;
      offset(y - startY.current, false);
    },
    onTouchEnd: (e: TouchEvent) => {
      const y = e.changedTouches[0]?.clientY;
      const dy = startY.current == null || y == null ? 0 : y - startY.current;
      startY.current = null;
      if (dy > SWIPE_CLOSE_PX) onClose();
      else offset(0, true);
    },
    onTouchCancel: () => {
      startY.current = null;
      offset(0, true);
    },
  };
}
