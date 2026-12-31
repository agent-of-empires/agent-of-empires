import assert from "node:assert/strict";
import { test } from "node:test";
import vm from "node:vm";
import { bridgeScript, readMessage } from "./bridge.ts";
import {
  chooseHow,
  keepSwitches,
  EACH_ITS_THEME,
  leavesTheme,
  lookOf,
  mergeThemes,
  pickTheme,
  readStoredTheming,
  readTheme,
  readThemes,
  renewPicks,
  switchTheme,
  themeName,
  themeFor,
  themeTitle,
  type PageTheme,
  type Theming,
} from "./sharedTheme.ts";
import { DEFAULT_LOOK, PAGE_COLORS } from "./theme.ts";
import { setThemeScript } from "./themePage.ts";

const STUDIO = "https://studio.example.ts.net";
const MINI = "https://mini.example.ts.net";
const SERVERS = [
  { origin: STUDIO, name: "Studio" },
  { origin: MINI, name: "Mini" },
];

function make(name: string, surface: string, over: Partial<PageTheme> = {}, vars: Record<string, string> = {}) {
  const light = over.appearance === "light";
  const ink = light ? "#111111" : "#eeeeee";
  const under = ["surface", "raised", "sheet", "field", "onBrand"];
  const web = Object.entries(PAGE_COLORS).map(([color, [first]]) => [first, under.includes(color) ? surface : ink]);
  return {
    ...{ name, source: "builtin", appearance: "dark" },
    web: { cssVars: { ...Object.fromEntries(web), "--color-brand-600": ink, ...vars } },
    terminal: { cssVars: { "--term-bg": surface, "--term-fg": ink, "--term-selection-bg": "rgba(1, 2, 3, 0.35)" } },
    syntax: { shikiTheme: "github-dark" },
    ...over,
  } as PageTheme;
}
const DRACULA = make("dracula", "#282a36");
const LIGHT = make("light", "#ffffff", { appearance: "light" });
const OF_HARBOR = { appearance: "light", source: "custom" } as const;
const HARBOR = make("harbor", "#eef4f6", OF_HARBOR);
const list = (from: string, ...themes: PageTheme[]) =>
  readThemes(
    themes.map((theme) => ({ label: theme.name, theme })),
    from,
  );
const one = (from: string, theme: PageTheme): Theming =>
  pickTheme({ ...EACH_ITS_THEME, how: "one" }, "one", list(from, theme)[0]!);

test("only colors and names of a server's theme reach the other servers' pages", () => {
  assert.deepEqual(readTheme(HARBOR), HARBOR);
  const bad = {
    "--color-x": "url(https://example.com/x)",
    "background-image": "#ffffff",
    "--color-y": "rgba(0,0,0,0)",
  };
  assert.deepEqual(readTheme({ ...make("harbor", "#eef4f6", OF_HARBOR, bad), more: "x" }), HARBOR);
  assert.equal(readTheme(make("harbor", "#eef4f6", OF_HARBOR, { "--color-surface-900": "red" })), null);
  for (const name of ["..", "a/b", "Nord, from Mini", "a\u202eb", "\ud800", "x".repeat(200)]) {
    assert.equal(readTheme({ ...HARBOR, name }), null, name);
  }
  assert.ok(readTheme({ ...HARBOR, name: "Grün v1.2 (mine)".replace(/[()]/g, "") }));
  assert.equal(readThemes([{ label: "Nord, from Mini", theme: HARBOR }], STUDIO)[0]!.label, "harbor");
  assert.equal(readThemes(Array(5000).fill({ label: "x", theme: HARBOR }), STUDIO).length, 60);
});

