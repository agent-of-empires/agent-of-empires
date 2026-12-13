// iOS reads `apple-mobile-web-app-status-bar-style` only when an app is added to the Home Screen, so an iPhone app
// added while index.html asked for `black-translucent` keeps it. There iOS draws the app under the status bar but
// sizes its window as if below it, leaving a status-bar-tall band at the bottom that nothing can draw into. The page
// now asks for `black`, which only re-adding the app picks up.

import { listen } from "../hooks/domEvents";
import { reportError } from "./logger";
import { isStandalone } from "./platform";
import { reportInfo } from "./toastBus";

/** Lets iOS settle the launch window before it is read. */
export const CHECK_DELAY_MS = 1500;

export const REINSTALL_NOTICE =
  "This app leaves a gap at the bottom of the screen. Remove it from your Home Screen and add it again from Safari to fix it. You may need to sign in and turn on notifications again.";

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
  let timer: ReturnType<typeof setTimeout> | undefined;
  const check = () => {
    const r = read();
    // The band is read only upright, so a landscape reading waits for a rotation.
    if (r.innerWidth !== r.screenWidth) return;
    stop();
    // Logged on every launch, so a band left after re-adding the app still shows in the daemon log.
    const band = hasTranslucentBand(r);
    reportError(
      `${band ? "translucent status bar band" : "launch"}: window ${r.innerWidth}x${r.innerHeight}, screen ${r.screenWidth}x${r.screenHeight}, safe top ${r.safeTop}`,
      { level: band ? "warn" : "info", target: "viewport.install" },
    );
    if (band) reportInfo(REINSTALL_NOTICE);
  };
  const schedule = () => {
    clearTimeout(timer);
    timer = setTimeout(check, CHECK_DELAY_MS);
  };
  const offResize = listen(schedule, [window, "resize"]);
  const stop = () => {
    clearTimeout(timer);
    offResize();
  };
  schedule();
  return stop;
}
