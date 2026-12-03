// #4595: an iPhone tab finds how to get notifications from the install banner.
// The harness serves on 127.0.0.1, which counts as a secure origin.

import { devices, type Page } from "@playwright/test";
import { test, expect } from "../helpers/liveTest";

test.use({ ...devices["iPhone 13"] });

const BANNER = "Get notifications on this device";
const HIDE = "Hide notification steps";
const IOS_STEPS = [
  "Tap Share › Add to Home Screen.",
  "Open AoE from your Home Screen and sign in.",
  "Come back here and tap Enable notifications.",
];

/** First-run overlays are suppressed for automated browsers; present as a real one. */
const presentAsRealBrowser = (page: Page) =>
  page.addInitScript(() => Object.defineProperty(navigator, "webdriver", { get: () => false }));

/** Leaves setup for later and turns tips off, so `/` opens the dashboard with no other modal. */
async function openDashboard(page: Page, baseUrl: string) {
  expect((await page.request.patch(`${baseUrl}/api/setup`, { data: { deferred: true } })).ok()).toBeTruthy();
  expect((await page.request.post(`${baseUrl}/api/tips/show`, { data: { enabled: false } })).ok()).toBeTruthy();
  await presentAsRealBrowser(page);
  // iOS Safari exposes push only to Home Screen apps; Chromium's iPhone emulation still has it.
  await page.addInitScript(() => delete (window as { PushManager?: unknown }).PushManager);
  await page.goto(baseUrl);
  // A phone lands on the dashboard, with ☰ for the session drawer.
  await expect(page.getByTestId("topbar-menu")).toBeVisible();
}

test("a phone on a fresh server finds the iOS steps in the banner", async ({ page, serve }) => {
  await openDashboard(page, serve.baseUrl);
  const banner = page.getByRole("region", { name: BANNER });
  await expect(banner).toBeVisible();
  await expect(banner.getByText("Share › Add to Home Screen", { exact: true })).toBeVisible();
});

test("× hides the banner across a reload, and Settings › Notifications keeps the steps", async ({ page, serve }) => {
  await openDashboard(page, serve.baseUrl);
  const banner = page.getByRole("region", { name: BANNER });
  await banner.getByRole("button", { name: HIDE }).click();
  await expect(banner).toHaveCount(0);
  await page.reload();
  // A phone lands on the dashboard, with ☰ for the session drawer.
  await expect(page.getByTestId("topbar-menu")).toBeVisible();
  await expect(page.getByRole("region", { name: BANNER })).toHaveCount(0);

  await page.goto(`${serve.baseUrl}/settings/notifications`);
  await page.getByText("How to install on iPhone or iPad").click();
  await expect(page.getByRole("listitem").filter({ hasText: /Home Screen|Enable notifications/ })).toHaveText(
    IOS_STEPS,
  );
});
