// The sidebar's filter bar (#6450) and its Filter menu (#6451): the result line, Needs you's global count, the empty
// state, a chip, and Escape with the app's listeners live. Counts are unit-tested in filterGroups.test.ts.

import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openMobileSidebar } from "./helpers/sidebar";
import { installSidebarMocks, type MockSessionInput } from "./helpers/sidebarMocks";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";
import { iPhone13 } from "./helpers/viewports";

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
  test("says how many Sessions show, and Clear filters restores an empty list", async ({ page }) => {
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
    // The filter opens every header, and an open header shows no count.
    await expect(sidebar(page).getByTestId("sidebar-group-session-count")).toHaveCount(0);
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

  test("a reload brings the open bar back without what is gone by then, and a closed one stays closed", async ({
    page,
  }) => {
    const gone = {
      id: "s-g",
      title: "gone-session",
      project_path: "/gone",
      branch: "feat/g",
      fields: { tool: "codex" },
    };
    await installSidebarMocks(page, { sessions: [...SESSIONS, gone] });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const field = await openFilter(page);
    await field.fill("session");
    await sidebar(page).getByTestId("sidebar-filter-needs-you").click();
    await sidebar(page).getByTestId("sidebar-filter-menu").click();
    for (const option of ["status-Waiting", "agent-fake-agent", "agent-codex", "project-/tmp/repo", "project-/gone"])
      await sidebar(page).getByTestId(`sidebar-filter-option-${option}`).check();

    await installSidebarMocks(page, { sessions: SESSIONS });
    const loaded = Promise.withResolvers<void>();
    await page.route(/\/api\/sessions\?/, (r) => loaded.promise.then(() => r.fallback()));
    await page.reload();
    await expect(field).toHaveValue("session");
    await expect(sidebar(page).getByText("No Sessions match")).toHaveCount(0);
    loaded.resolve();
    await expect(sidebar(page).getByTestId("sidebar-filter-chip")).toHaveText([/Waiting/, "fake-agent", "repo"]);
    await expect(sidebar(page).getByTestId("sidebar-filter-result")).toHaveText("1 of 3 Sessions");
    await expect(sidebar(page).getByTestId("sidebar-filter-needs-you")).toHaveAttribute("aria-pressed", "true");
    await expect(field).not.toBeFocused();

    await sidebar(page).getByTestId("sidebar-view-toggle").click();
    await page.getByTestId("sidebar-filter-toggle").click();
    await page.reload();
    await expect(sidebar(page).getByTestId("sidebar-session-row")).toHaveCount(3);
    await expect(field).toHaveCount(0);
  });
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("the Filter menu scrolls to its last entry under a finger, and the list behind it stays", async ({ page }) => {
    const sessions = Array.from({ length: 20 }, (_, i) => ({
      id: `s-${i}`,
      title: `session-${i}`,
      project_path: `/tmp/repo-${String(i).padStart(2, "0")}`,
      branch: null,
    }));
    await installSidebarMocks(page, { sessions });
    await page.goto("/");
    await openMobileSidebar(page);
    await openFilter(page);
    await sidebar(page).getByTestId("sidebar-filter-menu").tap();
    const row = sidebar(page).getByTestId("sidebar-session-row").first();
    const rowBefore = await row.boundingBox();
    const menu = sidebar(page).getByTestId("sidebar-filter-menu-panel");
    const { x, y } = (await menu.boundingBox())!;

    const cdp = await page.context().newCDPSession(page);
    const touch = (type: "touchStart" | "touchMove" | "touchEnd", at?: number) =>
      cdp.send("Input.dispatchTouchEvent", { type, touchPoints: at === undefined ? [] : [{ x: x + 100, y: y + at }] });
    await expect(async () => {
      await touch("touchStart", 350);
      for (let at = 300; at >= 50; at -= 50) await touch("touchMove", at);
      await touch("touchEnd");
      expect(await menu.evaluate((el) => el.scrollHeight - el.clientHeight - el.scrollTop)).toBeLessThan(2);
    }).toPass();
    expect(await row.boundingBox()).toEqual(rowBefore);

    // A finger's tap, which the footer takes where it covers the menu.
    const last = sidebar(page).getByTestId("sidebar-filter-option-project-/tmp/repo-19");
    const box = (await last.boundingBox())!;
    await page.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
    await expect(last).toBeChecked();
  });

  test("on its side, the Filter menu gets room under the plugin pages", async ({ page }) => {
    await installSidebarMocks(page, { sessions: SESSIONS });
    const pages = ["a", "b", "c"].map((id) => ({
      plugin_id: "acme.kit",
      id,
      title: id,
      url: "/",
      placement: "sidebar",
    }));
    await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: [], notifications: [], pages } }));
    await page.setViewportSize({ width: 844, height: 390 });
    await page.goto("/");
    await openFilter(page);
    await sidebar(page).getByTestId("sidebar-filter-menu").tap();
    const boxes = sidebar(page).getByTestId("sidebar-filter-menu-panel").getByRole("checkbox");
    for (const i of [0, 1]) await expect(boxes.nth(i)).toBeInViewport({ ratio: 1 });
  });

  test("on a small one on its side, the app's ⋯ scrolls to its last entry", async ({ page }) => {
    await installSidebarMocks(page, { sessions: SESSIONS });
    await page.setViewportSize({ width: 667, height: 375 });
    await page.goto("/");
    await openMobileSidebar(page);
    await sidebar(page).getByRole("button", { name: "More options" }).tap();
    const last = sidebar(page).getByRole("menuitem").last();
    await last.scrollIntoViewIfNeeded();
    await expect(last).toBeInViewport({ ratio: 1 });
  });
});
