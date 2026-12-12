// iOS can leave an installed app's window short by the status bar once the keyboard has been up, until the app is
// relaunched, and `100%` follows it into a dead band at the bottom. The fixed root takes the tallest window seen at
// the current width instead, read only while no focused control can hold a keyboard up.

import { listen } from "../hooks/domEvents";
import { raisesKeyboard } from "./editingFocus";
import { isIOS, isStandalone } from "./platform";

const tallestByWidth = new Map<number, number>();

/** The app's window height: `innerHeight`, or the taller window iOS reported earlier at this width. */
export function appWindowHeight(): number {
  return Math.max(window.innerHeight, tallestByWidth.get(window.innerWidth) ?? 0);
}

export function installIosWindowHeight(iosStandalone = isIOS() && isStandalone()): () => void {
  if (!iosStandalone) return () => {};
  const root = document.documentElement;
  const vv = window.visualViewport;
  const update = () => {
    const { innerWidth: width, innerHeight: height } = window;
    // A resized iPad window can be shorter in earnest; only a screen-wide one is pinned.
    if (width !== screen.width && width !== screen.height) {
      root.style.removeProperty("--ios-window-height");
      return;
    }
    const active = document.activeElement;
    if (!(active instanceof HTMLIFrameElement) && !raisesKeyboard(active)) {
      tallestByWidth.set(width, Math.max(height, tallestByWidth.get(width) ?? 0));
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
