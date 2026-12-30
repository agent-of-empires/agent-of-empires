// The shared sidebar view (#5896): one grouping and one sort every Client shows, the Daemon's to keep. The view
// payloads, poll adoption and the order arithmetic are unit-tested in src/hooks/__tests__/useSidebarModel.test.tsx;
// these cover the browser-only parts: dragging and polling.

import { test, expect, pressShortcut, waitForResponseBody } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { installSidebarMocks, workspaceId, type MockSessionInput } from "./helpers/sidebarMocks";
import { dragRow, openMobileSidebar, readVisibleSessionTitles } from "./helpers/sidebar";
import { sessionResponse } from "./helpers/sessions";
import { iPhone13 } from "./helpers/viewports";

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

  test("an Idle push ranks by the Daemon's stamp, not the browser's clock", async ({ page }) => {
    // The browser clock runs behind the Daemon's, whose stamp of B's access is after the browser's now.
    await page.clock.setFixedTime("2026-01-01T11:58:00Z");
    let stream: import("@playwright/test").WebSocketRoute | undefined;
    await page.routeWebSocket(/\/api\/sessions\/status\/ws$/, (ws) => void (stream = ws));
    const handle = await installSidebarMocks(page, {
      sessions: [],
      view: { group_by: "project", sort: "last_activity" },
    });
    // Older than both stamps, so it never decides the order.
    const row = (id: string, accessed: string, status: string) =>
      sessionResponse({
        id,
        title: id,
        project_path: `/tmp/${id}`,
        branch: "main",
        created_at: "2025-01-01T00:00:00Z",
        last_accessed_at: accessed,
        status,
      });
    await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
      r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: {
          sessions: [row("A", "2026-01-01T11:59:00Z", "Running"), row("B", "2026-01-01T11:59:30Z", "Idle")],
          workspace_ordering: [],
          sidebar_view: handle.view,
        },
      }),
    );
    await page.goto("/");
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["A", "B"]);
    const glyph = page.getByTestId("sidebar-session-row").first().getByTestId("sidebar-status-glyph");
    const running = await glyph.innerHTML();
    const IDLE_AT = "2026-01-01T12:00:00Z";
    const frame = {
      kind: "status",
      id: "A",
      status: "Idle",
      last_idle_at: IDLE_AT,
      epoch: "mock-runtime",
      revision: "2",
    };
    stream!.send(JSON.stringify(frame));
    // A, now Idle, outranks B only by the Daemon's stamp: the browser's would put it at 11:58.
    await expect.poll(() => glyph.innerHTML()).not.toBe(running);
    expect(await readVisibleSessionTitles(page)).toEqual(["A", "B"]);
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
      await expect(menu.getByRole("menuitem", { name: "+ Add project…" })).toHaveCount(0);
      await page.keyboard.press("Escape");
      await expect(menu).toHaveCount(0);
      await pressShortcut(page, "ControlOrMeta+k");
      const palette = page.getByRole("dialog", { name: "Command palette" });
      await expect(palette.getByRole("option", { name: "Go to dashboard" })).toBeVisible();
      await expect(palette.getByRole("option", { name: "Add project", exact: true })).toHaveCount(0);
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
});

