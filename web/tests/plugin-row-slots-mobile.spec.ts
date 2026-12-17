// #2514: the github plugin's row-badge chips and row-column status used to
// render inline with the session name, so on the narrow mobile drawer the
// truncating name kept its width and the shrink-0 badges overflowed the row.
// They now sit on their own line. Real CSS at a mobile viewport, which jsdom
// cannot reproduce. A Home pane's linked title is here for the same reason.

import { test, expect } from "./helpers/mockedTest";
import { sessionResponse as baseSession } from "./helpers/sessions";
import { mockStaticApis } from "./helpers/apiMocks";
import { openMobileSidebar } from "./helpers/sidebar";
import { Page } from "@playwright/test";

const LONG_TITLE = "this-is-a-deliberately-very-long-session-name-that-eats-the-whole-row-width-on-mobile";

const sessionResponse = () =>
  baseSession({
    id: "s1",
    title: LONG_TITLE,
    project_path: "/tmp/repo",
    created_at: "2025-01-01T00:00:00Z",
    branch: "feature/x",
    urgent: false,
  });

// One icon chip per repo across a multi-repo workspace: enough shrink-0 badges
// that the old inline layout overflowed the narrow row instead of wrapping.
const BADGE_ITEMS = Array.from({ length: 12 }, (_, i) => ({
  icon: "git-pull-request",
  tone: "success",
  tooltip: `PR #${i + 1}`,
}));

const UI_ENTRIES = [
  {
    plugin_id: "acme.kit",
    slot: "row-badge",
    id: "github_pr_badge",
    session_id: "s1",
    payload: { items: BADGE_ITEMS },
  },
  {
    plugin_id: "acme.kit",
    slot: "row-column",
    id: "github_pr_status",
    session_id: "s1",
    payload: { text: "Changes requested", tone: "warning" },
  },
];

async function mockApis(page: Page, entries: unknown[] = UI_ENTRIES) {
  await mockStaticApis(page);
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: [sessionResponse()], workspace_ordering: ["/tmp/repo::feature/x"] },
    });
  });
  await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries, notifications: [] } }));
}

// A child element is "within" the row when its right edge does not spill past
// the row's right edge (a couple of px of slack for sub-pixel rounding).
async function allWithinRow(page: Page, selector: string): Promise<boolean> {
  return page.evaluate((sel) => {
    const row = document.querySelector("[data-testid='sidebar-session-row']");
    const els = Array.from(document.querySelectorAll(sel));
    if (!row || els.length === 0) return false;
    const r = row.getBoundingClientRect();
    return els.every((el) => {
      const e = el.getBoundingClientRect();
      return e.width > 0 && e.right <= r.right + 2;
    });
  }, selector);
}

test.describe("Plugin row slots on a mobile sidebar (#2514)", () => {
  test("row-column and badges stay within the row next to a long name", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await mockApis(page);
    await page.goto("/");
    await openMobileSidebar(page);

    await expect(page.locator("[data-testid='sidebar-session-row']")).toHaveCount(1, { timeout: 8000 });

    const column = "[data-plugin-slot='row-column']";
    const badge = "[data-plugin-slot='row-badge']";
    await expect(page.locator(column)).toBeVisible();
    await expect(page.locator(badge).first()).toBeVisible();

    // The status text and every badge icon render inside the row, not squeezed
    // to zero or clipped past its right edge.
    expect(await allWithinRow(page, column)).toBe(true);
    expect(await allWithinRow(page, badge)).toBe(true);
  });

  test("clicking a grouped badge cycles its values without selecting the row", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await mockApis(page, [
      {
        plugin_id: "acme.kit",
        slot: "row-badge",
        id: "usage",
        session_id: "s1",
        payload: {
          items: [
            { text: "5h 40%", group: "usage" },
            { text: "7d 12%", group: "usage" },
            { text: "stale", tone: "warn" },
          ],
        },
      },
    ]);
    await page.goto("/");
    await openMobileSidebar(page);
    await expect(page.locator("[data-testid='sidebar-session-row']")).toHaveCount(1, { timeout: 8000 });

    const chip = page.locator("button[data-plugin-slot='row-badge']");
    await expect(chip).toHaveText("5h 40%");
    const url = page.url();
    await chip.click();
    await expect(chip).toHaveText("7d 12%");
    await chip.click();
    await expect(chip).toHaveText("5h 40%");
    await expect(page.getByText("stale")).toBeVisible();
    expect(page.url()).toBe(url);
    // The drawer stays open: a click on the chip must not reach the row's select handler.
    await expect(page.locator("[data-testid='sidebar-session-row']")).toBeVisible();
  });
});

test("a Home pane's linked title wraps instead of being cut off", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const title = "Nightly build of the payments service on the staging cluster: two checks failed";
  const payload = { title, body: "Last run 04:10", href: "/plugins/acme.kit/board" };
  await mockApis(page, [{ plugin_id: "acme.kit", slot: "home-pane", id: "nightly", payload }]);
  await page.goto("/");
  const text = page.getByRole("link", { name: title }).getByText(title);
  await expect(text).toBeVisible();
  expect(await text.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
});
