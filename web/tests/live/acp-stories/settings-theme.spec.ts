// Theme picker and per-profile settings against a real server.

import type { Locator, Page } from "@playwright/test";
import { test, expect } from "../../helpers/liveTest";
import { openSettingsTab, settingsSelectByLabel, waitForSettingsLoaded } from "../../helpers/acp";
import { MALFORMED_CUSTOM_THEME_TOML, VALID_CUSTOM_THEME_TOML, seedCustomTheme } from "../../helpers/theme";

const datasetTheme = (page: Page) => page.evaluate(() => document.documentElement.dataset.theme);
const surface900 = (page: Page) =>
  page.evaluate(() => document.documentElement.style.getPropertyValue("--color-surface-900").trim());

async function openThemeGrid(page: Page, baseUrl: string): Promise<Locator> {
  await page.goto(`${baseUrl}/settings`);
  await openSettingsTab(page, "Theme");
  const grid = themeGrid(page);
  await expect(grid).toBeVisible({ timeout: 10_000 });
  return grid;
}

const themeGrid = (page: Page) => page.getByRole("radiogroup", { name: "Theme" });
const themeRadio = (grid: Locator, name: string) => grid.getByRole("radio", { name, exact: true });

/** A theme other than the checked one, once the grid offers more than one. */
async function radioOtherThanChecked(grid: Locator): Promise<Locator> {
  await expect.poll(() => grid.getByRole("radio").count(), { timeout: 10_000 }).toBeGreaterThan(1);
  return grid.locator('[role="radio"][aria-checked="false"]').first();
}

test("a custom theme TOML appears and applies on pick; a malformed one does not break the grid", async ({
  page,
  spawnServe,
}) => {
  const name = "aoe-story-custom";
  const serve = await spawnServe({
    seedFn: ({ home, xdg }) => {
      seedCustomTheme(home, xdg, name, VALID_CUSTOM_THEME_TOML);
      seedCustomTheme(home, xdg, "aoe-story-malformed", MALFORMED_CUSTOM_THEME_TOML);
    },
  });
  const grid = await openThemeGrid(page, serve.baseUrl);
  // Builtins populate first, so wait for the custom entry itself.
  await expect(themeRadio(grid, name)).toBeVisible({ timeout: 10_000 });
  await expect(themeRadio(grid, "dracula")).toBeVisible();

  await themeRadio(grid, name).click();
  await expect(themeRadio(grid, name)).toHaveAttribute("aria-checked", "true");
  await expect.poll(() => datasetTheme(page), { timeout: 10_000 }).toBe(name);
  // The TOML's background projects onto --color-surface-900.
  expect((await surface900(page)).toLowerCase()).toBe("#11131c");

  await themeRadio(grid, "dracula").click();
  await expect(themeRadio(grid, "dracula")).toHaveAttribute("aria-checked", "true");
  await expect.poll(() => datasetTheme(page), { timeout: 10_000 }).toBe("dracula");
});

test("PATCH 500 does not silently change dataset.theme or dispatch picker event", async ({ page, serve }) => {
  await page.addInitScript(() => {
    const w = window as unknown as { __pickerFired?: number };
    w.__pickerFired = 0;
    window.addEventListener("aoe:theme-picker-changed", () => {
      w.__pickerFired = (w.__pickerFired ?? 0) + 1;
    });
  });
  // The picker writes the global /api/theme endpoint; only that write fails.
  let failedWrites = 0;
  await page.route(/.*\/api\/theme$/, (route) => {
    if (route.request().method() !== "PATCH") return route.continue();
    failedWrites++;
    return route.fulfill({ status: 500, body: "boom" });
  });

  await page.goto(`${serve.baseUrl}/settings/theme`);
  await expect(page.getByRole("heading", { name: "Theme" })).toBeVisible({ timeout: 10_000 });
  const other = await radioOtherThanChecked(themeGrid(page));

  // Let the mount-time apply settle before taking the baseline.
  await expect.poll(async () => (await datasetTheme(page)) ?? "", { timeout: 5_000 }).not.toBe("");
  await page.evaluate(() => {
    (window as unknown as { __pickerFired?: number }).__pickerFired = 0;
  });
  const datasetBefore = await datasetTheme(page);
  const surfaceBefore = await surface900(page);

  await other.click();
  // A 5xx leaves the write uncertain; the store resends it, then swaps the transient copy for the
  // unresolved one. Wait for the last attempt and that commit, not the transient text.
  await expect.poll(() => failedWrites, { timeout: 10_000 }).toBe(3);
  await expect(page.getByText(/Could not confirm theme\.name/)).toBeVisible();
  expect(await page.evaluate(() => (window as unknown as { __pickerFired?: number }).__pickerFired ?? 0)).toBe(0);
  expect(await datasetTheme(page)).toBe(datasetBefore);
  expect(await surface900(page)).toBe(surfaceBefore);
});

