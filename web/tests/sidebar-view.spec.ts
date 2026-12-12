// The shared sidebar view (#5896): one grouping and one sort every Client shows, the Daemon's to keep. The view
// payloads, poll adoption and the order arithmetic are unit-tested in src/hooks/__tests__/useSidebarModel.test.tsx;
// these cover the browser-only parts: dragging and polling.

import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { installSidebarMocks, workspaceId, type MockSessionInput } from "./helpers/sidebarMocks";
import { dragRow, openMobileSidebar, readVisibleSessionTitles } from "./helpers/sidebar";

const TOGGLE = "[data-testid='sidebar-view-toggle']";
const WRAPPERS = "[aria-roledescription='Press and hold to reorder']";

const sessions: MockSessionInput[] = [
  { id: "s-z", title: "zulu", project_path: "/tmp/repo-b", branch: "feat/z" },
  { id: "s-a", title: "alpha", project_path: "/tmp/repo-b", branch: "feat/a" },
  { id: "s-m", title: "mike", project_path: "/tmp/repo-a", branch: "feat/m" },
];

/** The List options trigger marks the shared grouping and sort it shows. */
async function expectView(page: Page, groupBy: string, sort: string, timeout?: number) {
  await expect(page.locator(TOGGLE)).toHaveAttribute("data-group-by", groupBy, { timeout });
  await expect(page.locator(TOGGLE)).toHaveAttribute("data-sort", sort, { timeout });
}

async function open(page: Page, opts: Partial<Parameters<typeof installSidebarMocks>[1]> = {}) {
  const handle = await installSidebarMocks(page, {
    sessions,
    repositoryOrder: ["/tmp/repo-b", "/tmp/repo-a"],
    persistPutOrdering: true,
    ...opts,
  });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
  return handle;
}

