import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";

// Where focus goes once a linked toast (#5344) is opened from the keyboard.

async function countSwListeners(page: Page) {
  await page.addInitScript(() => {
    // Counts the ToastProvider's service-worker listener, so a test can wait until a push would
    // be heard instead of racing the effect that adds it.
    const sw = navigator.serviceWorker as unknown as EventTarget & { __messageListeners?: number };
    const add = sw.addEventListener.bind(sw);
    sw.addEventListener = ((type: string, ...rest: [EventListenerOrEventListenerObject, AddEventListenerOptions?]) => {
      if (type === "message") sw.__messageListeners = (sw.__messageListeners ?? 0) + 1;
      return add(type, ...rest);
    }) as typeof sw.addEventListener;
  });
}

async function swListening(page: Page) {
  await page.waitForFunction(
    () => ((navigator.serviceWorker as unknown as { __messageListeners?: number }).__messageListeners ?? 0) > 0,
  );
}

async function pushSessionToast(page: Page) {
  await page.evaluate(() =>
    navigator.serviceWorker.dispatchEvent(
      new MessageEvent("message", { data: { type: "aoe-push", payload: { title: "Done", session_id: "s-1" } } }),
    ),
  );
}

// Starts the keyboard at the toast column, then Tabs: the opener comes first in each toast, Dismiss last. The column
// is made focusable only for this, as a fixed starting point that doesn't depend on the rest of the page.
async function tabTo(page: Page, name: string) {
  await page.getByTestId("toast-list").evaluate((list) => {
    list.tabIndex = -1;
    list.focus();
  });
  for (let i = 0; i < 4; i++) {
    await page.keyboard.press("Tab");
    const reached = await page.evaluate((n) => {
      const el = document.activeElement;
      return !!el?.closest("[data-testid=toast-list]") && (el.getAttribute("aria-label") ?? el.textContent) === n;
    }, name);
    if (reached) return i + 1;
  }
  throw new Error(`keyboard never reached ${name}`);
}

test.describe("linked toasts from the keyboard (#5344)", () => {
  test.beforeEach(async ({ page }) => {
    await countSwListeners(page);
  });

  // #5548: activating a toast must not drop focus to the page body. The control focused before the keyboard
  // reached the toast column is where focus returns once no toast opener is left.
  test("a session toast the app can't open returns focus to the previous control", async ({ page }) => {
    await page.goto("/");
    const list = page.getByTestId("toast-list");
    await swListening(page);
    const before = page.getByRole("button").first();
    await before.focus();

    await pushSessionToast(page);
    await expect(list.getByRole("button", { name: "Done" })).toBeVisible();
    await tabTo(page, "Done");
    await page.keyboard.press("Enter");
    await expect(list.getByText("Done")).toHaveCount(0);
    await expect(before).toBeFocused();
  });

  test("a toast hands focus to the next toast's opener, then back to the previous control", async ({ page }) => {
    await page.goto("/");
    const list = page.getByTestId("toast-list");
    await swListening(page);
    const before = page.getByRole("button").first();
    await before.focus();

    await pushSessionToast(page);
    await page.evaluate(() =>
      navigator.serviceWorker.dispatchEvent(
        new MessageEvent("message", { data: { type: "aoe-push", payload: { title: "Next", session_id: "s-2" } } }),
      ),
    );
    await expect(list.getByRole("button", { name: "Next" })).toBeVisible();
    await tabTo(page, "Done");
    await page.keyboard.press("Enter");
    await expect(list.getByText("Done")).toHaveCount(0);
    await expect(list.getByRole("button", { name: "Next" })).toBeFocused();

    await page.keyboard.press("Enter");
    await expect(list.getByText("Next")).toHaveCount(0);
    await expect(before).toBeFocused();
  });
});