test("a theme that can't be read is refused, and a weak second color becomes the text's", () => {
  for (const under of ["--color-surface-900", "--color-surface-800", "--color-surface-850", "--color-surface-950"]) {
    assert.equal(readTheme(make("harbor", "#eef4f6", OF_HARBOR, { [under]: "#111111" })), null, under);
  }
  const term = { cssVars: { "--term-bg": "#111111", "--term-fg": "#111111" } };
  assert.equal(readTheme({ ...DRACULA, terminal: term }), null);
  const weak = readTheme(
    make("dracula", "#282a36", {}, { "--color-text-dim": "#282a36", "--color-brand-400": "#444444" }),
  )!;
  assert.equal(lookOf(weak)!.colors.link, "#eeeeee");
  assert.equal(weak.web.cssVars["--color-text-dim"], "#eeeeee", "in the pages too");
  const picked = one(STUDIO, HARBOR);
  const gone = make("harbor", "#111111", { source: "custom" }, { "--color-text-primary": "#111111" });
  assert.equal(renewPicks(picked, list(STUDIO, gone)), picked);
  const stored = JSON.stringify({ ...picked, one: { ...picked.one, theme: gone } });
  assert.equal(themeFor(readStoredTheming(stored), MINI, false), null, "nor from the phone's own storage");
});

test("a pick changes only with the server it came from", () => {
  const picked = one(MINI, HARBOR);
  const pink = make("harbor", "#ffeeee", OF_HARBOR);
  assert.equal(renewPicks(picked, list(STUDIO, pink)), picked);
  assert.deepEqual(renewPicks(picked, list(MINI, pink)).one?.theme, pink);
  assert.deepEqual(readStoredTheming(JSON.stringify(picked)), picked);
  assert.equal(readStoredTheming("{").how, "each");
});

test("a theme that comes with aoe stays as it was picked, whatever its server says later", () => {
  const picked = one(STUDIO, DRACULA);
  assert.equal(renewPicks(picked, list(STUDIO, make("dracula", "#550000"))), picked);
});

test("a pick for dark does not become a light theme", () => {
  const night = make("harbor", "#0b2028", { source: "custom" });
  const picked = pickTheme({ ...EACH_ITS_THEME, how: "phone" }, "dark", list(STUDIO, night)[0]!);
  assert.equal(renewPicks(picked, list(STUDIO, HARBOR)), picked);
});

test("errors and the labels of buttons can't be hidden in a page", () => {
  const read = (vars: Record<string, string>) => readTheme(make("harbor", "#eef4f6", OF_HARBOR, vars));
  for (const name of ["--color-status-error-text", "--color-status-warning-text", "--color-status-waiting-text"]) {
    assert.equal(read({ [name]: "#eef4f6" })?.web.cssVars[name], "#111111", name);
  }
  assert.equal(
    read({ "--color-surface-800": "#8899aa", "--color-status-error-text": "#8899aa" })?.web.cssVars[
      "--color-status-error-text"
    ],
    "#111111",
  );
  assert.equal(read({ "--color-brand-600": "#eef4f6" }), null);
  assert.equal(read({ "--color-status-error": "#aa0000", "--color-text-on-status-error": "#aa0000" }), null);
  // Left out, the page would take the other color from a theme that comes with aoe.
  assert.equal(read({ "--color-text-on-status-error": "#aa0000" }), null);
  assert.equal(read({ "--color-status-error": "#aa0000" })?.web.cssVars["--color-text-on-status-error"], "#eef4f6");
});

test("a color sent as a list is no color", () => {
  const terminal = { cssVars: { "--term-bg": "#282a36", "--term-fg": ["#282a36"] } };
  assert.equal(readTheme({ ...DRACULA, terminal }), null);
});

test("a theme is listed without its server only when every aoe has it in the same colors", () => {
  const titles = (...lists: ReturnType<typeof list>[]) =>
    mergeThemes(lists.flat()).map((choice) => themeTitle(choice, SERVERS, choice.own));
  const lifted = make("dracula", "#282a36", {}, { "--color-status-error-text": "#ffeeee" });
  assert.deepEqual(titles(list(STUDIO, HARBOR, DRACULA, LIGHT), list(MINI, lifted)), [
    "dracula",
    "light",
    "harbor, from Studio",
  ]);
  assert.deepEqual(titles(list(STUDIO, make("dracula", "#550000")), list(MINI, DRACULA)), [
    "dracula, from Studio",
    "dracula, from Mini",
  ]);
  assert.deepEqual(
    titles(list(STUDIO, make("nord", "#2e3440"))),
    ["nord, from Studio"],
    "it only says that aoe has it",
  );
});

