// The shared sidebar view (#5896): one grouping and one sort every Client shows, the Daemon's to keep. The view
// payloads, poll adoption and the order arithmetic are unit-tested in src/hooks/__tests__/useSidebarModel.test.tsx;
// these cover the browser-only parts: dragging and polling.

import { test, expect, pressShortcut } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { installSidebarMocks, workspaceId, type MockSessionInput } from "./helpers/sidebarMocks";
import { dragRow, openMobileSidebar, readVisibleSessionTitles } from "./helpers/sidebar";
import { sessionResponse } from "./helpers/sessions";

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

  test("List options stays inside the window at the narrowest sidebar (#7924)", async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("aoe-sidebar-width", "200"));
    await open(page);
    await page.locator(TOGGLE).click();
    const menu = page.getByTestId("sidebar-view-menu");
    const box = (await menu.boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(8);
    // Nothing beside the sidebar clips or covers it: the scroll box, the resize handle or the main pane.
    const covered = await menu.evaluate((m, b) => {
      const xs = Array.from({ length: Math.floor(b.width / 4) }, (_, i) => b.x + 2 + i * 4);
      return xs.filter((x) => !m.contains(document.elementFromPoint(x, b.y + 8)));
    }, box);
    expect(covered).toEqual([]);
  });

  test("List options scrolls inside a window too short for it", async ({ page }) => {
    await open(page);
    await page.setViewportSize({ width: 1280, height: 360 });
    await page.locator(TOGGLE).click();
    const menu = page.getByTestId("sidebar-view-menu");
    const box = (await menu.boundingBox())!;
    expect(box.y + box.height).toBeLessThanOrEqual(352);
    expect(await menu.evaluate((m) => m.scrollHeight > m.clientHeight)).toBe(true);
    await page.keyboard.press("End");
    await expect(menu.locator(":focus")).toBeInViewport({ ratio: 1 });
  });

  test("List options keeps room to scroll when its button is near the bottom of the window", async ({ page }) => {
    await open(page);
    const toggle = page.locator(TOGGLE);
    await expect(toggle).toBeVisible();
    const before = (await toggle.boundingBox())!;
    await page.setViewportSize({ width: 1280, height: Math.ceil(before.y + before.height) + 48 });
    await expect(toggle).toBeVisible();
    const trigger = (await toggle.boundingBox())!;
    const view = page.viewportSize()!;
    expect(view.height - (trigger.y + trigger.height)).toBeLessThan(80);
    await toggle.click();
    const menu = page.getByTestId("sidebar-view-menu");
    await expect(menu).toBeVisible();
    const box = (await menu.boundingBox())!;
    expect(box.y).toBeGreaterThanOrEqual(0);
    expect(box.y + box.height).toBeLessThanOrEqual(view.height);
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(view.width);
    await page.keyboard.press("End");
    const last = menu.getByTestId("sidebar-filter-toggle");
    await expect(last).toBeFocused();
    await expect(last).toBeInViewport({ ratio: 1 });
  });

  test("a second click on List options closes it without changing grouping", async ({ page }) => {
    const handle = await open(page);
    const toggle = page.locator(TOGGLE);
    const before = (await toggle.boundingBox())!;
    await page.setViewportSize({ width: 1280, height: Math.ceil(before.y + before.height) + 48 });
    const trigger = (await toggle.boundingBox())!;
    const x = trigger.x + trigger.width / 2;
    const y = trigger.y + trigger.height / 2;
    await page.mouse.click(x, y);
    const menu = page.getByTestId("sidebar-view-menu");
    await expect(menu).toBeVisible();
    await page.mouse.click(x, y);
    await expect(menu).toBeHidden();
    expect(handle.viewPatches).toEqual([]);
    await expectView(page, "project", "custom");
  });

  test("List options closes with the sidebar it opened from", async ({ page }) => {
    await open(page);
    await page.locator(TOGGLE).click();
    const menu = page.getByTestId("sidebar-view-menu");
    await expect(menu).toBeVisible();
    await page.keyboard.press("ControlOrMeta+b");
    await expect(page.locator(TOGGLE)).toBeHidden();
    await expect(menu).toBeHidden();
    await expect(page.getByRole("button", { name: "Toggle sidebar" })).toBeFocused();
  });

  test("Help supersedes an open List options menu when opened with ?", async ({ page }) => {
    const handle = await open(page);
    await page.locator(TOGGLE).click();
    const menu = page.getByTestId("sidebar-view-menu");
    await expect(menu).toBeVisible();
    const groups = menu.getByTestId("sidebar-view-group-group");
    const box = (await groups.boundingBox())!;
    await pressShortcut(page, "?");
    const help = page.getByRole("dialog", { name: "Help" });
    await expect(help.getByTestId("help-symbols")).toBeVisible();
    // Clicking over the menu option hits Help's backdrop instead of changing the view.
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await expect(help).toBeHidden();
    await expect(menu).toBeHidden();
    expect(handle.viewPatches).toEqual([]);
    await expectView(page, "project", "custom");
  });

  test.describe("touch tablet", () => {
    test.use({ viewport: { width: 1024, height: 768 }, hasTouch: true });

    test("Help covers an open List options menu on a coarse pointer", async ({ page }) => {
      const handle = await open(page);
      await page.locator(TOGGLE).click();
      const menu = page.getByTestId("sidebar-view-menu");
      await expect(menu).toBeVisible();
      const groups = menu.getByTestId("sidebar-view-group-group");
      const box = (await groups.boundingBox())!;
      await pressShortcut(page, "?");
      const help = page.getByRole("dialog", { name: "Help" });
      await expect(help.getByTestId("help-symbols")).toBeVisible();
      await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
      await expect(help).toBeHidden();
      await expect(menu).toBeHidden();
      expect(handle.viewPatches).toEqual([]);
      await expectView(page, "project", "custom");
    });
  });

  test.describe("phone drawer", () => {
    test.use({ viewport: { width: 390, height: 844 }, hasTouch: true });

    test("List options caps its width at a 320px viewport with 24px root text", async ({ page }) => {
      await installSidebarMocks(page, { sessions, repositoryOrder: ["/tmp/repo-b", "/tmp/repo-a"] });
      await page.setViewportSize({ width: 320, height: 640 });
      await page.goto("/");
      await page.evaluate(() => {
        document.documentElement.style.fontSize = "24px";
      });
      await openMobileSidebar(page);
      await page.locator(TOGGLE).click();
      const menu = page.getByTestId("sidebar-view-menu");
      await expect(menu).toBeVisible();
      const box = (await menu.boundingBox())!;
      expect(box.x).toBeGreaterThanOrEqual(8);
      expect(box.x + box.width).toBeLessThanOrEqual(312);
    });

    test("List options closes with the phone drawer when checkVisibility is absent", async ({ page }) => {
      await page.addInitScript(() => {
        delete (Element.prototype as { checkVisibility?: unknown }).checkVisibility;
      });
      await installSidebarMocks(page, { sessions, repositoryOrder: ["/tmp/repo-b", "/tmp/repo-a"] });
      await page.goto("/");
      await openMobileSidebar(page);
      await page.locator(TOGGLE).click();
      const menu = page.getByTestId("sidebar-view-menu");
      await expect(menu).toBeVisible();
      await page.evaluate(() => {
        const fire = (type: string, x: number) => {
          const touch = new Touch({ identifier: 0, target: document.body, clientX: x, clientY: 400 });
          const lifted = type === "touchend";
          document.body.dispatchEvent(
            new TouchEvent(type, { bubbles: true, touches: lifted ? [] : [touch], changedTouches: [touch] }),
          );
        };
        fire("touchstart", 280);
        for (let i = 1; i <= 5; i++) fire("touchmove", 280 - i * 48);
        fire("touchend", 40);
      });
      await expect(menu).toBeHidden();
      await expect(page.locator(TOGGLE)).toBeHidden();
    });
  });

  test("List options closes when the CSS breakpoint hides the sidebar under a larger browser font", async ({
    playwright,
    baseURL,
  }) => {
    // The browser's own font size moves `48rem` media queries to 1152px; a root stylesheet size would not.
    const browser = await playwright.chromium.launch({ args: ["--blink-settings=defaultFontSize=24"] });
    try {
      const page = await browser.newPage({ baseURL, viewport: { width: 1280, height: 800 } });
      await open(page);
      await page.locator(TOGGLE).click();
      const menu = page.getByTestId("sidebar-view-menu");
      await expect(menu).toBeVisible();
      await page.setViewportSize({ width: 900, height: 800 });
      await expect(page.locator(TOGGLE)).toBeHidden();
      await expect(menu).toHaveCount(0);
    } finally {
      await browser.close();
    }
  });

  test("List options follows its button down when a banner opens above", async ({ page }) => {
    await page.route("**/api/boom", (r) => r.fulfill({ status: 500, json: {} }));
    await open(page);
    await page.locator(TOGGLE).click();
    const menu = page.getByTestId("sidebar-view-menu");
    const before = (await page.locator(TOGGLE).boundingBox())!;
    await page.evaluate(() => fetch("/api/boom").then(() => {}));
    await expect(page.getByTestId("error-line")).toBeVisible();
    await expect.poll(async () => (await page.locator(TOGGLE).boundingBox())!.y).toBeGreaterThan(before.y);
    const trigger = (await page.locator(TOGGLE).boundingBox())!;
    await expect.poll(async () => (await menu.boundingBox())!.y).toBe(trigger.y + trigger.height + 4);
  });
});
