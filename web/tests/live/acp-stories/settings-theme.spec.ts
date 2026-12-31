// Custom themes in the theme picker against a real server.

import type { Locator, Page } from "@playwright/test";
import { test, expect } from "../../helpers/liveTest";
import { openSettingsTab } from "../../helpers/acp";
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
