// iOS reads `apple-mobile-web-app-status-bar-style` only when an app is added to the Home Screen, so an iPhone app
// added while index.html asked for `black-translucent` keeps it. There iOS draws the app under the status bar but
// sizes its window as if below it, leaving a status-bar-tall band at the bottom that nothing can draw into. The page
// now asks for `black`, which only re-adding the app picks up.

import { reportError } from "./logger";
import { isStandalone } from "./platform";
import { reportInfo } from "./toastBus";

/** Lets iOS settle the launch window before it is read. */
export const CHECK_DELAY_MS = 1500;

export const REINSTALL_NOTICE =
  "This app leaves a gap at the bottom of the screen. Remove it from your Home Screen and add it again from Safari to fix it.";

export interface WindowReading {
  safeTop: number;
  innerWidth: number;
  innerHeight: number;
  screenWidth: number;
  screenHeight: number;
}

/** Upright, under the status bar, and short of the screen by it. `screen` keeps its portrait size on iOS. */
export function hasTranslucentBand(r: WindowReading): boolean {
  return r.safeTop > 0 && r.innerWidth === r.screenWidth && Math.abs(r.screenHeight - r.safeTop - r.innerHeight) <= 1;
}

function readWindow(): WindowReading {
  const probe = document.createElement("div");
  probe.style.cssText = "position:fixed;top:0;width:0;visibility:hidden;height:env(safe-area-inset-top)";
  document.body.appendChild(probe);
  const safeTop = probe.offsetHeight;
  probe.remove();
  return {
    safeTop,
    innerWidth: window.innerWidth,
    innerHeight: window.innerHeight,
    screenWidth: screen.width,
    screenHeight: screen.height,
  };
}

export function warnOfStaleIosInstall(
  iPhoneStandalone = /iPhone|iPod/.test(navigator.userAgent) && isStandalone(),
  read: () => WindowReading = readWindow,
): () => void {
  if (!iPhoneStandalone) return () => {};
  const timer = setTimeout(() => {
    const r = read();
    if (!hasTranslucentBand(r)) return;
    reportError(
      `installed with a translucent status bar: window ${r.innerWidth}x${r.innerHeight}, screen ${r.screenWidth}x${r.screenHeight}, safe top ${r.safeTop}`,
      { level: "warn", target: "viewport.stale-install" },
    );
    reportInfo(REINSTALL_NOTICE);
  }, CHECK_DELAY_MS);
  return () => clearTimeout(timer);
}
