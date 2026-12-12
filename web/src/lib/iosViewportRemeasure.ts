// iOS can leave an installed iPhone app's window short by the status bar once the keyboard has been up, drawing
// nothing below it until the app is relaunched. A change in the document's height makes WebKit measure its window
// again, so `<html>` collapses for two frames when the window reads shorter than the tallest seen at its width, and on
// every return to the app; the fixed root keeps its layout throughout. The daemon log records each launch's window and
// every short one, to show on a device whether the window comes back.

import { listen } from "../hooks/domEvents";
import { mayHaveSoftKeyboard } from "./editingFocus";
import { reportError } from "./logger";
import { isStandalone } from "./platform";

/** Outlasts the keyboard's slide, so the window has settled before it is read. */
export const SETTLE_MS = 500;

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

  const log = (message: string) => reportError(message, { level: "warn", target: "viewport.remeasure" });
  const describe = () => `${window.innerWidth}x${window.innerHeight} screen ${screen.width}x${screen.height}`;
  const tallest = () => tallestByWidth.get(window.innerWidth) ?? 0;
  const keyboardPossible = () => mayHaveSoftKeyboard(document.activeElement);

  // A reading with a keyboard possible may be mid-slide; `screen` keeps its portrait dimensions on iOS.
  const record = () => {
    if (keyboardPossible()) return;
    const { innerWidth: width, innerHeight: height } = window;
    const screenHeight =
      height >= width ? Math.max(screen.width, screen.height) : Math.min(screen.width, screen.height);
    tallestByWidth.set(width, Math.min(screenHeight, Math.max(height, tallest())));
  };

  const afterSettle = (fn: () => void) => {
    clearTimeout(checkTimer);
    checkTimer = setTimeout(fn, SETTLE_MS);
  };

  const remeasure = (reason: string) => {
    const before = window.innerHeight;
    const short = before < tallest();
    cancelAnimationFrame(frame);
    html.style.height = "0px";
    frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => {
        html.style.removeProperty("height");
        clearTimeout(resultTimer);
        resultTimer = setTimeout(() => {
          if (short || window.innerHeight !== before)
            log(
              `remeasure on ${reason}: height ${before} -> ${window.innerHeight}, tallest ${tallest()}, ${describe()}`,
            );
          record();
        }, SETTLE_MS);
      });
    });
  };

  const onFocusOut = () =>
    afterSettle(() => {
      if (keyboardPossible()) return;
      if (window.innerHeight < tallest()) remeasure("focusout");
      else record();
    });

  const onResume = (e: Event) => {
    if (document.visibilityState !== "visible") return;
    afterSettle(() => {
      if (!launchLogged) {
        launchLogged = true;
        const nav = performance.getEntriesByType?.("navigation")[0] as PerformanceNavigationTiming | undefined;
        log(`launch ${describe()} safe top ${safeAreaTop()} nav ${nav?.type ?? "unknown"}`);
      }
      if (!keyboardPossible()) remeasure(e.type);
    });
  };

  record();
  const stop = [
    listen(record, [window, "resize"]),
    listen(onFocusOut, [document, "focusout"]),
    listen(onResume, [document, "visibilitychange"], [window, "pageshow"]),
  ];
  return () => {
    for (const off of stop) off();
    cancelAnimationFrame(frame);
    clearTimeout(checkTimer);
    clearTimeout(resultTimer);
    html.style.removeProperty("height");
  };
}
