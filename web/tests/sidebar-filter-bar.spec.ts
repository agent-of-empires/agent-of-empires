// The sidebar's filter bar (#6450): the result line, header counts that follow the filter, Needs you's global count,
// the empty state, and 44px targets on a phone. Sentences and counts are unit-tested in filterGroups.test.ts.

import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { installSidebarMocks, type MockSessionInput } from "./helpers/sidebarMocks";
import { openMobileSidebar } from "./helpers/sidebar";

const SESSIONS: MockSessionInput[] = [
  { id: "s-a", title: "alpha-session", project_path: "/tmp/repo", branch: "feat/a" },
  { id: "s-b", title: "beta-session", project_path: "/tmp/repo", branch: "feat/b" },
  { id: "s-w", title: "waiting-session", project_path: "/tmp/repo", branch: "feat/w", fields: { status: "Waiting" } },
];

const sidebar = (page: Page) => page.locator('[role="navigation"][aria-label="Sessions sidebar"]');

async function openFilter(page: Page): Promise<Locator> {
  await sidebar(page).getByTestId("sidebar-view-toggle").click();
  await page.getByTestId("sidebar-filter-toggle").click();
  const field = sidebar(page).getByRole("search").getByRole("textbox", { name: "Filter sessions by name or branch" });
  await expect(field).toBeFocused();
  return field;
}

test.describe("sidebar filter bar (#6450)", () => {
  test("says how many Sessions show, the header count follows, and Clear filters restores an empty list", async ({
    page,
  }) => {
    await installSidebarMocks(page, { sessions: SESSIONS });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const rows = sidebar(page).getByTestId("sidebar-session-row");
    await expect(rows).toHaveCount(3);

    const field = await openFilter(page);
    const needsYouCount = sidebar(page).getByTestId("sidebar-filter-needs-you-count");
    await expect(needsYouCount).toHaveText("1");

    await field.fill("alpha");
    await expect(rows).toHaveCount(1);
    await expect(sidebar(page).getByRole("status").filter({ hasText: "Sessions" })).toHaveText("1 of 3 Sessions");
    await expect(sidebar(page).getByTestId("sidebar-group-session-count").first()).toHaveText("(1)");
    // Needs you counts every Session, whatever the text hides.
    await expect(needsYouCount).toHaveText("1");

    await field.fill("zzz-nothing");
    await expect(sidebar(page).getByText("No Sessions match")).toBeVisible();
    await sidebar(page).getByRole("button", { name: "Clear filters" }).click();
    await expect(rows).toHaveCount(3);
    await expect(field).toHaveValue("");
  });

  test("phone: the field, the chip, Clear text and Clear all are 44px tall", async ({ page }) => {
    await installSidebarMocks(page, { sessions: SESSIONS });
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto("/");
    await openMobileSidebar(page);
    const field = await openFilter(page);
    await field.fill("alpha");
    for (const target of [
      field,
      sidebar(page).getByTestId("sidebar-filter-needs-you"),
      sidebar(page).getByRole("button", { name: "Clear text" }),
      sidebar(page).getByTestId("sidebar-filter-clear-all"),
    ]) {
      await expect.poll(async () => Math.round((await target.boundingBox())?.height ?? 0)).toBeGreaterThanOrEqual(44);
    }
  });
});
