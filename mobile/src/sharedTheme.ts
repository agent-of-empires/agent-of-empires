import type { Server } from "./servers.ts";
import { contrast, PAGE_COLORS, READABLE, readLook, type Look } from "./theme.ts";

type Vars = Record<string, string>;

/** A theme with all its colors, as the dashboard takes it (web/src/lib/theme.ts). */
export interface PageTheme {
  name: string;
  source: string;
  appearance: "light" | "dark";
  web: { cssVars: Vars };
  terminal: { cssVars: Vars };
  syntax: { shikiTheme: string };
}

/** The whole theme is kept, since another server may not know its name. */
export interface AppTheme {
  label: string;
  /** The server it was picked from. Only that one can change its colors later, and not of a theme that aoe has. */
  from: string;
  theme: PageTheme;
}

export interface Theming {
  /** Each server's own, one for all, or one for each side of the phone's light and dark. */
  how: "each" | "one" | "phone";
  one: AppTheme | null;
  light: AppTheme | null;
  dark: AppTheme | null;
  /** The servers that show their own all the same. A server added later is not among them. */
  off: string[];
}

export const EACH_ITS_THEME: Theming = { how: "each", one: null, light: null, dark: null, off: [] };

/** The themes that come with aoe (src/theme/mod.rs), and what its picker calls them. */
const BUILTIN: Record<string, string> = {
  ...{ zinc: "dark", light: "light", empire: "empire", phosphor: "phosphor", dracula: "dracula" },
  ...{ "tokyo-night-storm": "tokyo-night-storm", "catppuccin-latte": "catppuccin-latte" },
  ...{ "rose-pine": "rose-pine", "deep-ocean": "deep-ocean" },
};

/** By name, and as its server says. Whether the colors are aoe's too, `mergeThemes` checks. */
export const isBuiltin = ({ name, source }: PageTheme) => source === "builtin" && Object.hasOwn(BUILTIN, name);

/** The theme over a server's page now, or null for its own. */
export function themeFor({ how, one, light, dark, off }: Theming, origin: string | undefined, phoneIsLight: boolean) {
  if (how === "each" || (origin && off.includes(origin))) return null;
  return (how === "one" ? one : phoneIsLight ? light : dark)?.theme ?? null;
}

export function switchTheme(theming: Theming, origin: string, on: boolean): Theming {
  const off = theming.off.filter((o) => o !== origin);
  return { ...theming, off: on ? off : [...off, origin] };
}

/** After a server was removed. The last one has no switch, so its page takes the theme. */
export function keepSwitches(theming: Theming, left: readonly Server[]): Theming {
  const off = theming.off.filter((origin) => left.length > 1 && left.some((s) => s.origin === origin));
  return { ...theming, off };
}

/** With its server, unless every aoe has it. No name holds a comma, so none can claim another server. */
export function themeTitle({ label, from, theme }: AppTheme, servers: readonly Server[], own = !isBuiltin(theme)) {
  return own ? `${label}, from ${servers.find((s) => s.origin === from)?.name ?? "a removed server"}` : label;
}

/** For a line of the settings. */
export function themeName({ how, one, light, dark, off }: Theming, servers: readonly Server[]): string {
  const title = (pick: AppTheme | null) => (pick ? themeTitle(pick, servers) : "Each server's own");
  const names = servers.filter((s) => off.includes(s.origin)).map((s) => s.name);
  const not = names.length > 0 ? `. Not on ${names.join(", ")}` : "";
  if (how === "phone") return `${title(light)} when the phone is light, ${title(dark)} when it is dark${not}`;
  return how === "one" && one ? title(one) + not : title(null);
}

const NAME = /^[\p{L}\p{N} _-]+(\.[\p{L}\p{N} _-]+)*$/u;
const isName = (value: unknown, limit: number): value is string =>
  typeof value === "string" && value.length <= limit && NAME.test(value);

