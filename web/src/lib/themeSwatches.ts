import { fetchResolvedTheme } from "./api";

/** The two colors a theme picker shows for a theme: the page background and the accent, as that theme paints them. */
export interface ThemeSwatch {
  background: string;
  accent: string;
}

// One fetch per theme for the page's life; a failed one is dropped so the next caller retries it.
const swatches = new Map<string, Promise<ThemeSwatch | null>>();

/** Reads the colors from the theme's resolved projection, so a picker never keeps its own copy of a palette. */
export function loadThemeSwatch(name: string): Promise<ThemeSwatch | null> {
  const cached = swatches.get(name);
  if (cached) return cached;
  const pending = fetchResolvedTheme(name).then((theme) => {
    const background = theme?.web.cssVars["--color-surface-900"];
    // brand-500 is the theme's own accent in both the dark and the light ramp.
    const accent = theme?.web.cssVars["--color-brand-500"];
    return background && accent ? { background, accent } : null;
  });
  swatches.set(name, pending);
  void pending.then((swatch) => {
    if (!swatch && swatches.get(name) === pending) swatches.delete(name);
  });
  return pending;
}
