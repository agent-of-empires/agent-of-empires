import { useEffect } from "react";

import { appFontValue } from "../lib/terminalFonts";
import { useWebSettings } from "./useWebSettings";

/** Applies the picked font to the whole app through `--aoe-app-font`, which `--font-sans` and `--font-mono` read. */
export function useAppFont() {
  const family = useWebSettings().settings.terminalFontFamily;
  useEffect(() => {
    const style = document.documentElement.style;
    const value = appFontValue(family);
    if (value) style.setProperty("--aoe-app-font", value);
    else style.removeProperty("--aoe-app-font");
  }, [family]);
}