/** Colors only. The selection in the terminal is the one that is see-through. */
function readVars(value: unknown, kind: "color" | "term"): Vars {
  const all = Object.entries(((value ?? {}) as { cssVars?: object }).cssVars ?? {});
  const fine = all.filter(
    ([name, color]) =>
      new RegExp(`^--${kind}-[a-z0-9-]{1,40}$`).test(name) &&
      typeof color === "string" &&
      (/^#[0-9a-f]{6}$/i.test(color) || (name === "--term-selection-bg" && /^rgba\([\d., ]{5,40}\)$/.test(color))),
  );
  return Object.fromEntries(fine.slice(0, 200));
}

/** What is almost invisible takes the color of the main text, so every page keeps its errors and its way to the list. */
function showText(vars: Vars): Vars {
  const lost = (name: string) =>
    /^--color-(text-(?!on-)|status-.*-text$)/.test(name) &&
    PAPER.some((under) => contrast(vars[name]!, vars[under]!) < 1.5);
  return Object.fromEntries(Object.keys(vars).map((name) => [name, vars[lost(name) ? "--color-text-primary" : name]!]));
}

const PAPER = ["900", "850", "800", "950"].map((step) => `--color-surface-${step}`);

/** A button's label and the button. */
const LABELS = [
  ["--color-text-on-brand", "--color-brand-600"],
  ["--color-text-on-status-error", "--color-status-error"],
] as const;

/**
 * Whether each label can be read on its button. A page would take a missing color from another theme, so a label needs
 * its button. An older aoe sends no label for errors: that one gets the color of the text or of the page.
 */
function labelsRead(vars: Vars): boolean {
  return LABELS.every(([label, button]) => {
    const under = vars[button];
    if (!under) return !vars[label];
    const [text, page] = [vars["--color-text-primary"]!, vars["--color-surface-900"]!];
    vars[label] ??= contrast(text, under) > contrast(page, under) ? text : page;
    return contrast(vars[label], under) >= READABLE;
  });
}

/** Nothing but readable colors and names, as a theme from one server goes to the pages of all others. */
export function readTheme(value: unknown): PageTheme | null {
  const { name, source, appearance, syntax, ...rest } = (value ?? {}) as Partial<Record<string, unknown>>;
  const web = readVars(rest.web, "color");
  const terminal = readVars(rest.terminal, "term");
  const shikiTheme = (syntax as { shikiTheme?: unknown } | undefined)?.shikiTheme;
  if (!isName(name, 128)) return null;
  if (typeof shikiTheme !== "string" || !/^[a-z0-9-]{1,60}$/i.test(shikiTheme)) return null;
  if (appearance !== "light" && appearance !== "dark") return null;
  const { "--term-fg": ink, "--term-bg": paper } = terminal;
  if (!ink || !paper || contrast(ink, paper) < READABLE) return null;
  const theme: PageTheme = {
    ...{ name, source: source === "builtin" ? "builtin" : "custom", appearance },
    ...{ web: { cssVars: web }, terminal: { cssVars: terminal }, syntax: { shikiTheme } },
  };
  return lookOf(theme) && labelsRead(web) ? { ...theme, web: { cssVars: showText(web) } } : null;
}

/** The app's own colors in a theme. */
export function lookOf({ appearance, web }: PageTheme): Look | null {
  const colors = Object.entries(PAGE_COLORS).map(([color, names]) => [
    color,
    names.map((name) => web.cssVars[name]).find(Boolean),
  ]);
  return readLook({ light: appearance === "light", colors: Object.fromEntries(colors) });
}

function readAppTheme(label: unknown, from: string, value: unknown): AppTheme | null {
  const theme = readTheme(value);
  if (!theme) return null;
  const known = isBuiltin(theme) ? BUILTIN[theme.name] : label;
  return { label: isName(known, 60) ? known : theme.name.slice(0, 60), from, theme };
}

/** What the page of a server answered. */
export function readThemes(value: unknown, from: string): AppTheme[] {
  if (!Array.isArray(value)) return [];
  return value
    .slice(0, 60)
    .map((item: { label?: unknown; theme?: unknown } | null) => readAppTheme(item?.label, from, item?.theme))
    .filter((theme) => theme !== null);
}

/** One version of aoe lifts the text of a status a little more than another, so that does not count. */
const VARIES = /^--color-status-(waiting|.*-text)$/;

export function isSame(a: AppTheme | null, b: AppTheme | null): boolean {
  if (!a || !b || a.theme.name !== b.theme.name || a.theme.source !== b.theme.source) return false;
  const [one, two] = [a, b].map(({ theme }) => ({ ...theme.web.cssVars, ...theme.terminal.cssVars }));
  return Object.keys(one!).every((name) => VARIES.test(name) || !two![name] || one![name] === two![name]);
}

/** A theme to choose. `own` says that it needs the name of its server. */
export type Choice = AppTheme & { own: boolean };

/** The same theme of several servers once, those that come with aoe first. */
export function mergeThemes(themes: readonly AppTheme[]): Choice[] {
  const all: AppTheme[] = [];
  for (const theme of themes) if (!all.some((known) => isSame(known, theme))) all.push(theme);
  const choices = all.map((choice) => ({
    ...choice,
    own: !isBuiltin(choice.theme) || all.some((t) => t !== choice && t.theme.name === choice.theme.name),
  }));
  return [...choices.filter((c) => !c.own), ...choices.filter((c) => c.own)];
}

const asPick = ({ label, from, theme }: AppTheme): AppTheme => ({ label, from, theme });

export const pickTheme = (theming: Theming, slot: "one" | "light" | "dark", theme: AppTheme): Theming => ({
  ...theming,
  [slot]: asPick(theme),
});

/**
 * The picks as their own servers have them now: a theme of one's own can change under its name. One that comes with aoe
 * stays as it was picked, since the list does not say which server it is from. And a pick for dark stays dark.
 */
export function renewPicks(theming: Theming, themes: readonly AppTheme[]): Theming {
  const renew = (pick: AppTheme | null) => {
    if (!pick || isBuiltin(pick.theme)) return pick;
    const { name, appearance } = pick.theme;
    const now = themes.find(({ from, theme }) => from === pick.from && theme.name === name);
    return now?.theme.appearance === appearance ? now : pick;
  };
  const { one, light, dark } = theming;
  const next = { ...theming, one: renew(one), light: renew(light), dark: renew(dark) };
  return JSON.stringify(next) === JSON.stringify(theming) ? theming : next;
}

/** Whether a removed server leaves a theme behind that nobody else has. */
export function leavesTheme({ how, one, light, dark }: Theming, origin: string): boolean {
  const shown = how === "each" ? [] : how === "one" ? [one] : [light, dark];
  return shown.some((pick) => pick?.from === origin && !isBuiltin(pick.theme));
}

/** Another way to choose, with a theme picked for it already: the last one, else one that looks like the page in front.
 *  Null when no theme fits. */
export function chooseHow(
  theming: Theming,
  how: Theming["how"],
  themes: readonly AppTheme[],
  look: Look,
): Theming | null {
  const find = (light: boolean) => {
    const fits = themes.filter(({ theme }) => (theme.appearance === "light") === light);
    const found = fits.find(({ theme }) => JSON.stringify(lookOf(theme)) === JSON.stringify(look)) ?? fits[0];
    return found ? asPick(found) : null;
  };
  // On all servers whenever it starts.
  const next = { ...theming, how, off: theming.how === "each" ? [] : theming.off };
  if (how === "one") next.one ??= find(look.light) ?? find(!look.light);
  if (how === "phone") {
    next.light ??= find(true);
    next.dark ??= find(false);
  }
  const missing = how === "one" ? !next.one : how === "phone" && !(next.light && next.dark);
  return missing ? null : next;
}

export function readStoredTheming(json: string | null): Theming {
  const pick = (value: unknown): AppTheme | null => {
    const { label, from, theme } = (value ?? {}) as Partial<Record<string, unknown>>;
    return typeof from === "string" ? readAppTheme(label, from, theme) : null;
  };
  try {
    const { how, one, light, dark, off } = JSON.parse(json ?? "{}") as Partial<Record<string, unknown>>;
    const picks = { one: pick(one), light: pick(light), dark: pick(dark) };
    const own = Array.isArray(off) ? off.filter((origin) => typeof origin === "string") : [];
    return { how: how === "one" || how === "phone" ? how : "each", ...picks, off: own };
  } catch {
    return EACH_ITS_THEME;
  }
}
