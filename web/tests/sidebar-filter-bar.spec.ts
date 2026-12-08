// The sidebar's filter bar (#6450) and its Filter menu (#6451): the result line, header counts in Sessions on the
// line's basis, Needs you's global count, the empty state, chips, focus and Escape with the app's listeners live, and
// 44px targets on a phone. Sentences and counts are unit-tested in filterGroups.test.ts.

import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { installSidebarMocks, type MockSessionInput } from "./helpers/sidebarMocks";
import { openMobileSidebar } from "./helpers/sidebar";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";

const SESSIONS: MockSessionInput[] = [
  { id: "s-a", title: "alpha-session", project_path: "/tmp/repo", branch: "feat/a" },
  { id: "s-b", title: "beta-session", project_path: "/tmp/repo", branch: "feat/b" },
  { id: "s-w", title: "waiting-session", project_path: "/tmp/repo", branch: "feat/w", fields: { status: "Waiting" } },
];

const sidebar = (page: Page) => page.locator('[role="navigation"][aria-label="Sessions sidebar"]');

async function openFilter(page: Page): Promise<Locator> {
  await sidebar(page).getByTestId("sidebar-view-toggle").click();
  await page.getByTestId("sidebar-filter-toggle").click();
  const field = sidebar(page)
    .getByRole("search")
    .getByRole("textbox", { name: "Filter Sessions by Title, branch, path, Agent or group" });
  await expect(field).toBeFocused();
  return field;
}

