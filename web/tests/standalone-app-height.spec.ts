// An installed iOS app's viewport units can miss its window: with an opaque status bar `100lvh` is the whole screen,
// taller than the window below the bar, and with a translucent one `100dvh` came up short. Chromium's units always
// equal the window, so these tests rewrite the app's own `100lvh`/`100dvh` values to what iOS reports and check the
// layout still fills the window exactly, with the phone key row on screen.

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis } from "./helpers/terminal-mocks";

const { defaultBrowserType: _browser, ...iphone } = devices["iPhone 13"];
test.use({ ...iphone, viewport: { width: 390, height: 844 } });

/** A status bar's height on current iPhones, and the top inset #4196 measured `100dvh` short by. */
const STATUS_BAR = 54;

/** Rewrites every `100lvh` / `100dvh` in the app's stylesheets by `px`, as an installed iOS app reports them. */
async function skewViewportUnit(page: Page, unit: "lvh" | "dvh", px: number) {
  await page.evaluate(
    ({ unit, px }) => {
      const token = `100${unit}`;
      const visit = (rules: CSSRuleList) => {
        for (const rule of Array.from(rules)) {
          if (rule instanceof CSSStyleRule) {
            for (const name of Array.from(rule.style)) {
              const value = rule.style.getPropertyValue(name);
              if (value.includes(token))
                rule.style.setProperty(name, value.replaceAll(token, `calc(${token} + ${px}px)`));
            }
          }
          if ("cssRules" in rule) visit((rule as CSSGroupingRule).cssRules);
        }
      };
      for (const sheet of Array.from(document.styleSheets)) visit(sheet.cssRules);
    },
    { unit, px },
  );
}

/** Reports an installed iOS app, as Safari does from the Home Screen, so the app marks itself as it would there. */
async function markStandalone(page: Page) {
  await page.addInitScript(() => Object.defineProperty(Navigator.prototype, "standalone", { get: () => true }));
}

async function openTerminal(page: Page) {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/settings", (r) => r.fulfill({ json: { web: { mobile_key_bar: "always" } } }));
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  await expect(page.locator("[data-terminal-toolbar]")).toBeVisible();
}

async function layout(page: Page) {
  return page.evaluate(() => {
    const bottom = (sel: string) => document.querySelector(sel)?.getBoundingClientRect().bottom ?? NaN;
    const top = (sel: string) => document.querySelector(sel)?.getBoundingClientRect().top ?? NaN;
    return {
      visibleBottom: Math.min(window.innerHeight, window.visualViewport?.height ?? window.innerHeight),
      innerHeight: window.innerHeight,
      shellBottom: bottom('div[class~="h-(--app-height)"]'),
      barBottom: bottom("[data-terminal-typing-bar]"),
      rowTop: top("[data-terminal-toolbar]"),
      rowBottom: bottom("[data-terminal-toolbar]"),
    };
  });
}

/** One frame after a style change, so layout reads the new values. */
const nextFrame = (page: Page) => page.evaluate(() => new Promise((r) => requestAnimationFrame(() => r(null))));

async function expectRowOnScreen(page: Page) {
  const l = await layout(page);
  expect(l.rowBottom, "key row bottom within the visible window").toBeLessThanOrEqual(l.visibleBottom + 0.5);
  expect(l.barBottom, "typing bar sits above the key row").toBeLessThanOrEqual(l.rowTop + 0.5);
  return l;
}

test("installed app, no keyboard: a 100lvh taller than the window leaves the key row on screen", async ({ page }) => {
  await markStandalone(page);
  await openTerminal(page);
  await skewViewportUnit(page, "lvh", STATUS_BAR);
  await nextFrame(page);
  const l = await expectRowOnScreen(page);
  expect(l.shellBottom, "app fills the window, no more").toBeCloseTo(l.innerHeight, 0);
});

test("installed app, no keyboard: a 100dvh shorter than the window leaves no band under the key row", async ({
  page,
}) => {
  await markStandalone(page);
  await openTerminal(page);
  await skewViewportUnit(page, "dvh", -STATUS_BAR);
  await nextFrame(page);
  const l = await expectRowOnScreen(page);
  expect(l.shellBottom, "app reaches the window's bottom").toBeCloseTo(l.innerHeight, 0);
  expect(l.rowBottom, "key row reaches the window's bottom").toBeCloseTo(l.innerHeight, 0);
});

/** Opens the terminal's keyboard input, as a tap on Type in terminal does. */
async function focusTerminalInput(page: Page) {
  await page.locator("[data-terminal-typing-bar]").getByRole("button").first().tap();
  await expect(page.locator('textarea[aria-label="Live terminal input"]')).toBeFocused();
}

