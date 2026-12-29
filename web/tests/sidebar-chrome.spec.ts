// Sidebar chrome: resize handle and compact rail, empty state, and the naming actions.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { installSidebarMocks, type MockSessionInput } from "./helpers/sidebarMocks";
import { dragSidebarHandle } from "./helpers/sidebar";

async function openSidebar(page: Page, sessions: MockSessionInput[]) {
  await installSidebarMocks(page, { sessions });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
}
const ROW = "[data-testid='sidebar-session-row']";

test("archived and snoozed labels retain full opacity and italic styling", async ({ page }) => {
  await openSidebar(
    page,
    ["archived", "snoozed"].map((state) => ({
      id: state,
      title: `${state}-session`,
      project_path: "/tmp/repo",
      branch: null,
      fields: {
        status: "Idle",
        idle_entered_at: null,
        unread: false,
        archived_at: state === "archived" ? "2026-01-01T00:00:00Z" : null,
        snoozed_until: state === "snoozed" ? "2099-01-01T00:00:00Z" : null,
      },
    })),
  );
  await page.getByTestId("sidebar-sunk-toggle").click();
  for (const state of ["archived", "snoozed"]) {
    const label = page.locator(ROW).getByTitle(`${state}-session`, { exact: true });
    await expect(label).toBeVisible();
    await expect(label).toHaveCSS("font-style", "italic");
    const opacity = await label.evaluate((el) => {
      let opacity = 1;
      for (let node: Element | null = el; node; node = node.parentElement) {
        opacity *= Number(getComputedStyle(node).opacity);
      }
      return opacity;
    });
    expect(opacity).toBe(1);
  }
});

test.describe("resize handle and compact rail (#2288)", () => {
  const SESSIONS = [
    { id: "s-a", title: "alpha-session", project_path: "/tmp/repo-alpha", branch: "feat/a" },
    { id: "s-b", title: "beta-session", project_path: "/tmp/repo-alpha", branch: "feat/b" },
  ];
  const panelWidth = (page: Page) => async () =>
    (await page.getByRole("navigation", { name: "Sessions sidebar" }).boundingBox())?.width ?? 0;

  test("dragging below the minimum snaps to the rail, which hides extras and an open filter, stays tappable, and persists", async ({
    page,
  }) => {
    await openSidebar(page, SESSIONS);
    const panel = page.getByRole("navigation", { name: "Sessions sidebar" });
    const width = panelWidth(page);
    await expect(panel).toBeVisible();
    await expect(page.getByTestId("sidebar-compact-toggle")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "New session in repo-alpha" })).toBeVisible();

    // The drag follows the pointer down to the 200px minimum and holds there until the snap point.
    await dragSidebarHandle(page, 230);
    await expect.poll(width).toBe(230);
    await dragSidebarHandle(page, 160);
    await expect.poll(width).toBe(200);
    await expect(panel).not.toHaveAttribute("data-compact", "true");

    await dragSidebarHandle(page, 100);
    await expect(panel).toHaveAttribute("data-compact", "true");
    await expect.poll(width).toBeLessThan(120);
    await expect(page.getByRole("button", { name: "New session in repo-alpha" })).toHaveCount(0);
    await page.getByRole("navigation", { name: "Sessions sidebar" }).getByText("alpha-session").click();
    // Wide uppercase footer labels used to spill past the rail.
    await expect.poll(() => panel.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
    // The wordmark stands down; the logo still links home.
    await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();
    await expect(page.getByText("aoe", { exact: true })).toBeHidden();

    await page.reload();
    await expect(panel).toHaveAttribute("data-compact", "true");
    await expect.poll(width).toBeLessThan(120);
    await dragSidebarHandle(page, 260);
    await expect(panel).not.toHaveAttribute("data-compact", "true");
    await expect.poll(width).toBe(260);
    await expect(page.getByRole("button", { name: "New session in repo-alpha" })).toBeVisible();

    // Entering compact hides an open filter and stops its query narrowing the list.
    await page.getByTestId("sidebar-view-toggle").click();
    await page.getByTestId("sidebar-filter-toggle").click();
    const filterInput = page.getByTestId("sidebar-filter-input");
    // "beta" matches a title only; "alpha" would also match the project name.
    await filterInput.fill("beta");
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" }).getByText("alpha-session")).toHaveCount(0);
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" }).getByText("beta-session")).toBeVisible();
    await dragSidebarHandle(page, 100);
    await expect(filterInput).toHaveCount(0);
    await expect(page.getByTestId("sidebar-view-toggle")).toHaveCount(0);
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" }).getByText("alpha-session")).toBeVisible();
    await dragSidebarHandle(page, 260);
    await expect(filterInput).toHaveValue("beta");
    await expect(page.getByRole("navigation", { name: "Sessions sidebar" }).getByText("alpha-session")).toHaveCount(0);
  });
});