test.describe("sidebar filter bar (#6450)", () => {
  test("says how many Sessions show, the header counts the same Sessions, and Clear filters restores an empty list", async ({
    page,
  }) => {
    // A second Session on alpha's branch shares its row, so the row holds two.
    const sessions = [...SESSIONS, { id: "s-a2", title: "alpha-second", project_path: "/tmp/repo", branch: "feat/a" }];
    await installSidebarMocks(page, { sessions });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const rows = sidebar(page).getByTestId("sidebar-session-row");
    await expect(rows).toHaveCount(3);

    const field = await openFilter(page);
    const needsYouCount = sidebar(page).getByTestId("sidebar-filter-needs-you-count");
    await expect(needsYouCount).toHaveText("1");

    await field.fill("alpha");
    await expect(rows).toHaveCount(1);
    await expect(sidebar(page).getByRole("status").filter({ hasText: "Sessions" })).toHaveText("2 of 4 Sessions");
    await expect(sidebar(page).getByTestId("sidebar-group-session-count").first()).toHaveText("(2)");
    // Needs you counts every Session, whatever the text hides.
    await expect(needsYouCount).toHaveText("1");

    await field.fill("zzz-nothing");
    await expect(sidebar(page).getByText("No Sessions match")).toBeVisible();
    await sidebar(page).getByRole("button", { name: "Clear filters" }).click();
    await expect(rows).toHaveCount(3);
    await expect(field).toHaveValue("");
  });

  test("Escape clears the text, then closes the bar, while the app's Escape leaves the open file alone", async ({
    page,
  }) => {
    await setupDiffSession(page, {
      files: diffFilesResponse([{ path: "src/example.ts" }]),
      contents: diffFileResponse({ path: "src/example.ts" }, "const x = 1;\n", "const x = 2;\n"),
    });
    await page.setViewportSize({ width: 1280, height: 720 });
    await openDiffSession(page);
    await openDiffFile(page, "example.ts");
    // The app's Escape closes this tab, so it staying open shows the field kept Escape.
    const fileTab = page.getByTestId("main-view-tab-file");
    await expect(fileTab).toBeVisible();

    const field = await openFilter(page);
    await field.fill("pinch");
    await field.press("Escape");
    await expect(field).toHaveValue("");
    await expect(field).toBeFocused();
    await expect(fileTab).toBeVisible();
    await field.press("Escape");
    await expect(field).toHaveCount(0);
    await expect(fileTab).toBeVisible();
  });

  test("Clear text keeps focus in the field, and Clear all clears a plugin facet and focuses the field", async ({
    page,
  }) => {
    await installSidebarMocks(page, { sessions: SESSIONS });
    await page.route("**/api/plugins/ui-state", (r) =>
      r.fulfill({
        json: {
          notifications: [],
          entries: [
            {
              plugin_id: "acme.kit",
              slot: "filter-facet",
              id: "by-status",
              payload: { label: "Status", column: "status-col", options: [{ value: "running", label: "Running" }] },
            },
            {
              plugin_id: "acme.kit",
              slot: "row-column",
              id: "status-col",
              session_id: "s-a",
              payload: { text: "running", filter_values: ["running"] },
            },
          ],
        },
      }),
    );
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const rows = sidebar(page).getByTestId("sidebar-session-row");
    await expect(rows).toHaveCount(3);

    const field = await openFilter(page);
    await field.fill("beta");
    await sidebar(page).getByRole("button", { name: "Clear text" }).click();
    await expect(field).toHaveValue("");
    await expect(field).toBeFocused();

    const menu = sidebar(page).getByTestId("sidebar-filter-menu");
    await menu.click();
    await sidebar(page).getByTestId("sidebar-facet-option-by-status-running").check();
    await expect(rows).toHaveCount(1);
    // The popover covers the result line, so it closes first, as a person would close it.
    await page.keyboard.press("Escape");
    await expect(menu).toBeFocused();
    await sidebar(page).getByTestId("sidebar-filter-clear-all").click();
    await expect(rows).toHaveCount(3);
    await expect(menu).toHaveAccessibleName("Filter");
    await expect(field).toBeFocused();
  });

  test("Escape closes the Filter menu, leaving the bar and the open file alone", async ({ page }) => {
    await setupDiffSession(page, {
      files: diffFilesResponse([{ path: "src/example.ts" }]),
      contents: diffFileResponse({ path: "src/example.ts" }, "const x = 1;\n", "const x = 2;\n"),
    });
    await page.setViewportSize({ width: 1280, height: 720 });
    await openDiffSession(page);
    await openDiffFile(page, "example.ts");
    const fileTab = page.getByTestId("main-view-tab-file");
    await expect(fileTab).toBeVisible();

    const field = await openFilter(page);
    const menu = sidebar(page).getByTestId("sidebar-filter-menu");
    await menu.click();
    const dialog = sidebar(page).getByRole("dialog", { name: "Filter Sessions" });
    await expect(dialog.getByRole("checkbox").first()).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
    await expect(menu).toBeFocused();
    await expect(field).toBeVisible();
    await expect(fileTab).toBeVisible();
  });

  test("a Status pick and text combine; its chip says so and removes it", async ({ page }) => {
    // A second Waiting row without "session" in it: text alone shows 3 rows and Waiting alone 2, so both must apply.
    const sessions = [
      ...SESSIONS,
      { id: "s-g", title: "gamma", project_path: "/tmp/repo", branch: "feat/g", fields: { status: "Waiting" } },
    ];
    await installSidebarMocks(page, { sessions });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const rows = sidebar(page).getByTestId("sidebar-session-row");
    await expect(rows).toHaveCount(4);

    const field = await openFilter(page);
    await field.fill("session");
    const menu = sidebar(page).getByTestId("sidebar-filter-menu");
    await menu.click();
    await sidebar(page).getByTestId("sidebar-filter-option-status-Waiting").check();
    await page.keyboard.press("Escape");
    await expect(rows).toHaveCount(1);
    await expect(rows).toContainText("waiting-session");
    await expect(sidebar(page).getByTestId("sidebar-filter-result")).toHaveText("1 of 4 Sessions");
    await expect(menu).toHaveAccessibleName("Filter, 1 active");
    await sidebar(page).getByRole("button", { name: "Remove filter: Waiting" }).click();
    await expect(rows).toHaveCount(3);
    await expect(sidebar(page).getByTestId("sidebar-filter-result")).toHaveText("3 of 4 Sessions");
    await expect(sidebar(page).getByTestId("sidebar-filter-needs-you")).toBeFocused();
  });

  test("removing a chip focuses the next chip, else the previous, else Needs you", async ({ page }) => {
    const sessions: MockSessionInput[] = [
      { id: "s-w", title: "waiting", project_path: "/tmp/repo", branch: "feat/w", fields: { status: "Waiting" } },
      { id: "s-r", title: "running", project_path: "/tmp/repo", branch: "feat/r", fields: { status: "Running" } },
      { id: "s-i", title: "idle", project_path: "/tmp/repo", branch: "feat/i", fields: { status: "Idle" } },
    ];
    await installSidebarMocks(page, { sessions });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await openFilter(page);
    await sidebar(page).getByTestId("sidebar-filter-menu").click();
    for (const s of ["Waiting", "Running", "Idle"]) {
      await sidebar(page).getByTestId(`sidebar-filter-option-status-${s}`).check();
    }
    await page.keyboard.press("Escape");
    const chip = (name: string) => sidebar(page).getByRole("button", { name: `Remove filter: ${name}` });
    await expect(sidebar(page).getByTestId("sidebar-filter-chip")).toHaveCount(3);

    await chip("Running").click();
    await expect(chip("Idle")).toBeFocused();
    await chip("Idle").click();
    await expect(chip("Waiting")).toBeFocused();
    await chip("Waiting").click();
    await expect(sidebar(page).getByTestId("sidebar-filter-needs-you")).toBeFocused();
  });

  for (const width of [200, 280]) {
    test(`the Filter menu fits inside a ${width}px sidebar`, async ({ page }) => {
      await page.addInitScript((w) => localStorage.setItem("aoe-sidebar-width", String(w)), width);
      await installSidebarMocks(page, { sessions: SESSIONS });
      await page.setViewportSize({ width: 1280, height: 720 });
      await page.goto("/");
      await openFilter(page);
      await sidebar(page).getByTestId("sidebar-filter-menu").click();
      const panel = await sidebar(page).getByTestId("sidebar-filter-menu-panel").boundingBox();
      const bar = await sidebar(page).boundingBox();
      // The saved width took effect, so this measures the narrow sidebar.
      expect(Math.abs(bar!.width - width)).toBeLessThan(8);
      expect(panel!.x).toBeGreaterThanOrEqual(bar!.x);
      expect(panel!.x + panel!.width).toBeLessThanOrEqual(bar!.x + bar!.width);
    });
  }

  test("phone: the field, the chips, the Filter button, Clear text and Clear all are 44px tall", async ({ page }) => {
    await installSidebarMocks(page, { sessions: SESSIONS });
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto("/");
    await openMobileSidebar(page);
    const field = await openFilter(page);
    await field.fill("alpha");
    const menu = sidebar(page).getByTestId("sidebar-filter-menu");
    await menu.click();
    await sidebar(page).getByTestId("sidebar-filter-option-status-Idle").check();
    await page.keyboard.press("Escape");
    for (const target of [
      field,
      menu,
      sidebar(page).getByRole("button", { name: "Remove filter: Idle" }),
      sidebar(page).getByTestId("sidebar-filter-needs-you"),
      sidebar(page).getByRole("button", { name: "Clear text" }),
      sidebar(page).getByTestId("sidebar-filter-clear-all"),
    ]) {
      await expect.poll(async () => Math.round((await target.boundingBox())?.height ?? 0)).toBeGreaterThanOrEqual(44);
    }
  });
});
