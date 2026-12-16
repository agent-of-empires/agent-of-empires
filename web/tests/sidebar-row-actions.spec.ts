// The open Session's actions sit on its sidebar row (#6425): a ⋯ shown on hover, on the row's focus and always on the
// open row, opening the row's right-click menu.

import { test, expect, observeFor } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";

const SESSIONS = [
  sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", status: "Idle" }),
  sessionResponse({ id: "build", title: "Build", project_path: "/repo/shop", status: "Idle" }),
];

test("a row's ⋯ shows on hover and on the open row, opens its menu, and keeps the row lit", async ({ page }) => {
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: SESSIONS, workspace_ordering: [] },
    }),
  );
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/session/plan");
  const row = (title: string) => page.getByTestId("sidebar-session-row").filter({ hasText: title });
  const dots = (title: string) => page.getByRole("button", { name: `Actions for ${title}` });

  await expect(row("Plan")).toHaveAttribute("data-active-session-row", "true");
  await expect(dots("Plan")).toHaveCSS("opacity", "1");
  await expect(dots("Build")).toHaveCSS("opacity", "0");
  // Keyboard focus on the row shows it too, with no hover.
  await row("Build").focus();
  await expect(dots("Build")).toHaveCSS("opacity", "1");

  await row("Build").hover();
  await expect(dots("Build")).toHaveCSS("opacity", "1");
  // The hover background fades in; sample it once the transition has finished.
  await expect.poll(() => row("Build").evaluate((el) => el.getAnimations().length)).toBe(0);
  const lit = await row("Build").evaluate((el) => getComputedStyle(el).backgroundColor);
  expect(lit).not.toBe("rgba(0, 0, 0, 0)");
  // Moving onto the ⋯ must not start the row fading out: hold it past the 150ms colour transition.
  await dots("Build").hover();
  await observeFor(page, 400, async () => {
    expect(await row("Build").evaluate((el) => getComputedStyle(el).backgroundColor)).toBe(lit);
  });

  await dots("Build").click();
  const menu = page.getByTestId("sidebar-context-menu");
  await expect(menu).toBeVisible();
  await expect(dots("Build")).toHaveAttribute("aria-expanded", "true");
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(dots("Build")).toBeFocused();

  await row("Plan").focus();
  await page.keyboard.press("Shift+F10");
  await expect(menu).toBeVisible();
  await expect(menu.locator("button:not([disabled]):visible").first()).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(row("Plan")).toBeFocused();
});
