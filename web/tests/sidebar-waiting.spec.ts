// A Session waiting for you stands out in the sidebar (#6427): its row is tinted and says so to a screen
// reader, and its group's header counts it in an amber pill that stays when the group is collapsed.

import { test, expect } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";

const SESSIONS = [
  sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", status: "Waiting" }),
  sessionResponse({ id: "build", title: "Build", project_path: "/repo/shop", status: "Running" }),
  sessionResponse({ id: "notes", title: "Notes", project_path: "/repo/docs", status: "Idle" }),
];

test("a waiting row stands out, and its group counts it even when collapsed", async ({ page }) => {
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: SESSIONS, workspace_ordering: [] },
    }),
  );
  await page.goto("/");
  const row = (title: string) => page.getByTestId("sidebar-session-row").filter({ hasText: title });

  await expect(row("Plan")).toHaveAccessibleName(/Plan\s*, waiting for you/);
  await expect(row("Build")).not.toHaveAccessibleName(/waiting for you/);

  const header = page.getByTestId("sidebar-group-header").filter({ hasText: "shop" });
  const pill = header.getByTestId("sidebar-group-waiting-badge");
  await expect(pill).toBeVisible();
  await expect(pill).toContainText("1 waiting for you");
  await expect(
    page.getByTestId("sidebar-group-header").filter({ hasText: "docs" }).getByTestId("sidebar-group-waiting-badge"),
  ).toHaveCount(0);

  await header.locator("[aria-expanded]").first().click();
  await expect(header.locator("[aria-expanded]").first()).toHaveAttribute("aria-expanded", "false");
  await expect(row("Plan")).toHaveCount(0);
  await expect(pill).toBeVisible();
});