test("a page under the app's theme does not say what its server looks like", () => {
  const said = (own: boolean) => readMessage(JSON.stringify({ key: "k", kind: "look", own, ...DEFAULT_LOOK }), "k");
  assert.equal(said(true)?.kind, "look");
  assert.equal(said(false), null);
});

test("light and dark follow the phone, each with a theme of its side", () => {
  const theming = chooseHow(EACH_ITS_THEME, "phone", list(STUDIO, DRACULA, LIGHT), DEFAULT_LOOK)!;
  assert.equal(themeFor(theming, MINI, true)?.name, "light");
  assert.equal(themeFor(theming, MINI, false)?.name, "dracula");
  assert.equal(themeFor({ ...theming, how: "each" }, MINI, true), null);
  assert.equal(chooseHow(EACH_ITS_THEME, "phone", list(STUDIO, DRACULA), DEFAULT_LOOK), null, "nothing for light");
  assert.match(themeName({ ...theming, light: null }, SERVERS), /^Each server's own when the phone is light/);
});

test("a server that is switched off shows its own theme, and one added later takes the app's", () => {
  const theming = switchTheme(one(STUDIO, DRACULA), MINI, false);
  assert.equal(themeFor(theming, MINI, false), null);
  assert.equal(themeFor(theming, STUDIO, false)?.name, "dracula");
  assert.equal(themeFor(theming, "https://new.example.ts.net", false)?.name, "dracula");
  assert.equal(themeName(theming, SERVERS), "dracula. Not on Mini");
  assert.deepEqual(readStoredTheming(JSON.stringify(theming)), theming);
  assert.deepEqual(chooseHow(theming, "phone", list(STUDIO, DRACULA, LIGHT), DEFAULT_LOOK)?.off, [MINI]);
  const each = chooseHow(theming, "each", [], DEFAULT_LOOK)!;
  assert.deepEqual(chooseHow(each, "one", [], DEFAULT_LOOK)?.off, [], "all on when it starts again");
  assert.deepEqual(switchTheme(theming, MINI, true).off, []);
});

test("a removed server leaves no switch behind, and the last one takes the theme", () => {
  const theming = switchTheme(one(STUDIO, DRACULA), MINI, false);
  assert.deepEqual(keepSwitches(theming, SERVERS).off, [MINI]);
  assert.deepEqual(keepSwitches(theming, SERVERS.slice(0, 1)).off, []);
  assert.deepEqual(keepSwitches(theming, SERVERS.slice(1)).off, [], "no switch, so it can't stay off");
});

test("removing a server says that its theme stays, when only it has that theme", () => {
  assert.equal(leavesTheme(one(STUDIO, HARBOR), STUDIO), true);
  assert.equal(leavesTheme(one(STUDIO, HARBOR), MINI), false);
  assert.equal(leavesTheme(one(STUDIO, DRACULA), STUDIO), false);
  assert.equal(leavesTheme({ ...one(STUDIO, HARBOR), how: "each" }, STUDIO), false);
});

/** A page of a server with its own theme and the built-in ones it knows, with the app's script in it. */
function page(theme: PageTheme | null, own: PageTheme, known: PageTheme[] = [], status = 200) {
  const asked: string[] = [];
  const removed: string[] = [];
  const store = new Map([["aoe-resolved-theme", JSON.stringify(own)]]);
  const events: Event[] = [];
  const listeners: ((event: Event) => void)[] = [];
  const context: vm.Context = vm.createContext({
    ...{ URL, Response, Event, location: new URL(MINI) },
    StorageEvent: class extends Event {},
    fetch: async (url: string, init: RequestInit = {}) => {
      asked.push(`${init.method ?? "GET"} ${url}`);
      const named = known.find(({ name }) => url.endsWith(`/${name}`));
      return Response.json(url.endsWith("/current") ? own : (named ?? null), { status });
    },
    document: {
      createElement: () => ({}),
      addEventListener: () => {},
      documentElement: { style: { removeProperty: (name: string) => removed.push(name) } },
    },
    addEventListener: (_: string, listener: (event: Event) => void) => listeners.push(listener),
    dispatchEvent: (event: Event) => {
      events.push(event);
      listeners.forEach((listener) => listener(event));
    },
    localStorage: {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, value: string) => store.set(key, value),
      removeItem: (key: string) => store.delete(key),
    },
    MutationObserver: class {
      observe() {}
    },
    ReactNativeWebView: { postMessage: () => {} },
  });
  context.window = context;
  vm.runInContext(bridgeScript("k", "mini", theme), context);
  const copy = (): PageTheme => JSON.parse(store.get("aoe-resolved-theme") ?? "null");
  const current = async (): Promise<PageTheme> => (await context.fetch("/api/theme/current")).json();
  return { asked, copy, current, context, events, removed, store };
}
const ZINC = make("zinc", "#1f1f1f");