test("registers the first project from the palette, with the same form available under New group", async ({ page }) => {
test("the first Project is added from List options, which gets focus back", async ({ page }) => {
  const project = { path: "/tmp/repo", name: "repo", scope: "global" };
  let registered = false;
  await page.route(/\/api\/projects(?:\?.*)?$/, (route) => {
    if (route.request().method() === "GET") return route.fulfill({ json: registered ? [project] : [] });
    expect(route.request().postDataJSON()).toMatchObject({ path: project.path, scope: "global", profile: "default" });
    registered = true;
    return route.fulfill({ status: 201, json: project });
  });
  await open(page, { sessions: [] });
  await waitForResponseBody(page, "/api/projects");
  const section = page.getByTestId("sidebar-projects-section");
  await expect(section).toHaveCount(0);

  const toggle = page.locator(TOGGLE);
  await toggle.press("Enter");
  const menu = page.getByRole("menu", { name: "List options" });
  await menu.getByRole("menuitem", { name: "+ New group…" }).press("ArrowDown");
  await expect(menu.getByRole("menuitem", { name: "+ Add project…" })).toBeFocused();
  await page.keyboard.press("Enter");
  await toggle.click();
  await page.getByRole("menuitem", { name: "+ Add project…" }).click();
  const dialog = page.getByRole("dialog", { name: "Add project" });
  const path = dialog.getByRole("textbox", { name: "Path" });
  await expect(path).toBeFocused();
  await expect(menu).toHaveCount(0);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(toggle).toBeFocused();

  await pressShortcut(page, "ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  const actions = palette.getByRole("group", { name: "Actions", exact: true });
  const add = actions.getByRole("option", { name: "Add project", exact: true });
  await expect(add).toBeVisible();
  const titles = await actions.getByRole("option").allTextContents();
  expect(titles[titles.findIndex((title) => title.startsWith("New scratch session")) + 1]).toBe("Add project");
  const search = palette.getByRole("combobox");
  await expect(search).toBeFocused();
  await search.fill("add project");
  await expect(add).toHaveAttribute("aria-selected", "true");
  await search.press("Enter");
  await expect(palette).toHaveCount(0);
  await expect(path).toBeFocused();
  await path.fill(project.path);
  await dialog.getByRole("textbox", { name: "Path" }).fill(project.path);
  await dialog.getByRole("button", { name: "Add", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(toggle).toBeFocused();
  await expect(section.getByTestId("sidebar-projects-add")).toBeVisible();
  await section.getByTestId("sidebar-projects-toggle").click();
  await expect(section.getByTestId("sidebar-project-row")).toContainText(project.name);
});

test("the palette cannot replace an open project edit draft", async ({ page }) => {
  await page.route(/\/api\/projects(?:\?.*)?$/, (route) =>
    route.fulfill({ json: [{ path: "/tmp/saved", name: "saved", scope: "global" }] }),
  );
  await open(page, { sessions: [] });
  await page.getByTestId("sidebar-projects-toggle").click();
  await page.getByTestId("sidebar-project-row").click({ button: "right" });
  await page.getByTestId("sidebar-project-context-menu-edit").click();
  const edit = page.getByRole("dialog", { name: "Edit project 'saved'" });
  await edit.getByRole("button", { name: "More options for new sessions in this project" }).click();
  const branch = edit.getByPlaceholder("Global default, then the repo's");
  await branch.fill("draft-branch");

  await pressShortcut(page, "ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await expect(palette.getByRole("combobox")).toBeFocused();
  await expect(palette.getByRole("option", { name: "Add project", exact: true })).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);
  await expect(branch).toHaveValue("draft-branch");
});

test("the palette leaves project registration out over another dialog's draft", async ({ page }) => {
  await open(page);
  await page.locator(TOGGLE).click();
  await page.getByRole("menuitem", { name: "+ New group…" }).click();
  await expect(page.getByTestId("new-group-name")).toBeFocused();
  await pressShortcut(page, "ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await expect(palette.getByRole("combobox")).toBeFocused();
  await expect(palette.getByRole("option", { name: "Add project", exact: true })).toHaveCount(0);
});

test("an open project draft outlives a disconnect and a profile switch, and saves only when both are back", async ({
  page,
}) => {
  let profile = "default";
  let epoch = "mock-runtime";
  let down = false;
  await open(page, { sessions: [] });
  // Registered after the sidebar mocks, whose own answers they replace.
  await page.route("**/api/about", (route) => route.fulfill({ json: { read_only: false, profile } }));
  await page.route(/\/api\/sessions(?:\?.*)?$/, (route) =>
    down
      ? route.fulfill({ status: 503, json: { error: "offline" } })
      : route.fulfill({
          headers: { "aoe-runtime-epoch": epoch, "aoe-runtime-revision": "1" },
          json: { sessions: [], workspace_ordering: [] },
        }),
  );
  await page.locator(TOGGLE).click();
  await page.getByRole("menuitem", { name: "+ Add project…" }).click();
  const form = page.getByRole("dialog", { name: "Add project" });
  const path = form.getByRole("textbox", { name: "Path" });
  const save = form.getByRole("button", { name: "Add", exact: true });
  await path.fill("/tmp/draft");
  await expect(save).toBeEnabled();

  down = true;
  await expect(form.getByRole("status")).toContainText("Disconnected", { timeout: 10_000 });
  await expect(save).toBeDisabled();

  [down, profile, epoch] = [false, "other", "second"];
  await expect(form.getByRole("status")).toContainText('back on "default"', { timeout: 10_000 });
  await expect(save).toBeDisabled();

  [profile, epoch] = ["default", "third"];
  await expect(save).toBeEnabled({ timeout: 10_000 });
  await expect(path).toHaveValue("/tmp/draft");
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("adding a project from the drawer focuses the dialog, not a text field", async ({ page }) => {
    await installSidebarMocks(page, { sessions });
    await page.goto("/");
    await openMobileSidebar(page);
    const toggle = page.locator(TOGGLE);
    await toggle.tap();
    await page.getByRole("menuitem", { name: "+ Add project…" }).tap();
    const dialog = page.getByRole("dialog", { name: "Add project" });
    await expect(dialog).toBeFocused();
    await dialog.getByRole("button", { name: "Cancel" }).tap();
    await expect(toggle).toBeFocused();

    const search = page.getByTestId("sidebar-search-pill");
    await search.tap();
    await page.getByRole("option", { name: "Add project", exact: true }).tap();
    await expect(dialog).toBeFocused();
    await dialog.getByRole("button", { name: "Cancel" }).tap();
    await expect(search).toBeFocused();
  });
});

test("losing the daemon hides project registration in the open palette and the sidebar", async ({ page }) => {
  await page.route(/\/api\/projects(?:\?.*)?$/, (route) =>
    route.fulfill({ json: [{ path: "/tmp/saved", name: "saved", scope: "global" }] }),
  );
  await open(page, { sessions: [] });
  const plus = page.getByTestId("sidebar-projects-add");
  await expect(plus).toBeVisible();
  await pressShortcut(page, "ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  const add = palette.getByRole("option", { name: "Add project", exact: true });
  await expect(add).toBeVisible();
  await page.route(/\/api\/sessions(?:\?.*)?$/, (route) => route.fulfill({ status: 503, json: { error: "offline" } }));
  await expect(page.getByText("Daemon unreachable. Reconnecting…")).toBeVisible({ timeout: 10_000 });
  await expect(palette).toBeVisible();
  await expect(add).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);
  await expect(plus).toHaveCount(0);
  await page.locator(TOGGLE).click();
  const menu = page.getByRole("menu", { name: "List options" });
  await expect(menu).toBeVisible();
  await expect(menu.getByRole("menuitem", { name: "+ Add project…" })).toHaveCount(0);
});
