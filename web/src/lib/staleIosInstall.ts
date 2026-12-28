// iOS reads `apple-mobile-web-app-status-bar-style` only when an app is added to the Home Screen, so an iPhone app
// added while index.html asked for `black-translucent` keeps it. There iOS draws the app under the status bar but
// sizes its window as if below it, leaving a status-bar-tall band at the bottom that nothing can draw into. One added
// while it asked for `black` keeps a black strip behind the clock, whatever the theme. The page now asks for `default`,
// which only re-adding the app picks up.

import { listen } from "../hooks/domEvents";
import { reportError } from "./logger";
import { isStandalone } from "./platform";
import { safeGetItem, safeSetItem } from "./safeStorage";
import { getResolvedTheme, readCachedResolvedTheme } from "./theme";
import { reportInfo, reportStayingInfo } from "./toastBus";

/** Lets iOS settle the launch window before it is read. */
export const CHECK_DELAY_MS = 1500;

export const REINSTALL_NOTICE =
  "This app leaves a gap at the bottom of the screen. Remove it from your Home Screen and add it again from Safari to fix it. You may need to sign in and turn on notifications again.";

export const STRIP_NOTICE =
  "This app keeps a black strip behind the clock. To have it follow your theme, remove the app from your Home Screen and add it again from Safari. You will need to sign in and turn on notifications again.";

// Set once an install needs no strip notice. It belongs to this install, so it is no Daemon setting. The window's size
// can't tell `black` from `default`, but an installed app has its own storage, empty at first: one that has cached a
// theme without this mark was added before the page asked for `default`.
export const INSTALL_KEY = "aoe-ios-install";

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

/**
 * Whether iOS colours the strip from the page: iOS 26 and later (#top-edge in index.css). The userAgent can't tell: from
 * 26 on it says iOS 18, and a Home Screen app's names no Safari version. So this asks for CSS WebKit has had since 26.0.
 */
const stripFollowsPage = () => window.CSS?.supports?.("anchor-name", "--a") ?? false;

export function warnOfStaleIosInstall(
  iPhoneStandalone = /iPhone|iPod/.test(navigator.userAgent) && isStandalone(),
  read: () => WindowReading = readWindow,
): () => void {
  const settle = () => safeSetItem(INSTALL_KEY, "settled");
  const old = safeGetItem(INSTALL_KEY) === null && readCachedResolvedTheme() !== null;
  // Browser tabs are marked too, should iOS start a new app with a copy of Safari's storage.
  if (!old || !iPhoneStandalone) settle();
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
    // Left unmarked on an older iOS, so an update to 26 brings the notice.
    const blackStrip = old && stripFollowsPage() && getResolvedTheme()?.appearance === "light";
    if (band) reportInfo(REINSTALL_NOTICE);
    else if (blackStrip) reportStayingInfo(STRIP_NOTICE);
    // Either notice has the app re-added, which settles the strip as well.
    if (band || blackStrip) settle();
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
