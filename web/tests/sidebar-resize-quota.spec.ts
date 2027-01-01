// #1345: clicking the sidebar resize bar with no drag crashed the app when
// localStorage was full, because setItem ran unguarded inside a React setState
// updater and the throw blanked the dashboard through the commit phase. The stub
// throws only for the sidebar width key, and only once the gesture starts, so
// page-load writes to other keys are unaffected.

import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis } from "./helpers/apiMocks";
import type { Page } from "@playwright/test";

declare global {
  interface Window {
    __enableQuotaThrow: (key: string) => void;
  }
}

const SIDEBAR_WIDTH_KEY = "aoe-sidebar-width";

async function stubQuotaForKey(page: Page) {
  await page.addInitScript(() => {
    const throwSet = new Set<string>();
    const original = Storage.prototype.setItem;
    Storage.prototype.setItem = function (key, value) {
      if (throwSet.has(key)) {
        throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
      }
      return original.call(this, key, value);
    };
    window.__enableQuotaThrow = (key) => void throwSet.add(key);
  });
}

async function enableThrow(page: Page, key: string) {
  await page.evaluate((k) => window.__enableQuotaThrow(k), key);
}

async function mockApis(page: Page) {
  await mockStaticApis(page);
  await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
    r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: [], workspace_ordering: [] },
    }),
  );
}

test.describe("#1345 localStorage QuotaExceeded crash regression", () => {
  test("sidebar resize bar click does not crash when setItem throws QuotaExceeded", async ({ page }) => {
    await stubQuotaForKey(page);
    await mockApis(page);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();

    // Arm the quota throw AFTER page load so app-startup writes succeed.
    await enableThrow(page, SIDEBAR_WIDTH_KEY);

    const handle = page.getByTestId("sidebar-resize-handle");
    await expect(handle).toBeVisible();

    // Reproduce the exact reported gesture: mousedown + mouseup with no drag.
    // The previous bug fired localStorage.setItem unguarded inside a setState
    // updater, surfacing through the React commit phase.
    const box = await handle.boundingBox();
    if (!box) throw new Error("resize handle has no bounding box");
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.down();
    await page.mouse.up();

    // App stayed mounted. If the fix regresses, the React tree blanks and
    // the header detaches from the DOM.
    await expect(page.locator("header")).toBeVisible();
  });
});
