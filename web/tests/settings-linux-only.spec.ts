// Settings › Sessions › Idle & sleep shows its idle and sleep rows everywhere, and Keep Sessions running (the systemd
// section) only where the Daemon runs on Linux: that section, its fields, their search hits and palette entries need
// /api/about to report Linux, and never show first and vanish while it answers.

import { readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { test, expect, observeFor, pressShortcut } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { DESKTOP, iPhone13 } from "./helpers/viewports";
import type { Page } from "@playwright/test";

const SCHEMA = [
  {
    section: "session",
    field: "prevent_sleep_when_active",
    label: "Keep the computer awake",
    widget: { kind: "toggle" },
    web_tab: "idle-and-sleep",
  },
  {
    section: "acp",
    field: "auto_stop_idle_secs",
    label: "Stop Idle Structured view Sessions after",
    widget: { kind: "number", min: 0 },
    web_tab: "idle-and-sleep",
  },
  { section: "systemd", field: "enabled", label: "Run Sessions in systemd scopes", widget: { kind: "toggle" } },
  { section: "tmux", field: "mouse", label: "Mouse support", widget: { kind: "toggle" } },
].map((d) => ({
  category: d.section,
  description: "",
  advanced: false,
  profile_overridable: false,
  validation: { rule: "none" },
  web_write: { policy: "allow" },
  ...d,
}));
const SETTINGS = () => ({ session: {}, acp: { auto_stop_idle_secs: 3600 }, systemd: {}, tmux: {} });

async function openSettings(page: Page, about: Record<string, unknown>) {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: SETTINGS, about: () => about });
  await page.goto("/settings/tmux");
  await expect(page.getByText("Mouse support")).toBeVisible();
}

const idleAndSleep = (page: Page) => page.getByRole("button", { name: "Idle & sleep", exact: true });
const keepRunning = (page: Page) => page.getByTestId("settings-keep-sessions-running");
const search = (page: Page, query: string) => page.getByPlaceholder("Search settings...").fill(query);

// The command palette's setting entries, found through App's own wiring of the Daemon's platform.
async function paletteFind(page: Page, query: string) {
  await pressShortcut(page, "ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await palette.getByPlaceholder("Search actions, sessions, settings…").fill(query);
  return palette;
}

// Settings is code-split; the slow-about row loads its chunk while /api/about is held.
const settingsChunk = () =>
  readdirSync(fileURLToPath(new URL("../dist/assets", import.meta.url))).find((f) =>
    /^SettingsView-[\w-]+\.js$/.test(f),
  );

test("a Linux Daemon gets Idle & sleep with Keep Sessions running, untagged, and search and the palette find its fields", async ({
  page,
}) => {
  await openSettings(page, { platform: "linux" });

  await idleAndSleep(page).click();
  await expect(page.getByText("Keep the computer awake")).toBeVisible();
  await expect(keepRunning(page).getByText("Run Sessions in systemd scopes")).toBeVisible();
  await expect(page.getByText("Linux only")).toHaveCount(0);

  await search(page, "systemd");
  await expect(page.getByTestId("settings-search-hit-systemd-enabled")).toBeVisible();

  const palette = await paletteFind(page, "systemd");
  await expect(palette.getByText("Run Sessions in systemd scopes")).toBeVisible();
});

for (const [name, about] of [
  ["macOS", { platform: "macos" }],
  ["an unknown platform", {}],
] as const) {
  test(`a Daemon on ${name} gets Idle & sleep, also by its URL, without Keep Sessions running, its search hits or palette entries`, async ({
    page,
  }) => {
    await openSettings(page, about);

    await idleAndSleep(page).click();
    await expect(page.getByText("Stop Idle Structured view Sessions after")).toBeVisible();
    await expect(page.getByText("Keep the computer awake")).toBeVisible();
    await expect(keepRunning(page)).toHaveCount(0);
    await expect(page.getByText("Run Sessions in systemd scopes")).toHaveCount(0);

    // Search answers for a field that applies before the absent hit is checked.
    await search(page, "awake");
    await expect(page.getByTestId("settings-search-hit-session-prevent_sleep_when_active")).toBeVisible();
    await search(page, "systemd");
    await expect(page.getByTestId("settings-search-hit-systemd-enabled")).toHaveCount(0);

    // The palette answers for a field that applies before the absent systemd entry is checked.
    const palette = await paletteFind(page, "mouse");
    await expect(palette.getByText("Mouse support")).toBeVisible();
    await palette.getByPlaceholder("Search actions, sessions, settings…").fill("systemd");
    await expect(palette.getByText("Run Sessions in systemd scopes")).toHaveCount(0);
    await page.keyboard.press("Escape");

    await page.goto("/settings/idle-and-sleep");
    await expect(page.getByRole("heading", { name: "Idle & sleep", level: 2 })).toBeVisible();
    await expect(page.getByText("Keep the computer awake")).toBeVisible();
    await expect(keepRunning(page)).toHaveCount(0);
  });
}

// Records every page heading shown, in order, and whether Keep Sessions running is ever in the page, so a fallback
// page or a section drawn before /api/about answers would show here.
async function watchPage(page: Page) {
  await page.addInitScript(() => {
    const w = window as typeof window & { __headings: string[]; __keepRunningSeen: boolean };
    w.__headings = [];
    w.__keepRunningSeen = false;
    new MutationObserver(() => {
      const h = document.querySelector("h2")?.textContent ?? "";
      if (h && w.__headings.at(-1) !== h) w.__headings.push(h);
      if (document.querySelector('[data-testid="settings-keep-sessions-running"]')) w.__keepRunningSeen = true;
    }).observe(document, { subtree: true, childList: true, characterData: true });
  });
  return () =>
    page.evaluate(() => {
      const w = window as typeof window & { __headings: string[]; __keepRunningSeen: boolean };
      return { headings: w.__headings, keepRunningSeen: w.__keepRunningSeen };
    });
}

// Opens Idle & sleep with /api/about held. With the Settings code loaded, no page may appear while the answer is held.
// The window outlasts React's Suspense reveal throttle (up to 300 ms), so a shell that rendered before the answer
// shows its fallback page inside it.
async function openWithSlowAbout(page: Page, platform: string) {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: SETTINGS });
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route("**/api/about", async (r) => {
    await held;
    await r.fulfill({ json: { read_only: false, profile: "main", platform } });
  });
  const asked = page.waitForRequest((r) => new URL(r.url()).pathname === "/api/about");
  await page.goto("/settings/idle-and-sleep");
  await asked;
  const chunk = settingsChunk();
  expect(chunk, "built Settings chunk").toBeTruthy();
  await page.evaluate((src) => import(src), `/assets/${chunk}`);
  await observeFor(page, 500, async () => expect(await page.locator("h2").count()).toBe(0));
  const answered = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/about");
  release();
  await answered;
}

