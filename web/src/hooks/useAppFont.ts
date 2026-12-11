import { useEffect } from "react";

import { safeRemoveItem, safeSetItem } from "../lib/safeStorage";
import { appFontValue } from "../lib/terminalFonts";
import { useWebSettings } from "./useWebSettings";

/** The resolved `--aoe-app-font`, cached for /theme-bootstrap.js to apply before React mounts. */
export const APP_FONT_STORAGE_KEY = "aoe-app-font";

/** Applies the picked font to the whole app through `--aoe-app-font`, which `--font-sans` and `--font-mono` read. */
export function useAppFont() {
  const family = useWebSettings().settings.terminalFontFamily;
  useEffect(() => {
    const style = document.documentElement.style;
    const value = appFontValue(family);
    if (value) {
      style.setProperty("--aoe-app-font", value);
      safeSetItem(APP_FONT_STORAGE_KEY, value);
    } else {
      style.removeProperty("--aoe-app-font");
      safeRemoveItem(APP_FONT_STORAGE_KEY);
    }
  }, [family]);
}
