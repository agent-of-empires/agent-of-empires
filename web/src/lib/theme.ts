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
const STATUS_WORD_VARS = [
  ["--color-status-error", "--color-status-error-text"],
  ["--color-status-waiting", "--color-status-waiting-text"],
  ["--color-status-running", "--color-status-running-text"],
  ["--color-status-starting", "--color-status-starting-text"],
  ["--color-status-stopped", "--color-status-stopped-text"],
] as const;
const TEXT_CONTRAST_RATIO = 4.5;

type Rgb = [number, number, number];
const BLACK: Rgb = [0, 0, 0];
const WHITE: Rgb = [255, 255, 255];

function parseColor(color: unknown): Rgb | null {
  const m = typeof color === "string" && color.match(/^#([0-9a-f]{3}|[0-9a-f]{6})$/i)?.[1];
  if (!m) return null;
  const hex = m.length === 3 ? [...m].map((c) => c + c).join("") : m;
  return [0, 2, 4].map((i) => parseInt(hex.slice(i, i + 2), 16)) as Rgb;
}
const hexOf = ([r, g, b]: Rgb) => `#${[r, g, b].map((v) => Math.round(v).toString(16).padStart(2, "0")).join("")}`;
function mixColor(a: Rgb, b: Rgb, t: number): Rgb {
  return [0, 1, 2].map((i) => a[i]! * (1 - t) + b[i]! * t) as Rgb;
}
function luminance([r, g, b]: Rgb): number {
  const lin = (v: number) => {
    const s = v / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b);
}
function contrastRatio(a: Rgb, b: Rgb): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi! + 0.05) / (lo! + 0.05);
}
const readableOnColor = (bg: Rgb) => (contrastRatio(BLACK, bg) >= contrastRatio(WHITE, bg) ? BLACK : WHITE);
const readableOn = (color: unknown) => {
  const rgb = parseColor(color);
  return rgb ? hexOf(readableOnColor(rgb)) : null;
};

/** Surfaces a phone status word can sit on: page, cards, drawer and the open row's fill. */
function statusWordSurfaces(vars: Record<string, string>): Rgb[] {
  const surfaces: Rgb[] = [];
  for (const name of ["--color-surface-900", "--color-surface-850", "--color-surface-800", "--color-surface-950"]) {
    const rgb = parseColor(vars[name]);
    if (rgb) surfaces.push(rgb);
  }
  const border = parseColor(vars["--color-surface-700"]);
  const drawer = parseColor(vars["--color-surface-950"]);
  if (border && drawer) surfaces.push(mixColor(border, drawer, 0.3));
  // The open sidebar row is surface-700 at 70% over surface-950.
  if (border && drawer) surfaces.push(mixColor(drawer, border, 0.7));
  return surfaces;
}

/** Lifts `hue` toward the surface's readable pole until it clears 4.5:1 on every surface, as resolved.rs does. */
function readableStatusText(hue: Rgb, surfaces: Rgb[]): string | null {
  if (surfaces.length === 0) return null;
  const pole = readableOnColor(surfaces[0]!);
  let best = hue;
  let bestWorst = -1;
  for (let step = 0; step <= 50; step++) {
    const candidate = mixColor(hue, pole, step / 50);
    const worst = Math.min(...surfaces.map((s) => contrastRatio(candidate, s)));
    if (worst >= TEXT_CONTRAST_RATIO) return hexOf(candidate);
    if (worst > bestWorst) {
      bestWorst = worst;
      best = candidate;
    }
  }
  return hexOf(best);
}

/**
 * A projection cached by an older release can lack count colours and the newer status-word text tokens.
 * Their CSS defaults are the dark palette, which need not read on a light cache. Fill each missing one as
 * resolved.rs projects it: counts under black or white on their fill, status words lifted to 4.5:1.
 */
export function withThemeFallbacks(vars: Record<string, string>): Record<string, string> {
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
  const surfaces = statusWordSurfaces(vars);
  for (const [hueVar, textVar] of STATUS_WORD_VARS) {
    if (textVar in out) continue;
    const hue = parseColor(vars[hueVar]);
    if (!hue) continue;
    const text = readableStatusText(hue, surfaces);
    if (text) out[textVar] = text;
  }
  return out;
}

/** Before the first render: the bootstrap painted the cached projection, without the fallbacks an older one lacks. */
export function fillCachedThemeFallbacks(): void {
  const vars: unknown = readCachedResolvedTheme()?.web?.cssVars;
  if (!vars || typeof vars !== "object") return;
  for (const [name, value] of Object.entries(withThemeFallbacks(vars as Record<string, string>))) {
    if (!(name in vars)) document.documentElement.style.setProperty(name, value);
  }
}

/** Paints `theme` on <html> and notifies subscribers; `persist` is false when another window already cached it. */
export function setResolvedTheme(theme: ResolvedTheme, persist = true): void {
  // setProperty needs no CSP allowance and repaints Tailwind utilities immediately.
  const root = document.documentElement;
  for (const [name, value] of Object.entries({ ...withThemeFallbacks(theme.web.cssVars), ...theme.terminal.cssVars })) {
    root.style.setProperty(name, value);
  }
  root.dataset.theme = theme.name;
  root.dataset.themeAppearance = theme.appearance;
  root.style.colorScheme = theme.appearance;
  paintThemeColor();
  if (persist) safeSetItem(THEME_STORAGE_KEY, JSON.stringify(theme));
  current = theme;
  for (const listener of listeners) listener();
}