test("the footer shows the server's whole name and CPU and memory inside the sidebar", async ({ page }) => {
  await installSidebarMocks(page, { sessions: [] });
  await page.route("**/api/settings", (r) =>
    r.fulfill({ json: { session: { show_diagnostics_pane: true }, web: { server_name: "office-workstation" } } }),
  );
  await page.route("**/api/system/health", (r) =>
    r.fulfill({
      json: {
        status: "critical",
        cpu_fraction: 1,
        memory_used_bytes: 8,
        memory_total_bytes: 8,
        load_average: null,
        swap_used_bytes: 0,
        swap_total_bytes: 0,
        agent_count: 12,
        proc_count: 140,
        agents: [],
      },
    }),
  );
  await page.goto("/");
  const sidebar = (await page.getByRole("navigation", { name: "Sessions sidebar" }).boundingBox())!;
  const memory = (await page.getByText("Mem 100%").boundingBox())!;
  expect(memory.x + memory.width).toBeLessThanOrEqual(sidebar.x + sidebar.width);
  const name = page.getByText("office-workstation", { exact: true });
  expect(await name.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(0);
  // Nearly enough room for the counts, which show whole or not at all.
  await dragSidebarHandle(page, 320);
  await expect(page.getByText("12 agents · 140 procs")).not.toBeInViewport();
});

test("empty sidebar shows a hint that opens the wizard, and hides it once a session exists", async ({ page }) => {
  // #1835
  await openSidebar(page, []);
  const empty = page.getByTestId("sidebar-empty-state");
  await expect(empty).toContainText("No sessions yet");
  await expect(page.locator(ROW)).toHaveCount(0);
  await empty.getByRole("button", { name: "New session" }).click();
  await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();

  await openSidebar(page, [{ id: "s-a", title: "alpha", project_path: "/tmp/repo", branch: "feature/a" }]);
  await expect(page.locator(ROW)).toHaveCount(1);
  await expect(page.getByTestId("sidebar-empty-state")).toHaveCount(0);
});

test.describe("naming actions", () => {
  const structured = (id: string, title: string, defaultName: boolean): MockSessionInput => ({
    id,
    title,
    project_path: "/tmp/repo",
    branch: null,
    fields: { view: "structured", smart_rename: defaultName ? "pending" : "inactive", default_name: defaultName },
  });

  async function openMenu(page: Page, title: string) {
    await page.locator(ROW).filter({ hasText: title }).first().click({ button: "right" });
    await expect(page.getByTestId("sidebar-context-menu")).toBeVisible();
  }

  // #2347 Auto-name now and #2808 Summarize are offered for any structured session, named or not.
  test("context menu auto-name and summarize POST their endpoints", async ({ page }) => {
    const posted: string[] = [];
    await page.route(/\/api\/sessions\/[^/]+\/(smart-rename|summarize)$/, (r) => {
      if (r.request().method() !== "POST") return r.fulfill({ status: 400 });
      posted.push(new URL(r.request().url()).pathname);
      return r.fulfill({ status: 202 });
    });
    await openSidebar(page, [structured("sess-1", "Fix login bug", false)]);
    for (const item of ["auto-name", "summarize"]) {
      await openMenu(page, "Fix login bug");
      await page.getByTestId("sidebar-context-menu-more").click();
      await page.getByTestId(`sidebar-context-menu-${item}`).click();
    }
    await expect.poll(() => posted).toEqual(["/api/sessions/sess-1/smart-rename", "/api/sessions/sess-1/summarize"]);
  });
});
