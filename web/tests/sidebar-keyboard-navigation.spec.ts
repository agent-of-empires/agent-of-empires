import { test, expect } from "./helpers/mockedTest";
import type { Locator, Page } from "@playwright/test";
import { installSidebarMocks, threeSessionsInOneRepo, type MockSessionInput } from "./helpers/sidebarMocks";

test("arrow keys move focus through the session list and Enter opens the focused session", async ({ page }) => {
  await installSidebarMocks(page, {
    sessions: threeSessionsInOneRepo(),
  });

  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");

  const rows = page.getByTestId("sidebar-session-row");
  await expect(rows).toHaveCount(3);
  await rows.nth(0).focus();
  // Headers are in the list too, so Up from the first row reaches its header.
  await page.keyboard.press("ArrowUp");
  await expect(page.locator("[data-testid='sidebar-group-header'] button[aria-expanded]")).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(rows.nth(0)).toBeFocused();

  await page.keyboard.press("ArrowDown");
  await expect(rows.nth(1)).toBeFocused();
  await expect(page).toHaveURL("/");

  await page.keyboard.press("ArrowDown");
  await expect(rows.nth(2)).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(rows.nth(2)).toBeFocused();

  await page.keyboard.press("ArrowUp");
  await expect(rows.nth(1)).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(/\/session\/s-b$/, { timeout: 5_000 });
});

// Two repos of two rows each: under Groups also two Groups, so either grouping shows two headers. Under
// Repository they stay out of Groups, which would nest a header of their own inside each repository.
const twoByTwo = (grouped: boolean): MockSessionInput[] =>
  [
    { id: "s-a1", title: "a-one", project_path: "/tmp/repo-a", branch: "a/one", group: "g-a" },
    { id: "s-a2", title: "a-two", project_path: "/tmp/repo-a", branch: "a/two", group: "g-a" },
    { id: "s-b1", title: "b-one", project_path: "/tmp/repo-b", branch: "b/one", group: "g-b" },
    { id: "s-b2", title: "b-two", project_path: "/tmp/repo-b", branch: "b/two", group: "g-b" },
  ].map((s) => (grouped ? s : { ...s, group: undefined }));

for (const [groupBy, compact] of [
  ["project", false],
  ["group", false],
  ["project", true],
] as const) {
  test(`headers are one tab stop each and share the arrow keys with rows (${groupBy}${compact ? ", compact" : ""})`, async ({
    page,
  }) => {
    await installSidebarMocks(page, {
      sessions: twoByTwo(groupBy === "group"),
      // Headers never moved sit newest first; listing them keeps repo-a on top.
      repositoryOrder: ["/tmp/repo-a", "/tmp/repo-b"],
      view: { group_by: groupBy, sort: "custom" },
    });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    if (compact) {
      await page.getByRole("separator", { name: "Resize sidebar" }).focus();
      await page.keyboard.press("Home");
      await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toHaveAttribute("data-compact", "true");
    }
    const headers = page.getByTestId("sidebar-group-header");
    await expect(headers).toHaveCount(2);
    const toggle = (i: number): Locator => headers.nth(i).locator("button[aria-expanded]");
    const press = async (key: string, focused: Locator) => {
      await page.keyboard.press(key);
      await expect(focused, key).toBeFocused();
    };

    // One stop per header: Shift+Tab from its first row goes "+" (absent in compact), then the header button, then out.
    const controlled = await toggle(0).getAttribute("aria-controls");
    const firstRow = page.locator(`[id="${controlled}"] [data-testid="sidebar-session-row"]`).first();
    await expect(firstRow).toBeVisible();
    await firstRow.focus();
    if (!compact) await press("Shift+Tab", headers.nth(0).getByRole("button", { name: /New session in/ }));
    await press("Shift+Tab", toggle(0));
    await page.keyboard.press("Shift+Tab");
    expect(await headers.nth(0).evaluate((h) => h.contains(document.activeElement))).toBe(false);

    // Enter and Space toggle.
    await toggle(0).focus();
    await page.keyboard.press("Enter");
    await expect(toggle(0)).toHaveAttribute("aria-expanded", "false");
    await page.keyboard.press(" ");
    await expect(toggle(0)).toHaveAttribute("aria-expanded", "true");

    // A modifier leaves the arrows to the browser and other shortcuts. (Not Left or Right: Alt+Left is Back.)
    for (const modifier of ["Alt", "Control", "Meta", "Shift"]) await press(`${modifier}+ArrowDown`, toggle(0));

    // Down walks header, row, row, next header; Left on a row returns to its header.
    const rowsOf = async (i: number) =>
      page.locator(`[id="${await toggle(i).getAttribute("aria-controls")}"] [data-testid="sidebar-session-row"]`);
    const first = await rowsOf(0);
    const second = await rowsOf(1);
    await press("ArrowDown", first.nth(0));
    await press("ArrowDown", first.nth(1));
    await press("ArrowDown", toggle(1));
    await press("ArrowDown", second.nth(0));
    await press("ArrowLeft", toggle(1));

    // Left collapses, Right expands, Right again enters the rows.
    await page.keyboard.press("ArrowLeft");
    await expect(toggle(1)).toHaveAttribute("aria-expanded", "false");
    await page.keyboard.press("ArrowRight");
    await expect(toggle(1)).toHaveAttribute("aria-expanded", "true");
    await press("ArrowRight", second.nth(0));

    // A collapsed Group's rows are skipped.
    await toggle(0).focus();
    await page.keyboard.press("ArrowLeft");
    await expect(toggle(0)).toHaveAttribute("aria-expanded", "false");
    await press("ArrowDown", toggle(1));
    await press("ArrowUp", toggle(0));

    // Shift+F10 opens the menu with focus on its first item; Escape closes it and focus returns to the header button.
    await expect(toggle(0)).toHaveAttribute("aria-keyshortcuts", "Shift+F10");
    await page.keyboard.press("Shift+F10");
    const menu = page.getByTestId("sidebar-group-context-menu");
    await expect(menu).toBeVisible();
    await expect(menu.getByRole("button").first()).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
    await expect(toggle(0)).toBeFocused();
  });
}