test.describe("shared sidebar view (#5896)", () => {
  test("a drag under Name switches to Custom from the order on screen, so only the dragged row moves", async ({
    page,
  }) => {
    const handle = await open(page, { view: { group_by: "project", sort: "name" } });
    await expectView(page, "project", "name");
    // Headers and rows A to Z.
    await expect.poll(() => readVisibleSessionTitles(page), { timeout: 8_000 }).toEqual(["mike", "alpha", "zulu"]);
    // Rows stay draggable and nothing asks to switch first.
    await expect(page.locator(WRAPPERS)).toHaveCount(3);
    await expect(page.getByText(/Switch to Custom/)).toHaveCount(0);

    const wrappers = page.locator(WRAPPERS);
    await dragRow(page, wrappers.nth(2), wrappers.nth(1));

    // Conditioned on the sort the drag began under, so a peer's later pick wins.
    await expect.poll(() => handle.viewPatches).toEqual([{ sort: "custom", base_sort: "name" }]);
    expect(handle.puts).toEqual([
      {
        order: [sessions[2]!, sessions[0]!, sessions[1]!].map(workspaceId),
        repositories: ["/tmp/repo-a", "/tmp/repo-b"],
      },
    ]);
    await expectView(page, "project", "custom");
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["mike", "zulu", "alpha"]);
    // Reloading reads the same order back from the Daemon.
    await page.reload();
    await expect(page.locator(TOGGLE)).toHaveAttribute("data-sort", "custom");
    await expect.poll(() => readVisibleSessionTitles(page), { timeout: 8_000 }).toEqual(["mike", "zulu", "alpha"]);
  });

  test("Last activity orders by latest use where Newest first orders by creation, and survives a reload", async ({
    page,
  }) => {
    const used: MockSessionInput[] = [
      {
        id: "s-z",
        title: "zulu",
        project_path: "/tmp/repo-c",
        branch: "feat/z",
        created_at: "2025-01-01T00:00:00Z",
        fields: { last_accessed_at: "2025-06-01T00:00:00Z" },
      },
      {
        id: "s-a",
        title: "alpha",
        project_path: "/tmp/repo-b",
        branch: "feat/a",
        created_at: "2025-02-01T00:00:00Z",
        fields: { last_accessed_at: "2025-05-01T00:00:00Z" },
      },
      { id: "s-m", title: "mike", project_path: "/tmp/repo-a", branch: "feat/m", created_at: "2025-03-01T00:00:00Z" },
      { id: "s-y", title: "yankee", project_path: "/tmp/repo-c", branch: "feat/y", created_at: "2025-04-01T00:00:00Z" },
    ];
    const handle = await open(page, { sessions: used, repositoryOrder: [] });
    await expectView(page, "project", "custom");

    await page.locator(TOGGLE).click();
    await page.getByTestId("sidebar-view-sort-last_activity").click();
    await expect.poll(() => handle.viewPatches).toEqual([{ sort: "last_activity" }]);
    await expectView(page, "project", "last_activity");
    await expect(page.locator(TOGGLE)).toHaveAccessibleName("List options: by repository, by last activity");
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["zulu", "yankee", "alpha", "mike"]);

    await page.locator(TOGGLE).click();
    await page.getByTestId("sidebar-view-sort-newest").click();
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["yankee", "zulu", "mike", "alpha"]);

    await page.locator(TOGGLE).click();
    await page.getByTestId("sidebar-view-sort-last_activity").click();
    await expect
      .poll(() => handle.viewPatches)
      .toEqual([{ sort: "last_activity" }, { sort: "newest" }, { sort: "last_activity" }]);
    await page.reload();
    await expectView(page, "project", "last_activity", 8_000);
    await expect
      .poll(() => readVisibleSessionTitles(page), { timeout: 8_000 })
      .toEqual(["zulu", "yankee", "alpha", "mike"]);
  });

  test("Last activity puts a waiting session above a running one above an idle recently used one", async ({ page }) => {
    const sessions: MockSessionInput[] = [
      {
        id: "s-i",
        title: "idle-used",
        project_path: "/tmp/repo-a",
        branch: "feat/i",
        created_at: "2025-03-01T00:00:00Z",
        fields: { last_accessed_at: "2025-06-01T00:00:00Z" },
      },
      {
        id: "s-r",
        title: "running",
        project_path: "/tmp/repo-b",
        branch: "feat/r",
        created_at: "2024-01-01T00:00:00Z",
        fields: { status: "Running" },
      },
      {
        id: "s-w",
        title: "waiting",
        project_path: "/tmp/repo-c",
        branch: "feat/w",
        created_at: "2023-01-01T00:00:00Z",
        fields: { status: "Waiting" },
      },
    ];
    await open(page, { sessions, view: { group_by: "project", sort: "last_activity" }, repositoryOrder: [] });
    await expectView(page, "project", "last_activity");
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["waiting", "running", "idle-used"]);
  });

  test("another Client's pick shows up on the next poll, without a reload", async ({ page }) => {
    const handle = await open(page);
    await expectView(page, "project", "custom");
    await expect.poll(() => readVisibleSessionTitles(page), { timeout: 8_000 }).toEqual(["zulu", "alpha", "mike"]);
    handle.view = { group_by: "group", sort: "name" };
    await expectView(page, "group", "name", 8_000);
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["alpha", "mike", "zulu"]);
    expect(handle.viewPatches).toEqual([]);
  });

  test("another Client's change says why the list moved, and this dashboard's own change says nothing", async ({
    page,
  }) => {
    const handle = await open(page);
    await expect.poll(() => readVisibleSessionTitles(page), { timeout: 8_000 }).toEqual(["zulu", "alpha", "mike"]);
    handle.view = { group_by: "project", sort: "name", changed_by: "tui" };
    await expect(page.getByText("Sort changed in the TUI")).toBeVisible({ timeout: 8_000 });
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["mike", "alpha", "zulu"]);

    await page.locator(TOGGLE).click();
    await page.getByTestId("sidebar-view-group-group").click();
    await expect.poll(() => handle.viewPatches).toEqual([{ group_by: "group" }]);
    expect(handle.viewClients).toEqual(["web"]);
    await expectView(page, "group", "name");
    await expect(page.getByText(/Grouping changed/)).toHaveCount(0);
  });

  test("the list options button names the view, stays neutral while open, and the heading stays Sessions", async ({
    page,
  }) => {
    await open(page);
    const toggle = page.locator(TOGGLE);
    await expect(toggle).toHaveAccessibleName("List options: by repository, in custom order");
    await toggle.click();
    await page.getByTestId("sidebar-view-group-group").click();
    await toggle.click();
    await page.getByTestId("sidebar-view-sort-name").click();
    await expect(toggle).toHaveAccessibleName("List options: grouped, sorted by name");
    await expect(page.getByTestId("sidebar-axis-heading")).toHaveText("Sessions");

    await toggle.click();
    await expect(page.getByRole("menu", { name: "List options" })).toBeVisible();
    // Read once the colour transition has finished, so a mid-way blend can't stand in for the settled colour.
    await expect
      .poll(() => toggle.evaluate((el) => el.getAnimations().filter((a) => a.playState === "running").length))
      .toBe(0);
    // Compared with the brand colour as the page resolves it, so a theme change can't make it pass by accident.
    const [color, brand] = await toggle.evaluate((el) => {
      const probe = document.createElement("span");
      probe.className = "text-brand-500";
      document.body.append(probe);
      const b = getComputedStyle(probe).color;
      probe.remove();
      return [getComputedStyle(el).color, b];
    });
    expect(color).not.toBe(brand);
  });

  test("the list options tooltip wraps inside a 320px phone under a long plugin sort label", async ({ page }) => {
    const label = "Time since the last deploy to production";
    await page.route("**/api/plugins/ui-state", (r) =>
      r.fulfill({
        json: {
          entries: [
            { plugin_id: "acme.kit", slot: "sort-key", id: "by-deploy", payload: { label, column: "deploy" } },
            ...sessions.map((s, i) => ({
              plugin_id: "acme.kit",
              slot: "row-column",
              id: "deploy",
              session_id: s.id,
              payload: { text: String(i), sort_value: i },
            })),
          ],
          notifications: [],
        },
      }),
    );
    await installSidebarMocks(page, { sessions });
    await page.setViewportSize({ width: 320, height: 640 });
    await page.goto("/");
    await openMobileSidebar(page);
    const toggle = page.locator(TOGGLE);
    await toggle.click();
    await page.getByTestId("sidebar-sort-option-plugin-by-deploy").click();
    await expect(toggle).toHaveAccessibleName(`List options: by repository, sorted by ${label}`);
    await toggle.hover();
    const tooltip = page.getByRole("tooltip");
    await expect(tooltip).toHaveText(`List options: by repository, sorted by ${label}`);
    const box = await tooltip.evaluate((el) => {
      const r = el.getBoundingClientRect();
      return { left: r.left, right: r.right, overflow: el.scrollWidth - el.clientWidth };
    });
    expect(box.overflow).toBe(0);
    expect(box.left).toBeGreaterThanOrEqual(0);
    expect(box.right).toBeLessThanOrEqual(320);
  });

  test("New group ends the Group by list, past a divider, where the arrow keys reach it", async ({ page }) => {
    await open(page);
    const toggle = page.locator(TOGGLE);
    await toggle.focus();
    await page.keyboard.press("Enter");
    const menu = page.getByRole("menu", { name: "List options" });
    await expect(menu.getByRole("menuitemradio", { name: "Repository" })).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("ArrowDown");
    await expect(menu.getByRole("menuitem", { name: "+ New group…" })).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(menu).toHaveCount(0);
    await expect(toggle).toBeFocused();
  });

  for (const [name, opts, reason, canCreate] of [
    ["read-only", { readOnly: true }, "This Daemon is read-only.", false],
    ["CityHall", { cityhall: true }, "Managed by CityHall.", true],
  ] as const) {
    test(`a ${name} viewer lands on the current choice, hears why it is locked, and cannot pick`, async ({ page }) => {
      const handle = await open(page, opts);
      const toggle = page.locator(TOGGLE);
      await toggle.focus();
      await page.keyboard.press("Enter");
      const menu = page.getByRole("menu", { name: "List options" });
      await expect(menu).toHaveAccessibleDescription(reason);
      const current = menu.getByRole("menuitemradio", { name: "Repository" });
      await expect(current).toBeFocused();
      await expect(current).toBeChecked();
      for (const item of await menu.getByRole("menuitemradio").all()) {
        await expect(item).toBeDisabled();
        await expect(item).toHaveAccessibleDescription(reason);
      }
      // The arrow keys walk the locked choices rather than skipping them.
      await page.keyboard.press("ArrowDown");
      const groups = menu.getByRole("menuitemradio", { name: "Groups" });
      await expect(groups).toBeFocused();
      await page.keyboard.press("Enter");
      await groups.click({ force: true });
      await expect(menu).toBeVisible();
      await expect(current).toBeChecked();
      const newGroup = menu.getByRole("menuitem", { name: "+ New group…" });
      await page.keyboard.press("ArrowDown");
      await expect(newGroup).toBeFocused();
      if (canCreate) await expect(newGroup).toBeEnabled();
      else {
        await expect(newGroup).toBeDisabled();
        await expect(newGroup).toHaveAccessibleDescription(reason);
      }
      expect(handle.viewPatches).toEqual([]);
    });
  }

  test("New group creates the Group with the selected Session and at least one Session", async ({ page }) => {
    const handle = await open(page);
    await page.locator("[data-testid='sidebar-session-row']", { hasText: "alpha" }).click();
    await expect(page).toHaveURL(/\/session\/s-a$/);
    await page.locator(TOGGLE).click();
    await page.getByRole("menuitem", { name: "+ New group…" }).click();
    const dialog = page.getByRole("dialog", { name: "New group" });
    await expect(dialog.getByRole("checkbox", { name: "alpha" })).toBeChecked();
    await expect(dialog.getByRole("checkbox", { name: "zulu" })).not.toBeChecked();
    await dialog.getByRole("checkbox", { name: "alpha" }).uncheck();
    await dialog.getByLabel("Group name").fill("ops");
    await dialog.getByRole("button", { name: "Create" }).click();
    await expect(dialog.getByRole("alert")).toHaveText("Pick at least one session.");
    expect(handle.groupCreates).toEqual([]);
    await dialog.getByRole("checkbox", { name: "mike" }).check();
    await dialog.getByLabel("Group name").press("Enter");
    await expect(dialog).toHaveCount(0);
    expect(handle.groupCreates).toEqual([{ profile: "default", path: "ops", sessions: ["s-m"] }]);
    await page.locator(TOGGLE).click();
    await page.getByTestId("sidebar-view-group-group").click();
    await expect(page.getByTestId("sidebar-group-header").filter({ hasText: "ops" })).toBeVisible({ timeout: 8_000 });
  });

  test("the sidebar toggle counts who needs you only while the sidebar is hidden", async ({ page }) => {
    await open(page, {
      sessions: [
        { ...sessions[0]!, fields: { status: "Waiting" } },
        { ...sessions[1]!, fields: { status: "Error" } },
        sessions[2]!,
      ],
    });
    await expect.poll(() => readVisibleSessionTitles(page), { timeout: 8_000 }).toHaveLength(3);
    const badge = page.getByTestId("topbar-needs-you-badge");
    await expect(badge).toHaveCount(0);
    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    await expect(badge).toHaveText("2");
    await expect(page.getByRole("button", { name: "Toggle sidebar, 2 need you" })).toBeVisible();
  });
});