test("with /api/about slow, a Linux Daemon's Idle & sleep link opens straight onto the page and adds Keep Sessions running", async ({
  page,
}) => {
  const seen = await watchPage(page);
  await openWithSlowAbout(page, "linux");
  await expect(keepRunning(page).getByText("Run Sessions in systemd scopes")).toBeVisible();
  expect(await seen()).toEqual({ headings: ["Idle & sleep"], keepRunningSeen: true });
});

test("with /api/about slow, a macOS Daemon's Idle & sleep never shows Keep Sessions running", async ({ page }) => {
  const seen = await watchPage(page);
  await openWithSlowAbout(page, "macos");
  await expect(page.getByText("Keep the computer awake")).toBeVisible();
  // The page is drawn; the section must stay out for a window that outlasts the Suspense reveal throttle.
  await observeFor(page, 500, async () => expect(await keepRunning(page).count()).toBe(0));
  expect(await seen()).toEqual({ headings: ["Idle & sleep"], keepRunningSeen: false });
});

const idleRow = (page: Page) => page.getByRole("spinbutton", { name: "Stop Idle Structured view Sessions after" });

for (const { width, device } of [
  { width: "desktop", device: DESKTOP },
  { width: "phone", device: iPhone13 },
]) {
  test.describe(`at ${width} width`, () => {
    test.use(device);

    test("with /api/about failing, Idle & sleep opens with its idle rows, and a Retry that reports Linux adds Keep Sessions running and keeps the row in use focused", async ({
      page,
    }) => {
      await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
      await mockSettingsApis(page, { schema: SCHEMA, settings: SETTINGS });
      let up = false;
      await page.route("**/api/about", (r) =>
        up
          ? r.fulfill({ json: { read_only: false, profile: "main", platform: "linux" } })
          : r.fulfill({ status: 500, body: "down" }),
      );

      await page.goto("/settings/idle-and-sleep");
      const retry = page.getByRole("button", { name: "Retry" });
      await expect(retry).toBeVisible();
      await expect(page.getByRole("heading", { name: "Idle & sleep", exact: true }).first()).toBeVisible();
      await expect(idleRow(page)).toHaveCount(1);
      await expect(keepRunning(page)).toHaveCount(0);
      await idleRow(page).focus();
      await expect(idleRow(page)).toBeFocused();

      up = true;
      // A real click would focus Retry, and its banner leaves once /api/about answers.
      await retry.dispatchEvent("click");

      await expect(keepRunning(page)).toHaveCount(1);
      await expect(idleRow(page)).toHaveCount(1);
      await expect(idleRow(page)).toBeFocused();
    });
  });
}
