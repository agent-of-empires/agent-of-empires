// On a phone viewport with structured session layers, dismissing the push health
// banner moves focus to a control that is actually visible, not an inactive layer.
import { devices } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

test("dismissing the push banner on a phone focuses a visible control outside inert layers", async ({ page }) => {
  await page.addInitScript(() => {
    try {
      localStorage.setItem("aoe.push.wanted", "1");
    } catch {
      // Opaque about:blank before the app origin.
    }
    Object.defineProperty(Notification, "permission", { configurable: true, get: () => "granted" });
  });
  await page.route("**/api/push/status*", (r) =>
    r.fulfill({ json: { enabled: true, login_required: false, subscription: null } }),
  );
  const mock = await mockAcpSession(page, {
    title: "phone-push",
    sessionFields: { acp_agent: "claude" },
  });
  await openStructuredSession(page, mock);
  const banner = page.getByRole("alert", { name: "Notifications stopped" });
  await expect(banner).toBeVisible();
  const dismiss = banner.getByRole("button", { name: "Dismiss notifications notice" });
  await dismiss.focus();
  await page.keyboard.press("Enter");
  await expect(banner).toHaveCount(0);
  await expect
    .poll(() =>
      page.evaluate(() => {
        const el = document.activeElement as HTMLElement | null;
        if (!el || el === document.body) return null;
        const style = getComputedStyle(el);
        return {
          tag: el.tagName,
          visible: style.visibility !== "hidden" && style.display !== "none" && el.getClientRects().length > 0,
          inert: el.closest("[inert]") !== null,
        };
      }),
    )
    .not.toBeNull();
  const focused = await page.evaluate(() => {
    const el = document.activeElement as HTMLElement;
    const style = getComputedStyle(el);
    return {
      visible: style.visibility !== "hidden" && style.display !== "none" && el.getClientRects().length > 0,
      inert: el.closest("[inert]") !== null,
    };
  });
  expect(focused).toEqual({ visible: true, inert: false });
});
