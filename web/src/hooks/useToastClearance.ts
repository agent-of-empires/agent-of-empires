import { useEffect, type RefObject } from "react";

// The toast list sits in the bottom right corner, where a Session's composer keeps its controls. While a composer
// is on screen, the list rises above the highest one (Toasts.tsx reads this variable).
const VAR = "--toast-clearance";
const clearances = new Map<object, number>();
// The window height the published cap was taken for.
let cappedFor = 0;

function publish() {
  cappedFor = window.innerHeight;
  const root = document.documentElement.style;
  if (clearances.size === 0) return root.removeProperty(VAR);
  // Leave room for a toast whatever a composer reports (6rem at the default 16px root size).
  const clearance = Math.min(Math.max(...clearances.values()), Math.max(0, window.innerHeight - 96));
  root.setProperty(VAR, `${clearance}px`);
}

/** Keeps toasts clear of `ref`, from its top edge down to the bottom of the screen, while `active`. */
export function useToastClearance(ref: RefObject<HTMLElement | null>, active: boolean) {
  useEffect(() => {
    const el = ref.current;
    // A retained Session's composer, or one behind an open file, stays mounted but must not move the toasts.
    if (!el || !active) return;
    const key = {};
    let frame = 0;
    // One write per frame, however many resize or scroll events arrive in it.
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(measure);
    };
    const measure = () => {
      frame = 0;
      // Under a display:none ancestor the top reads 0, which would claim the whole screen.
      const shown = el.checkVisibility?.({ visibilityProperty: true }) ?? el.getClientRects().length > 0;
      const clearance = shown ? Math.max(0, window.innerHeight - el.getBoundingClientRect().top) : 0;
      if (clearance === clearances.get(key) && cappedFor === window.innerHeight) return;
      clearances.set(key, clearance);
      publish();
      // A layout change can land a frame after the event that caused it, so look again until it holds still.
      schedule();
    };
    measure();
    const observer = new ResizeObserver(schedule);
    observer.observe(el);
    // What moves the composer without resizing it resizes an ancestor: the wrapper's keyboard padding, or the
    // region that collapses it.
    for (let up = el.parentElement; up; up = up.parentElement) observer.observe(up);
    const vv = window.visualViewport;
    window.addEventListener("resize", schedule);
    vv?.addEventListener("resize", schedule);
    vv?.addEventListener("scroll", schedule);
    return () => {
      cancelAnimationFrame(frame);
      observer.disconnect();
      window.removeEventListener("resize", schedule);
      vv?.removeEventListener("resize", schedule);
      vv?.removeEventListener("scroll", schedule);
      clearances.delete(key);
      publish();
    };
  }, [ref, active]);
}