test("installed app, keyboard dropped with the input still focused: no band under the key row", async ({ page }) => {
  // iOS can drop the keyboard and keep the input focused, as after an app switch.
  await markStandalone(page);
  await openTerminal(page);
  await skewViewportUnit(page, "dvh", -STATUS_BAR);
  await focusTerminalInput(page);
  await nextFrame(page);
  const l = await expectRowOnScreen(page);
  expect(l.shellBottom, "app reaches the window's bottom").toBeCloseTo(l.innerHeight, 0);
  expect(l.rowBottom, "key row reaches the window's bottom").toBeCloseTo(l.innerHeight, 0);
});

test("installed app, window left short after the keyboard: the key row stays in the window iOS draws", async ({
  page,
}) => {
  // iOS can leave an installed app's window short by the status bar once the keyboard closes, until a relaunch, and
  // draws nothing below it. Its `screen` stays the phone's, where Chromium's follows the viewport.
  await page.addInitScript(() => {
    Object.defineProperty(Screen.prototype, "width", { get: () => 390 });
    Object.defineProperty(Screen.prototype, "height", { get: () => 844 });
  });
  await markStandalone(page);
  await openTerminal(page);
  await focusTerminalInput(page);
  const short = 844 - STATUS_BAR;
  await page.setViewportSize({ width: 390, height: short });
  // The app collapses `<html>` for two frames to make WebKit measure the window again; the layout must not move.
  await page.evaluate(() => {
    const samples: { collapsed: boolean; shell: number; row: number }[] = [];
    (window as unknown as { collapseSamples: typeof samples }).collapseSamples = samples;
    const bottom = (sel: string) => document.querySelector(sel)?.getBoundingClientRect().bottom ?? NaN;
    new MutationObserver(() =>
      samples.push({
        collapsed: document.documentElement.style.height === "0px",
        shell: bottom('div[class~="h-(--app-height)"]'),
        row: bottom("[data-terminal-toolbar]"),
      }),
    ).observe(document.documentElement, { attributeFilter: ["style"] });
  });
  await page.locator('textarea[aria-label="Live terminal input"]').blur();
  const samples = () =>
    page.evaluate(
      () =>
        (window as unknown as { collapseSamples: { collapsed: boolean; shell: number; row: number }[] })
          .collapseSamples,
    );
  await expect.poll(async () => (await samples()).map((s) => s.collapsed)).toEqual([true, false]);
  for (const s of await samples()) {
    expect(s.shell, "app ends at the short window's bottom").toBeCloseTo(short, 0);
    expect(s.row, "key row ends at the short window's bottom").toBeCloseTo(short, 0);
  }

  // The next keyboard lifts the row onto the keyboard within the short window.
  await focusTerminalInput(page);
  const keyboard = 336;
  await page.evaluate(
    ({ keyboard, short }) => {
      const vv = window.visualViewport!;
      Object.defineProperty(vv, "height", { get: () => short - keyboard, configurable: true });
      Object.defineProperty(vv, "offsetTop", { get: () => 0, configurable: true });
      vv.dispatchEvent(new Event("resize"));
    },
    { keyboard, short },
  );
  await expect.poll(async () => (await layout(page)).rowBottom).toBeCloseTo(short - keyboard, 0);
});

test("installed app, keyboard up: the key row sits on the keyboard", async ({ page }) => {
  await markStandalone(page);
  await openTerminal(page);
  await skewViewportUnit(page, "lvh", STATUS_BAR);
  await skewViewportUnit(page, "dvh", -STATUS_BAR);
  await focusTerminalInput(page);
  const keyboard = 336;
  await page.evaluate((keyboard) => {
    const vv = window.visualViewport!;
    const height = window.innerHeight - keyboard;
    Object.defineProperty(vv, "height", { get: () => height, configurable: true });
    Object.defineProperty(vv, "offsetTop", { get: () => 0, configurable: true });
    vv.dispatchEvent(new Event("resize"));
  }, keyboard);
  await expect.poll(async () => (await layout(page)).rowBottom).toBeCloseTo(844 - keyboard, 0);
  await expectRowOnScreen(page);
});

test("Safari tab: the viewport units are left alone and the key row is on screen", async ({ page }) => {
  await openTerminal(page);
  await skewViewportUnit(page, "lvh", STATUS_BAR);
  await nextFrame(page);
  await expect(page.locator("html")).not.toHaveAttribute("data-ios-standalone", "");
  const l = await expectRowOnScreen(page);
  expect(l.shellBottom).toBeCloseTo(l.innerHeight, 0);
});
