import { useCallback, useEffect, useRef, type RefObject } from "react";
import { useSnapshotStore } from "./useSnapshotStore";
import { listen } from "./domEvents";
import { isIOS } from "../lib/platform";
import { raisesKeyboard } from "../lib/editingFocus";
import { appWindowHeight } from "../lib/iosWindowHeight";

interface MobileKeyboardSnapshot {
  isMobile: boolean;
  keyboardOpen: boolean;
  keyboardHeight: number;
}

const RESUME_SETTLE_MS = 500;
/** By time, not frames: a 120 Hz screen runs a keyboard animation in twice the frames. */
const POLL_STABLE_MS = 150;
const POLL_MAX_MS = 1500;

/** A soft keyboard is only up for a focused editable; an iframe's focus is inside it, so it may be one. */
function mayHaveSoftKeyboard(el: Element | null): boolean {
  return el instanceof HTMLIFrameElement || raisesKeyboard(el);
}

/**
 * `releaseOnResume` names an input with no visible tap target of its own: iOS can drop the keyboard on an app switch
 * while leaving it activeElement, so there it is blurred once the viewport settles without the keyboard it had before.
 */
export function useMobileKeyboard(releaseOnResume?: RefObject<HTMLElement | null>) {
  const { state, setState } = useSnapshotStore<MobileKeyboardSnapshot>(() => ({
    isMobile: typeof window !== "undefined" && !!window.matchMedia?.("(pointer: coarse)").matches,
    keyboardOpen: false,
    keyboardHeight: 0,
  }));
  const update = useCallback(
    (partial: Partial<MobileKeyboardSnapshot>) => setState((prev) => ({ ...prev, ...partial })),
    [setState],
  );

  const rafRef = useRef(0);
  const fullHeightRef = useRef(0);

  useEffect(() => {
    if (typeof window === "undefined" || !window.matchMedia) return;
    const mql = window.matchMedia("(pointer: coarse)");
    const onChange = () =>
      update(mql.matches ? { isMobile: true } : { isMobile: false, keyboardOpen: false, keyboardHeight: 0 });
    mql.addEventListener?.("change", onChange);
    return () => mql.removeEventListener?.("change", onChange);
  }, [update]);

  useEffect(() => {
    if (!state.isMobile) return;
    const vv = window.visualViewport;
    if (!vv) return;

    fullHeightRef.current = Math.max(window.innerHeight, vv.height);

    let lastOpen = false;
    let lastPadding = 0;
    let softKeyboardFor: Element | null = null;

    const safeBottom =
      parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--safe-area-bottom")) || 0;

    const measure = () => {
      const currentVvH = vv.height;
      const focused = document.activeElement;
      const editing = mayHaveSoftKeyboard(focused);

      // With no keyboard possible the viewport is whole, so a baseline inflated by one odd reading cannot outlive it.
      if (!editing) fullHeightRef.current = Math.max(window.innerHeight, currentVvH);
      else if (currentVvH > fullHeightRef.current - 50) {
        fullHeightRef.current = Math.max(fullHeightRef.current, currentVvH);
      }

      const totalOcclusion = fullHeightRef.current - currentVvH;
      const open = editing && totalOcclusion > 100;

      const padding = open ? Math.max(0, appWindowHeight() - currentVvH - safeBottom) : 0;

      // Remembered per focus so a hardware keyboard, which never occludes, is not mistaken for a lost one.
      if (open) softKeyboardFor = focused;
      else if (softKeyboardFor !== focused) softKeyboardFor = null;

      if (open !== lastOpen || padding !== lastPadding) {
        lastOpen = open;
        lastPadding = padding;
        update({ keyboardOpen: open, keyboardHeight: padding });
      }

      return totalOcclusion;
    };

    // Viewport events can stop before a keyboard animation does, so the last height is polled for.
    const startPolling = () => {
      cancelAnimationFrame(rafRef.current);
      let startedAt: number | null = null;
      // Against the interval's first sample, so a slow slide under 1 px a frame still counts as movement.
      let stableSince = 0;
      let stableOcclusion = Number.NaN;
      const poll = (now: number) => {
        startedAt ??= now;
        const occlusion = measure();
        if (!(Math.abs(occlusion - stableOcclusion) < 1)) {
          stableSince = now;
          stableOcclusion = occlusion;
        }
        if (now - stableSince < POLL_STABLE_MS && now - startedAt < POLL_MAX_MS) {
          rafRef.current = requestAnimationFrame(poll);
        }
      };
      rafRef.current = requestAnimationFrame(poll);
    };

    let resumeTimer: ReturnType<typeof setTimeout> | null = null;
    const armResumeSettle = () => {
      if (resumeTimer) clearTimeout(resumeTimer);
      resumeTimer = setTimeout(() => {
        resumeTimer = null;
        measure();
        const input = releaseOnResume?.current;
        if (input && isIOS() && !lastOpen && input === document.activeElement && input === softKeyboardFor) {
          input.blur();
        }
      }, RESUME_SETTLE_MS);
    };

    const handleViewportChange = () => {
      measure();
      startPolling();
      if (resumeTimer) armResumeSettle();
    };

    const handleFocusIn = (e: Event) => {
      if (mayHaveSoftKeyboard(e.target as Element | null)) startPolling();
    };

    // WebKit's page-deactivation replay fires focusout with activeElement unchanged; only a real blur ends the focus.
    const handleFocusOut = () => {
      if (document.activeElement !== softKeyboardFor) softKeyboardFor = null;
      startPolling();
    };

    let orientTimer: ReturnType<typeof setTimeout> | null = null;
    const handleOrientationChange = () => {
      fullHeightRef.current = 0;
      if (orientTimer) clearTimeout(orientTimer);
      orientTimer = setTimeout(() => {
        fullHeightRef.current = Math.max(window.innerHeight, vv.height);
        measure();
      }, 500);
    };

    // Viewport events can be missed while suspended, and the settle waits out a viewport still moving on return.
    const handleResume = () => {
      if (resumeTimer) clearTimeout(resumeTimer);
      resumeTimer = null;
      if (document.visibilityState !== "visible") return;
      handleViewportChange();
      armResumeSettle();
    };

    measure();
    const stop = [
      listen(handleViewportChange, [vv, "resize"], [vv, "scroll"], [window, "scroll"]),
      listen(handleFocusIn, [document, "focusin"]),
      listen(handleFocusOut, [document, "focusout"]),
      listen(handleOrientationChange, [window, "orientationchange"]),
      listen(handleResume, [document, "visibilitychange"], [window, "pageshow"]),
    ];
    return () => {
      cancelAnimationFrame(rafRef.current);
      if (orientTimer) clearTimeout(orientTimer);
      if (resumeTimer) clearTimeout(resumeTimer);
      for (const off of stop) off();
    };
  }, [state.isMobile, update, releaseOnResume]);

  return state;
}
