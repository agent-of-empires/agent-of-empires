import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";
import { clickSidebarSession } from "./helpers/sidebar";
const SESSIONS = ["alpha", "beta", "gamma"];

async function mockPanelDefaults(page: Page) {
  await page.route(
    (url) => url.pathname === "/api/settings",
    (r) => r.fulfill({ json: { web: { auto_open_diff_pane: false, auto_open_terminal_pane: false } } }),
  );
}

async function boot(page: Page) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await page.route("**/api/sessions/*/diff/files", (r) =>
    r.fulfill({
      json: {
        files: [
          { path: "a.txt", status: "modified", additions: 1, deletions: 0 },
          { path: "b.txt", status: "added", additions: 2, deletions: 0 },
        ],
        per_repo_bases: [],
        warning: null,
      },
    }),
  );
  await mockSessionsList(page, () => SESSIONS.map((id) => ({ id, title: id })));
  await mockPanelDefaults(page);
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
}

const dockTabs = (page: Page) => page.locator('[data-pane-dock="right"] [data-testid^="pane-tab-"]');

test.describe("Side panel defaults", () => {
  test("a layout the user changed survives reload while the others follow the default", async ({ page }) => {
    await boot(page);
    await clickSidebarSession(page, "alpha");
    await page.getByTestId("right-dock-toggle").click();
    await page.getByTestId("pane-toggle-terminal").click();
    await expect(page.getByTestId("pane-tab-terminal:alpha:0")).toBeVisible();
    await page.reload();
    await expect(page.getByTestId("pane-tab-diff")).toBeVisible();
    await expect(page.getByTestId("pane-tab-terminal:alpha:0")).toBeVisible();
    // Beta keeps its default panels; only alpha's terminal tab, bound to alpha's shell, follows.
    await clickSidebarSession(page, "beta");
    await expect(dockTabs(page)).toHaveCount(1);
    await expect(page.locator('[data-pane-dock="bottom"] [data-testid^="pane-tab-"]')).toHaveCount(0);
    await expect(page.getByTestId("pane-tab-terminal:alpha:0")).toBeVisible();
    await expect(page.getByTestId("pane-toggle-terminal")).toHaveAttribute("aria-pressed", "false");
  });
});
