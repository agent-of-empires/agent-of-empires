// #2401: a plugin sort-key appears in the view menu and reorders rows by the
// referenced row-column's sort_value; a plugin filter-facet renders a control
// that filters by filter_values, combined with the text filter. The comparator
// math and the fallback when entries vanish live in the unit tests.

import { test, expect } from "./helpers/mockedTest";
import { sessionResponse as baseSession } from "./helpers/sessions";
import { mockStaticApis } from "./helpers/apiMocks";
import { Page } from "@playwright/test";

interface MockSession {
  id: string;
  title: string;
  branch: string;
  created_at: string;
}

const sessionResponse = (s: MockSession) => baseSession({ project_path: "/tmp/repo", urgent: false, ...s });

// A row-column with a sort scalar, a status facet token, plus the global
// sort-key and filter-facet that reference them, for one session.
function entriesForSession(sessionId: string, sortValue: number, status: string) {
  return [
    {
      plugin_id: "acme.kit",
      slot: "row-column",
      id: "metric",
      session_id: sessionId,
      payload: { text: String(sortValue), sort_value: sortValue },
    },
    {
      plugin_id: "acme.kit",
      slot: "row-column",
      id: "status-col",
      session_id: sessionId,
      payload: { text: status, filter_values: [status] },
    },
  ];
}

const options = [
  { value: "running", label: "Running", tone: "success" },
  { value: "idle", label: "Idle" },
  { value: "failed", label: "Failed" },
];

const GLOBAL_ENTRIES = [
  {
    plugin_id: "acme.kit",
    slot: "sort-key",
    id: "by-metric",
    payload: { label: "Metric", column: "metric", direction: "desc" },
  },
  {
    plugin_id: "acme.kit",
    slot: "filter-facet",
    id: "by-status",
    payload: {
      label: "Status",
      column: "status-col",
      options,
    },
  },
];

async function mockApis(page: Page, sessions: MockSession[], ordering: string[], uiEntries: unknown[]) {
  await mockStaticApis(page);
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: sessions.map(sessionResponse), workspace_ordering: ordering },
    });
  });
  await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: uiEntries, notifications: [] } }));
}

async function readWorkspaceTitles(page: Page): Promise<string[]> {
  return page.evaluate(() => {
    const rows = Array.from(document.querySelectorAll<HTMLAnchorElement>("[data-testid='sidebar-session-row']"));
    return rows.map((a) => a.querySelector("[title]")?.getAttribute("title") ?? "").filter(Boolean);
  });
}

const TOGGLE = "[data-testid='sidebar-view-toggle']";

const SESSIONS: MockSession[] = [
  { id: "s-low", title: "low-ws", branch: "feature/low", created_at: "2025-01-01T00:00:00Z" },
  { id: "s-high", title: "high-ws", branch: "feature/high", created_at: "2025-01-02T00:00:00Z" },
  { id: "s-mid", title: "mid-ws", branch: "feature/mid", created_at: "2025-01-03T00:00:00Z" },
];
// Manual order pins low, then high, then mid; absent the plugin sort this is
// the render order.
const ORDERING = ["/tmp/repo::feature/low", "/tmp/repo::feature/high", "/tmp/repo::feature/mid"];

const UI_ENTRIES = [
  ...GLOBAL_ENTRIES,
  ...entriesForSession("s-low", 1, "idle"),
  ...entriesForSession("s-high", 100, "running"),
  ...entriesForSession("s-mid", 50, "running"),
];

test.describe("Plugin sort-key and filter-facet slots (#2401)", () => {
  test("a plugin sort-key reorders rows by sort_value desc; a filter-facet filters by filter_values", async ({
    page,
  }) => {
    await mockApis(page, SESSIONS, ORDERING, UI_ENTRIES);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");

    // Custom order first.
    await expect.poll(() => readWorkspaceTitles(page), { timeout: 8000 }).toEqual(["low-ws", "high-ws", "mid-ws"]);

    // Open the menu; the plugin option appears below the built-ins, marked as this browser's alone.
    await page.locator(TOGGLE).click();
    const option = page.locator("[data-testid='sidebar-sort-option-plugin-by-metric']");
    await expect(option).toContainText("this browser");
    await option.click();
    await expect(page.locator(TOGGLE)).toHaveAttribute("data-sort", "plugin");

    // Rows now order by sort_value descending: 100, 50, 1.
    await expect.poll(() => readWorkspaceTitles(page), { timeout: 4000 }).toEqual(["high-ws", "mid-ws", "low-ws"]);

    // A row drag under a plugin sort does nothing.
    await expect(page.locator("[aria-roledescription='Press and hold to reorder']")).toHaveCount(0);

    // A plugin filter-facet filters rows by filter_values.
    await expect(page.locator("[data-testid='sidebar-session-row']")).toHaveCount(3, { timeout: 8000 });

    // Facets are sections of the filter bar's Filter menu; select "running".
    await page.locator(TOGGLE).click();
    await page.locator("[data-testid='sidebar-filter-toggle']").click();
    await page.locator("[data-testid='sidebar-filter-menu']").click();
    await page.locator("[data-testid='sidebar-facet-option-by-status-running']").click();

    // Only the two running sessions remain (high, mid); idle low-ws drops.
    await expect
      .poll(() => readWorkspaceTitles(page), { timeout: 4000 })
      .toEqual(expect.arrayContaining(["high-ws", "mid-ws"]));
    await expect.poll(() => readWorkspaceTitles(page), { timeout: 4000 }).not.toContain("low-ws");

    // Deselecting restores all three rows.
    await page.locator("[data-testid='sidebar-facet-option-by-status-running']").click();
    await expect.poll(() => readWorkspaceTitles(page), { timeout: 4000 }).toHaveLength(3);

    // A facet no row matches says so without pointing at Needs you.
    await page.locator("[data-testid='sidebar-facet-option-by-status-failed']").click();
    await expect(page.getByText("No Sessions match")).toBeVisible();
    await expect(page.getByText("Nothing passes the filters.")).toBeVisible();

    // After a reload the pick is on again, until its plugin no longer offers it.
    await page.reload();
    await expect(page.getByRole("button", { name: "Remove filter: Status Failed" })).toBeVisible();
    options.pop();
    await page.reload();
    // The plugin's order shows that its entries are there.
    await expect.poll(() => readWorkspaceTitles(page), { timeout: 4000 }).toEqual(["high-ws", "mid-ws", "low-ws"]);
  });
});
