// Settings › Sessions › Idle & sleep holds Keep Sessions running (the systemd section), which applies only where
// the Daemon runs on Linux. The page, its fields and their search hits show only when /api/about reports Linux.

import { readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { test, expect, observeFor, pressShortcut } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { DESKTOP, iPhone13 } from "./helpers/viewports";
import type { Page } from "@playwright/test";

const SCHEMA = [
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

async function openSettings(page: Page, platform: string) {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, {
    schema: SCHEMA,
    settings: () => ({ systemd: {}, tmux: {} }),
    about: () => ({ platform }),
  });
  await page.goto("/settings/tmux");
  await expect(page.getByText("Mouse support")).toBeVisible();
}

const idleAndSleep = (page: Page) => page.getByRole("button", { name: "Idle & sleep", exact: true });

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

test("a Linux Daemon gets Idle & sleep, untagged, and search and the palette find it and its fields", async ({
  page,
}) => {
  await openSettings(page, "linux");

  await idleAndSleep(page).click();
  await expect(page.getByRole("heading", { name: "Idle & sleep", level: 2 })).toBeVisible();
  await expect(page.getByText("Keep Sessions running")).toBeVisible();
  await expect(page.getByText("Run Sessions in systemd scopes")).toBeVisible();
  await expect(page.getByText("Linux only")).toHaveCount(0);

  await page.getByPlaceholder("Search settings...").fill("systemd");
  await expect(page.getByTestId("settings-search-hit-page-idle-and-sleep")).toBeVisible();
  await expect(page.getByTestId("settings-search-hit-systemd-enabled")).toBeVisible();

  const palette = await paletteFind(page, "systemd");
  await expect(palette.getByText("Run Sessions in systemd scopes")).toBeVisible();
});

test("with /api/about slow, a Linux Daemon's Idle & sleep link opens straight onto the page", async ({ page }) => {
  // Every page heading shown, in order, so a fallback page drawn before the answer would show up here.
  await page.addInitScript(() => {
    const seen: string[] = [];
    (window as typeof window & { __headings: string[] }).__headings = seen;
    new MutationObserver(() => {
      const h = document.querySelector("h2")?.textContent ?? "";
      if (h && seen.at(-1) !== h) seen.push(h);
    }).observe(document, { subtree: true, childList: true, characterData: true });
  });
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: () => ({ systemd: {}, tmux: {} }) });
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route("**/api/about", async (r) => {
    await held;
    await r.fulfill({ json: { read_only: false, profile: "main", platform: "linux" } });
  });

  const asked = page.waitForRequest((r) => new URL(r.url()).pathname === "/api/about");
  await page.goto("/settings/idle-and-sleep");
  await asked;
  // With the Settings code loaded, no page may appear while the answer is held. The window outlasts React's Suspense
  // reveal throttle (up to 300 ms), so a shell that rendered before the answer shows its fallback page inside it.
  const chunk = settingsChunk();
  expect(chunk, "built Settings chunk").toBeTruthy();
  await page.evaluate((src) => import(src), `/assets/${chunk}`);
  await observeFor(page, 500, async () => expect(await page.locator("h2").count()).toBe(0));
  release();

  await expect(page.getByText("Run Sessions in systemd scopes")).toBeVisible();
  expect(await page.evaluate(() => (window as typeof window & { __headings: string[] }).__headings)).toEqual([
    "Idle & sleep",
  ]);
});

test("a macOS Daemon gets no Idle & sleep page, no search hits or palette entries for it, and its URL opens another page", async ({
  page,
}) => {
  await openSettings(page, "macos");

  await expect(idleAndSleep(page)).toHaveCount(0);
  // Search answers for a field that applies before the absent hits are checked.
  await page.getByPlaceholder("Search settings...").fill("mouse");
  await expect(page.getByTestId("settings-search-hit-tmux-mouse")).toBeVisible();
  await page.getByPlaceholder("Search settings...").fill("systemd");
  await expect(page.getByTestId("settings-search-hit-page-idle-and-sleep")).toHaveCount(0);
  await expect(page.getByTestId("settings-search-hit-systemd-enabled")).toHaveCount(0);

  // The palette answers for a field that applies before the absent systemd entry is checked.
  const palette = await paletteFind(page, "mouse");
  await expect(palette.getByText("Mouse support")).toBeVisible();
  await palette.getByPlaceholder("Search actions, sessions, settings…").fill("systemd");
  await expect(palette.getByText("Run Sessions in systemd scopes")).toHaveCount(0);
  await page.keyboard.press("Escape");

  await page.goto("/settings/idle-and-sleep");
  await expect(page.getByRole("heading", { level: 2 })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Idle & sleep", level: 2 })).toHaveCount(0);
  await expect(page.getByText("Keep Sessions running")).toHaveCount(0);
});

const sectionList = (page: Page) => page.getByTestId("settings-section-list");

// Desktop falls back to Theme with Font in use; a phone falls back to its section list with a row focused.
for (const { width, device, inUse, fallback, idleEntry } of [
  {
    width: "desktop",
    device: DESKTOP,
    inUse: (page: Page) => page.locator("#font-family"),
    fallback: (page: Page) => page.getByRole("heading", { name: "Theme", level: 2 }),
    idleEntry: idleAndSleep,
  },
  {
    width: "phone",
    device: iPhone13,
    inUse: (page: Page) => sectionList(page).getByRole("button", { name: /^Theme/ }),
    fallback: sectionList,
    idleEntry: (page: Page) => sectionList(page).getByRole("button", { name: /^Idle & sleep/ }),
  },
]) {
  test.describe(`at ${width} width`, () => {
    test.use(device);

    test("with Idle & sleep remembered and /api/about failing, a Retry that brings the page keeps the one in use and its focus", async ({
      page,
    }) => {
      await page.addInitScript(() => localStorage.setItem("aoe-settings-last-tab", "idle-and-sleep"));
      await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
      await mockSettingsApis(page, { schema: SCHEMA, settings: () => ({ systemd: {}, tmux: {} }) });
      let up = false;
      await page.route("**/api/about", (r) =>
        up
          ? r.fulfill({ json: { read_only: false, profile: "main", platform: "linux" } })
          : r.fulfill({ status: 500, body: "down" }),
      );

      await page.goto("/settings/idle-and-sleep");
      const retry = page.getByRole("button", { name: "Retry" });
      await expect(retry).toBeVisible();
      await expect(fallback(page)).toBeVisible();
      await inUse(page).focus();
      await expect(inUse(page)).toBeFocused();

      up = true;
      // A real click would focus Retry, and its banner leaves once /api/about answers.
      await retry.dispatchEvent("click");

      await expect(idleEntry(page)).toBeVisible();
      await expect(fallback(page)).toBeVisible();
      await expect(page.getByText("Keep Sessions running")).toHaveCount(0);
      await expect(inUse(page)).toBeFocused();
    });
  });
}