/** Tabs to `control` inside an open menu, dialog or panel and presses Enter. */
async function tabTo(page: Page, control: Locator) {
  await expect(async () => {
    await page.keyboard.press("Tab");
    await expect(control).toBeFocused({ timeout: 50 });
  }).toPass({ intervals: [0], timeout: 10_000 });
  await page.keyboard.press("Enter");
}

test("hiding, unhiding and pinning a Session from the keyboard keeps focus in the sidebar", async ({ page }) => {
  const [only] = threeSessionsInOneRepo();
  await installSidebarMocks(page, { sessions: [only!], view: { group_by: "group", sort: "custom" } });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");

  const row = page.getByTestId("sidebar-session-row");
  const section = page.getByTestId("sidebar-hidden-section");
  const hiddenToggle = page.getByTestId("sidebar-hidden-toggle");
  const menu = page.getByTestId("sidebar-context-menu");
  // The menu opens on Pin; Hide and Unhide are under More.
  const pick = async (item: "hide" | "pin") => {
    await page.keyboard.press("Shift+F10");
    await expect(page.getByTestId("sidebar-context-menu-pin")).toBeFocused();
    if (item === "pin") await page.keyboard.press("Enter");
    else for (const step of ["more", "hide"]) await tabTo(page, page.getByTestId(`sidebar-context-menu-${step}`));
    await expect(menu).toHaveCount(0);
  };
  const intoHidden = async () => {
    await page.keyboard.press("ArrowRight");
    await expect(hiddenToggle).toHaveAttribute("aria-expanded", "true");
    await page.keyboard.press("ArrowRight");
    await expect(section.getByTestId("sidebar-session-row")).toBeFocused();
  };

  // The only row of a headerless Ungrouped moves into the folded section.
  await row.focus();
  await pick("hide");
  await expect(hiddenToggle).toBeFocused();

  // The section goes with its last row, so focus follows the row back.
  await intoHidden();
  await pick("hide");
  await expect(section).toHaveCount(0);
  await expect(row).toBeFocused();

  // A pin takes the row out too, and its menu with it.
  await pick("hide");
  await expect(row).toHaveCount(1);
  await expect(section.getByTestId("sidebar-session-row")).toHaveCount(1);
  await expect(hiddenToggle).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await pick("pin");
  await expect(section).toHaveCount(0);
  await expect(row).toBeFocused();
});