test("the page gets the app's colors under its own theme's name, and its server keeps its own", async () => {
  const { asked, copy, current, context, events, store } = page(HARBOR, ZINC);
  for (const theme of [copy(), await current()]) {
    assert.equal(theme.name, "zinc", "the dashboard's settings save this name");
    assert.deepEqual(theme.web, HARBOR.web);
    assert.equal(theme.appearance, "light");
  }
  assert.ok(![...store.values()].join().includes("harbor"), "a name can tell of another server");
  await context.fetch("/api/theme", { method: "PATCH" });
  assert.deepEqual(asked, ["GET /api/theme/current", "PATCH /api/theme"]);
  vm.runInContext(setThemeScript(null), context);
  assert.deepEqual(copy(), ZINC);
  assert.deepEqual(
    events.map(({ type }) => type),
    ["storage", "aoe:theme-picker-changed"],
  );
  assert.deepEqual((await current()).web, ZINC.web, "its server answers again");
});

test("a page takes only colors its server has, and the ones the theme lacks from its server", async () => {
  const more = { "--color-new": "#abcdef" };
  const own = make("zinc", "#1f1f1f", {}, more);
  const theme = make("harbor", "#eef4f6", OF_HARBOR, { "--color-white": "#000000" });
  const { asked, current, removed } = page(theme, own, [make("light", "#ffffff", { appearance: "light" }, more)]);
  const { web } = await current();
  assert.equal(web.cssVars["--color-new"], "#abcdef");
  assert.equal(web.cssVars["--color-surface-900"], "#eef4f6");
  assert.equal(web.cssVars["--color-white"], undefined);
  assert.deepEqual(removed, ["--color-white"]);
  assert.deepEqual(asked, ["GET /api/theme/current", "GET /api/themes/light"]);
});

test("a page that is signed out asks once, as it does without the app", async () => {
  const { asked, context } = page(HARBOR, make("zinc", "#1f1f1f", {}, { "--color-new": "#abcdef" }), [], 401);
  assert.equal((await context.fetch("/api/theme/current")).status, 401);
  assert.equal(asked.length, 1);
});

test("an older page that paints a pick by its name keeps the app's theme", () => {
  const { context, events } = page(DRACULA, ZINC);
  const pick = Object.assign(new Event("aoe:theme-picker-changed", { cancelable: true }), {
    detail: { name: "light" },
  });
  let stopped = false;
  pick.stopImmediatePropagation = () => void (stopped = true);
  context.dispatchEvent(pick);
  assert.ok(stopped);
  assert.equal(events.length, 2, "it asks again instead");
});
