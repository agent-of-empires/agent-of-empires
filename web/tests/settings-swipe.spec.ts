// On a phone a right swipe in Settings does what the header's back button does. Touches go through the browser's own
// input, so the element under the finger, its scrolling and the touch events are real.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { iPhone13 } from "./helpers/viewports";
import type { Locator, Page } from "@playwright/test";

test.use(iPhone13);

const title = (page: Page, name: string) => page.getByTestId("settings-header").getByRole("heading", { name });

async function swipeRight(page: Page, on: Locator) {
  const box = (await on.boundingBox())!;
  const y = box.y + Math.min(box.height / 2, 200);
  const cdp = await page.context().newCDPSession(page);
  const send = (type: "touchStart" | "touchMove" | "touchEnd", x?: number) =>
    cdp.send("Input.dispatchTouchEvent", { type, touchPoints: x === undefined ? [] : [{ x, y }] });
  await send("touchStart", 100);
  for (let x = 130; x <= 280; x += 30) await send("touchMove", x);
  await send("touchEnd");
}

test.beforeEach(async ({ page }) => {
  await mockSettingsApis(page, {
    profiles: () => [
      { name: "main", is_default: true },
      { name: "work", is_default: false },
    ],
  });
  await page.route("**/api/system/logs**", (r) =>
    r.fulfill({ json: { status: "available", content: "word ".repeat(200), lineCount: 1, truncated: false } }),
  );
  await page.route(/\/api\/profiles\/[^/]+\/settings$/, (r) => r.fulfill({ json: {} }));
  await page.goto("/settings");
  await expect(title(page, "Settings")).toBeVisible();
});

test("from the section list it closes Settings", async ({ page }) => {
  await swipeRight(page, page.getByTestId("settings-section-list"));
  await expect(page).toHaveURL(/\/$/);
});

test("from a section it opens the section list", async ({ page }) => {
  await page.locator('[data-settings-tab="profiles"]:visible').tap();
  await expect(title(page, "Profiles")).toBeVisible();
  await swipeRight(page, page.getByTestId("settings-page"));
  await expect(title(page, "Settings")).toBeVisible();
  await expect(page).toHaveURL(/\/settings$/);
});

test("from a sub-page it opens the section, one step for each swipe", async ({ page }) => {
  await page.locator('[data-settings-tab="profiles"]:visible').tap();
  await page.getByRole("group", { name: "Profiles" }).getByRole("button", { name: "work", exact: true }).tap();
  await expect(title(page, "work")).toBeVisible();
  await swipeRight(page, page.getByTestId("settings-page"));
  await expect(title(page, "Profiles")).toBeVisible();
  await expect(page).toHaveURL(/\/settings\/profiles$/);
});

test("over a sideways scroller it scrolls, and goes back only from the scroller's start", async ({ page }) => {
  await page.goto("/settings/logs");
  const log = page.getByTestId("logs-content");
  await log.evaluate((el) => (el.scrollLeft = 150));
  await swipeRight(page, log);
  await expect.poll(() => log.evaluate((el) => el.scrollLeft)).toBe(0);
  await expect(page).toHaveURL(/\/settings\/logs$/);
  await swipeRight(page, log);
  await expect(title(page, "Settings")).toBeVisible();
});