test("archiving, snoozing, trashing and restoring a Session from the keyboard keeps focus", async ({ page }) => {
  const [only, trashed, hidden] = threeSessionsInOneRepo();
  only!.fields = { cleanup_defaults: { delete_to_trash: true } };
  trashed!.fields = { trashed_at: "2026-01-01T00:00:00Z" };
  // The folded Hidden section sits between the list and the others, and must not catch the focus on its way.
  hidden!.fields = { hidden: true, hidden_at: "2026-01-01T00:00:00Z" };
  await installSidebarMocks(page, {
    sessions: [only!, trashed!, hidden!],
    view: { group_by: "group", sort: "custom" },
  });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");

  const row = page.getByTestId("sidebar-session-row");
  const sunkToggle = page.getByTestId("sidebar-sunk-toggle");
  const sunkRow = page.getByTestId("sidebar-sunk-section").getByTestId("sidebar-session-row");
  const trashToggle = page.getByTestId("sidebar-trash-toggle");
  const pick = async (item: string) => {
    await page.keyboard.press("Shift+F10");
    await expect(page.getByTestId("sidebar-context-menu").locator(":focus")).toHaveCount(1);
    const choice = page.getByTestId(`sidebar-context-menu-${item}`);
    if (await choice.evaluate((el) => el === document.activeElement)) await page.keyboard.press("Enter");
    else await tabTo(page, choice);
  };

  // Each way out empties the list, so focus follows the row to its section, and back with it.
  await row.focus();
  await pick("archive");
  await expect(sunkToggle).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await expect(sunkToggle).toHaveAttribute("aria-expanded", "true");
  await page.keyboard.press("ArrowRight");
  await expect(sunkRow).toBeFocused();
  await pick("archive");
  await expect(sunkToggle).toHaveCount(0);
  await expect(row).toBeFocused();

  // Each action has to keep focus by itself, not through the watch that the one before left on its target.
  await page.reload();
  await row.focus();
  await pick("snooze");
  await tabTo(page, page.getByTestId("snooze-modal-cancel"));
  await expect(row).toBeFocused();
  await pick("snooze");
  await tabTo(page, page.getByTestId("snooze-modal-preset-60"));
  await expect(sunkToggle).toBeFocused();
  await page.reload();
  if ((await sunkToggle.getAttribute("aria-expanded")) === "false") await sunkToggle.click();
  await sunkRow.focus();
  await pick("unsnooze");
  await expect(sunkToggle).toHaveCount(0);
  await expect(row).toBeFocused();

  await page.reload();
  await row.focus();
  await pick("delete");
  await expect(page.getByTestId("delete-session-confirm")).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(row).toHaveCount(0);
  await expect(trashToggle).toBeFocused();
  await page.keyboard.press("Enter");
  const restore = page.getByTestId("sidebar-trash-restore");
  await expect(restore).toHaveCount(2);
  await page.getByTestId("sidebar-trash-row").first().click({ button: "right" });
  await tabTo(page, page.getByTestId("sidebar-trash-context-menu-restore"));
  await expect(restore).toHaveCount(1);
  await expect(restore).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(trashToggle).toHaveCount(0);
  await expect(row.first()).toBeFocused();
});

test("archiving several selected Sessions from the keyboard moves focus to the row that stays", async ({ page }) => {
  await installSidebarMocks(page, { sessions: threeSessionsInOneRepo(), view: { group_by: "group", sort: "custom" } });
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
  const rows = page.getByTestId("sidebar-session-row");
  const last = (await rows.nth(2).getAttribute("href"))!;
  await rows.nth(0).click({ modifiers: ["ControlOrMeta"] });
  await rows.nth(1).click({ modifiers: ["ControlOrMeta"] });
  await rows.nth(0).focus();
  await page.keyboard.press("Shift+F10");
  await tabTo(page, page.getByTestId("sidebar-context-menu-bulk-archive"));
  await expect(rows).toHaveCount(1);
  await expect(rows).toHaveAttribute("href", last);
  await expect(rows).toBeFocused();
});

test("restoring, archiving and snoozing with the mouse don't move focus to another control", async ({ page }) => {
  const [alone, ...trashed] = threeSessionsInOneRepo();
  alone!.group = "a";
  for (const s of trashed) Object.assign(s, { group: "b", fields: { trashed_at: "2026-01-01T00:00:00Z" } });
  await installSidebarMocks(page, { sessions: [alone!, ...trashed], view: { group_by: "group", sort: "custom" } });
  page.on("dialog", (dialog) => dialog.accept());
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
  const rows = page.getByTestId("sidebar-session-row");
  const click = (testId: string) => page.getByTestId(testId).first().click();
  // Focus moves in the same step as the row leaves, so the count settles it.
  const expectNoFocus = async (left: Locator, count: number) => {
    await expect(left).toHaveCount(count);
    await expect(page.locator(":focus")).toHaveCount(0);
  };

  const restore = page.getByTestId("sidebar-trash-restore");
  await click("sidebar-trash-toggle");
  await restore.first().click();
  await expectNoFocus(restore, 1);
  await page.getByTestId("sidebar-trash-row").click({ button: "right" });
  await click("sidebar-trash-context-menu-restore");
  await expectNoFocus(restore, 0);

  await expect(rows).toHaveCount(3);
  await page.getByTestId("sidebar-group-header").first().click({ button: "right" });
  await click("sidebar-group-context-menu-archive-all");
  await expectNoFocus(rows, 2);
  await rows.first().click({ button: "right" });
  await click("sidebar-context-menu-snooze");
  await click("snooze-modal-preset-60");
  await expectNoFocus(rows, 1);
});
