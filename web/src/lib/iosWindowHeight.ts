// iOS can leave an installed iPhone app's window short by the status bar once the keyboard has been up, until the
// app is relaunched, and `100%` follows it into a dead band at the bottom. An iPhone app's window never shrinks in
// earnest, so the fixed root takes the tallest window seen at the current width instead, read only while no focused
// control can hold a keyboard up and never past the screen. iPad windows resize, so they keep `100%`.

import { listen } from "../hooks/domEvents";
import { mayHaveSoftKeyboard } from "./editingFocus";
import { isStandalone } from "./platform";

const tallestByWidth = new Map<number, number>();

/** The app's window height: `innerHeight`, or the taller window iOS reported earlier at this width. */
export function appWindowHeight(): number {
  return Math.max(window.innerHeight, tallestByWidth.get(window.innerWidth) ?? 0);
}

export function installIosWindowHeight(
  iPhoneStandalone = /iPhone|iPod/.test(navigator.userAgent) && isStandalone(),
): () => void {
  if (!iPhoneStandalone) return () => {};
  const root = document.documentElement;
  const vv = window.visualViewport;
  const update = () => {
    const { innerWidth: width, innerHeight: height } = window;
    if (!mayHaveSoftKeyboard(document.activeElement)) {
      // `screen` keeps its portrait dimensions on iOS whichever way the phone is turned.
      const screenHeight =
        height >= width ? Math.max(screen.width, screen.height) : Math.min(screen.width, screen.height);
      tallestByWidth.set(width, Math.min(screenHeight, Math.max(height, tallestByWidth.get(width) ?? 0)));
    }
    root.style.setProperty("--ios-window-height", `${appWindowHeight()}px`);
  };
  update();
  const events: [EventTarget, string][] = [
    [window, "resize"],
    [document, "focusout"],
    [document, "visibilitychange"],
    [window, "pageshow"],
  ];
  if (vv) events.push([vv, "resize"], [vv, "scroll"]);
  const stop = listen(update, ...events);
  return () => {
    stop();
    tallestByWidth.clear();
    root.style.removeProperty("--ios-window-height");
  };
}