test("PATCH 400 reports a rejection without changing dataset.theme or dispatching the picker event", async ({
  page,
  serve,
}) => {
  await page.addInitScript(() => {
    const w = window as unknown as { __pickerFired?: number };
    w.__pickerFired = 0;
    window.addEventListener("aoe:theme-picker-changed", () => {
      w.__pickerFired = (w.__pickerFired ?? 0) + 1;
    });
  });
  // The picker writes the global /api/theme endpoint; only that write fails.
  await page.route(/.*\/api\/theme$/, (route) =>
    route.request().method() === "PATCH" ? route.fulfill({ status: 400, body: "nope" }) : route.continue(),
  );

  await page.goto(`${serve.baseUrl}/settings/theme`);
  await expect(page.getByRole("heading", { name: "Theme" })).toBeVisible({ timeout: 10_000 });
  const other = await radioOtherThanChecked(themeGrid(page));

  // Let the mount-time apply settle before taking the baseline.
  await expect.poll(async () => (await datasetTheme(page)) ?? "", { timeout: 5_000 }).not.toBe("");
  await page.evaluate(() => {
    (window as unknown as { __pickerFired?: number }).__pickerFired = 0;
  });
  const datasetBefore = await datasetTheme(page);
  const surfaceBefore = await surface900(page);

  await other.click();
  await expect(page.getByText("Failed to save, please try again")).toBeVisible();
  expect(await page.evaluate(() => (window as unknown as { __pickerFired?: number }).__pickerFired ?? 0)).toBe(0);
  expect(await datasetTheme(page)).toBe(datasetBefore);
  expect(await surface900(page)).toBe(surfaceBefore);
});

test("per-profile settings stay isolated across profile switches", async ({ page, serve }) => {
  await page.goto(`${serve.baseUrl}/settings`);
  // Theme applies to every Profile and has no Profile picker; Tmux is per Profile.
  await openSettingsTab(page, "Tmux");
  await waitForSettingsLoaded(page);
  const profileSelect = settingsSelectByLabel(page, "Profile");
  const profileA = await profileSelect.inputValue();

  const statusBar = settingsSelectByLabel(page, "Status bar");
  await expect(statusBar).toBeVisible({ timeout: 10_000 });
  await statusBar.selectOption("disabled");
  await expect(statusBar).toHaveValue("disabled");

  await page.getByRole("button", { name: "+ New" }).click();
  await page.getByPlaceholder("Profile name").fill("isolation-b");
  await page.getByRole("button", { name: "Create", exact: true }).click();
  await expect(profileSelect.locator("option", { hasText: "isolation-b" })).toHaveCount(1, { timeout: 5_000 });

  // Await each profile's settings refetch, or the assertion can read the previous profile's value.
  const switchTo = async (profile: string, expected: string) => {
    const loaded = page.waitForResponse(
      (r) => r.url().includes(`/api/settings?profile=${profile}`) && r.request().method() === "GET",
    );
    await profileSelect.selectOption(profile);
    await loaded;
    await openSettingsTab(page, "Tmux");
    await expect(settingsSelectByLabel(page, "Status bar")).toHaveValue(expected, { timeout: 10_000 });
  };
  await switchTo("isolation-b", "auto");
  await switchTo(profileA, "disabled");
});
