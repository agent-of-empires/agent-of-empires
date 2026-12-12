// iOS can leave an installed iPhone app's window short by the status bar once the keyboard has been up, drawing
// nothing below it until the app is relaunched. On the unconfirmed premise that a change in the document's height
// makes WebKit measure its window again, `<html>` collapses for two frames when the window reads shorter than the
// tallest seen at its width, and on every return to the app; the fixed root keeps its layout throughout. The daemon
// log records each launch's window and every short one, to show on a device whether the window comes back.

import { listen } from "../hooks/domEvents";
import { mayHaveSoftKeyboard } from "./editingFocus";
import { reportError } from "./logger";
import { isStandalone } from "./platform";

/** Outlasts the keyboard's slide, so the window has settled before it is read. */
export const SETTLE_MS = 500;
/** Occlusion that means a soft keyboard, as useMobileKeyboard reads it. */
const KEYBOARD_MIN_PX = 100;

function safeAreaTop(): number {
  const probe = document.createElement("div");
  probe.style.cssText = "position:fixed;top:0;width:0;visibility:hidden;height:env(safe-area-inset-top)";
  document.body.appendChild(probe);
  const height = probe.offsetHeight;
  probe.remove();
  return height;
}

export function installIosViewportRemeasure(
  iPhoneStandalone = /iPhone|iPod/.test(navigator.userAgent) && isStandalone(),
): () => void {
  if (!iPhoneStandalone) return () => {};
  const html = document.documentElement;
  const tallestByWidth = new Map<number, number>();
  let frame = 0;
  let checkTimer: ReturnType<typeof setTimeout> | undefined;
  let resultTimer: ReturnType<typeof setTimeout> | undefined;
  let launchLogged = false;
  let resumedBy: string | null = null;

  const log = (message: string, level: "info" | "warn" = "warn") =>
    reportError(message, { level, target: "viewport.remeasure" });
  const describe = () => `${window.innerWidth}x${window.innerHeight} screen ${screen.width}x${screen.height}`;
  const tallest = () => tallestByWidth.get(window.innerWidth) ?? 0;
  const keyboardPossible = () => mayHaveSoftKeyboard(document.activeElement);
  // iOS can drop the keyboard on an app switch and keep the input focused, so focus alone is not a keyboard.
  const keyboardUp = () => {
    const vv = window.visualViewport;
    return keyboardPossible() && (!vv || window.innerHeight - vv.height > KEYBOARD_MIN_PX);
  };

  // A reading with a keyboard possible may be mid-slide; `screen` keeps its portrait dimensions on iOS.
  const record = () => {
    if (keyboardPossible()) return;
    const { innerWidth: width, innerHeight: height } = window;
    const screenHeight =
      height >= width ? Math.max(screen.width, screen.height) : Math.min(screen.width, screen.height);
    tallestByWidth.set(width, Math.min(screenHeight, Math.max(height, tallest())));
  };

  const cancel = () => {
    resumedBy = null;
    cancelAnimationFrame(frame);
    clearTimeout(checkTimer);
    clearTimeout(resultTimer);
    html.style.removeProperty("height");
  };

  const remeasure = (reason: string) => {
    const { innerWidth: width, innerHeight: before } = window;
    const short = before < tallest();
    cancelAnimationFrame(frame);
    html.style.height = "0px";
    frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => {
        html.style.removeProperty("height");
        clearTimeout(resultTimer);
        resultTimer = setTimeout(() => {
          // A keyboard or a rotation since would be mistaken for the outcome; a focus change cancels this timer.
          if (!keyboardUp() && window.innerWidth === width && (short || window.innerHeight !== before))
            log(
              `remeasure on ${reason}: height ${before} -> ${window.innerHeight}, tallest ${tallest()}, ${describe()}`,
            );
          record();
        }, SETTLE_MS);
      });
    });
  };

  // One check serves every event, so a focusout cannot drop a return's remeasure.
  const check = () => {
    const reason = resumedBy;
    resumedBy = null;
    if (reason && !launchLogged) {
      launchLogged = true;
      const nav = performance.getEntriesByType?.("navigation")[0] as PerformanceNavigationTiming | undefined;
      log(`launch ${describe()} safe top ${safeAreaTop()} nav ${nav?.type ?? "unknown"}`, "info");
    }
    if (keyboardUp()) return;
    if (reason) remeasure(reason);
    else if (window.innerHeight < tallest()) remeasure("focusout");
    else record();
  };
  const scheduleCheck = () => {
    clearTimeout(checkTimer);
    checkTimer = setTimeout(check, SETTLE_MS);
  };

  const onFocusIn = (e: Event) => {
    if (mayHaveSoftKeyboard(e.target as Element | null)) clearTimeout(resultTimer);
  };
  const onFocusOut = () => {
    clearTimeout(resultTimer);
    scheduleCheck();
  };
  const onResume = (e: Event) => {
    // Frames stop while hidden, which would hold `<html>` collapsed until the app is back.
    if (document.visibilityState !== "visible") return cancel();
    resumedBy = e.type;
    scheduleCheck();
  };

  record();
  const stop = [
    listen(record, [window, "resize"]),
    listen(onFocusIn, [document, "focusin"]),
    listen(onFocusOut, [document, "focusout"]),
    listen(onResume, [document, "visibilitychange"], [window, "pageshow"]),
  ];
  return () => {
    for (const off of stop) off();
    cancel();
  };
}
