// The resolved theme store: applies the server's CSS variable projection to <html>, caches it for the next cold paint, and notifies JS consumers.

export type ThemeAppearance = "dark" | "light";

export type ResolvedThemeSource = "builtin" | "custom" | "fallback";

export interface CssVarProjection {
  cssVars: Record<string, string>;
}

export interface ResolvedTheme {
  name: string;
  source: ResolvedThemeSource;
  appearance: ThemeAppearance;
  web: CssVarProjection;
  terminal: CssVarProjection;
  syntax: { shikiTheme: string };
}

import { safeGetItem, safeSetItem } from "./safeStorage";

// Also read by public/theme-bootstrap.js, and its `storage` event syncs other windows.
export const THEME_STORAGE_KEY = "aoe-resolved-theme";

export function readCachedResolvedTheme(): ResolvedTheme | null {
  return parseTheme(safeGetItem(THEME_STORAGE_KEY));
}

export function parseTheme(raw: string | null): ResolvedTheme | null {
  if (!raw) return null;
  try {
    return JSON.parse(raw) as ResolvedTheme;
  } catch {
    return null;
  }
}

// The one source of truth for the active theme: <html> carries it as CSS variables, and JS
// consumers (Shiki, plugin frames) subscribe here instead of reading the cache themselves.
let current: ResolvedTheme | null | undefined;
const listeners = new Set<() => void>();

export function getResolvedTheme(): ResolvedTheme | null {
  if (current === undefined) current = readCachedResolvedTheme();
  return current;
}

export function subscribeTheme(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The surface at a page's top edge: "950" under a phone's landing page and drawer, "900" everywhere else. */
export type PageSurface = "900" | "950";
let pageSurface: PageSurface = "900";
// Written out in full: a Rust test looks up every colour variable this source names.
const SURFACE_VARS = { "900": "--color-surface-900", "950": "--color-surface-950" };

// `theme-color` takes no CSS variable, so the resolved colour is copied into it.
function paintThemeColor(): void {
  const color = getComputedStyle(document.documentElement).getPropertyValue(SURFACE_VARS[pageSurface]).trim();
  if (color) document.querySelector('meta[name="theme-color"]')?.setAttribute("content", color);
}

/** Matches the browser's own bar, and the strip behind an iPhone's clock (#top-edge), to the surface beneath it. */
export function setPageSurface(surface: PageSurface): void {
  pageSurface = surface;
  document.documentElement.dataset.pageSurface = surface;
  paintThemeColor();
}

// Written out in full: a Rust test looks up every colour variable this source names.
const FILL_TEXTS = [
  ["--color-surface-900", "--color-status-unread-badge-text"],
  ["--color-surface-900", "--color-status-waiting-badge-text"],
  ["--color-surface-800", "--color-status-waiting-control-text"],
] as const;
const COUNT_VARS = [
  ["--color-status-error", "--color-status-error-count", "--color-status-error-count-text"],
  ["--color-status-unread", "--color-status-unread-count", "--color-status-unread-count-text"],
  ["--color-status-waiting", "--color-status-waiting-count", "--color-status-waiting-count-text"],
] as const;

/** The WCAG luminance of a `#rgb` or `#rrggbb` colour; null for anything else, as a cache may hold. */
function luminance(color: unknown): number | null {
  const m = typeof color === "string" && color.match(/^#([0-9a-f]{3}|[0-9a-f]{6})$/i)?.[1];
  if (!m) return null;
  const hex = m.length === 3 ? [...m].map((c) => c + c).join("") : m;
  const [r, g, b] = [0, 2, 4].map((i) => {
    const v = parseInt(hex.slice(i, i + 2), 16) / 255;
    return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r! + 0.7152 * g! + 0.0722 * b!;
}
/** Black or white, whichever reads better by WCAG contrast. */
const readableOn = (color: unknown) => {
  const lum = luminance(color);
  return lum === null ? null : (lum + 0.05) / 0.05 >= 1.05 / (lum + 0.05) ? "#000000" : "#ffffff";
};

/**
 * A projection cached by an older release has no count colours, and their CSS defaults reuse its status text, which
 * need not read on a count's fill. Fill in each one missing as resolved.rs does where no tint reads: the toggles'
 * counts and a waiting ☰ black or white on their fill, a group count's fill its hue opaque under black or white.
 */
export function withCountFallbacks(vars: Record<string, string>): Record<string, string> {
  const out = { ...vars };
  for (const [fill, text] of FILL_TEXTS) {
    const readable = readableOn(vars[fill]);
    if (!(text in vars) && readable) out[text] = readable;
  }
  for (const [hueVar, fill, fillText] of COUNT_VARS) {
    const hue = vars[hueVar];
    const text = readableOn(hue);
    if (fill in vars || fillText in vars || !hue || !text) continue;
    out[fill] = hue;
    out[fillText] = text;
  }
  return out;
}

/** Marks a background on which pale text on a dark tint still reads better than the dark text on a light tint that
 *  `light-ground:` utilities (index.css) hold. Measured: the last hue, sky, changes over at a luminance of 0.44. */
function markGround(vars: Record<string, string>): void {
  const lum = luminance(vars["--color-surface-900"]);
  document.documentElement.toggleAttribute("data-dark-ground", lum !== null && lum < 0.45);
}

/** Before the first render: the bootstrap painted the cached projection, without the count colours an older one lacks
 *  and the mark for a dark background. */
export function completeCachedTheme(): void {
  const vars: unknown = readCachedResolvedTheme()?.web?.cssVars;
  if (!vars || typeof vars !== "object") return;
  markGround(vars as Record<string, string>);
  for (const [name, value] of Object.entries(withCountFallbacks(vars as Record<string, string>))) {
    if (!(name in vars)) document.documentElement.style.setProperty(name, value);
  }
}

/** Paints `theme` on <html> and notifies subscribers; `persist` is false when another window already cached it. */
export function setResolvedTheme(theme: ResolvedTheme, persist = true): void {
  // setProperty needs no CSP allowance and repaints Tailwind utilities immediately.
  const root = document.documentElement;
  for (const [name, value] of Object.entries({ ...withCountFallbacks(theme.web.cssVars), ...theme.terminal.cssVars })) {
    root.style.setProperty(name, value);
  }
  root.dataset.theme = theme.name;
  root.dataset.themeAppearance = theme.appearance;
  markGround(theme.web.cssVars);
  root.style.colorScheme = theme.appearance;
  paintThemeColor();
  if (persist) safeSetItem(THEME_STORAGE_KEY, JSON.stringify(theme));
  current = theme;
  for (const listener of listeners) listener();
}
