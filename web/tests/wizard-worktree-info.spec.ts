// The Worktree row's "What's a worktree?" popover (#5910) from the keyboard.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { showMoreOptions, startWizard, wizard } from "./helpers/wizard";

const icon = (page: Page) => wizard(page).getByRole("button", { name: "What's a worktree?" });
const popover = (page: Page) => page.getByRole("dialog", { name: "What's a worktree?" });
const link = (page: Page) => popover(page).getByRole("link", { name: "Worktree settings ›" });
/** The Worktree row sits under More options. */
async function startOnWorktree(page: Page) {
  await startWizard(page, { settings: { worktree: { enabled: true } } });
  await showMoreOptions(page);
}

test.describe("desktop", () => {
  test.use({ viewport: { width: 1280, height: 800 }, hasTouch: false });

  test("opens from the keyboard, Tab reaches the link, Escape returns to the icon", async ({ page }) => {
    await startOnWorktree(page);
    for (const key of ["Enter", "Space"]) {
      await icon(page).focus();
      await page.keyboard.press(key);
      await expect(popover(page)).toBeVisible();
      await expect(popover(page)).toBeFocused();
      await page.keyboard.press("Tab");
      await expect(link(page)).toBeFocused();
      await page.keyboard.press("Escape");
      await expect(popover(page)).toHaveCount(0);
      await expect(icon(page)).toBeFocused();
      await expect(page.getByTestId("session-wizard")).toBeVisible();
    }
  });
});
