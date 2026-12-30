import { test, expect, pressShortcut } from "./helpers/mockedTest";
import { installSidebarMocks } from "./helpers/sidebarMocks";

test.describe("Command palette", () => {
  test("enter executes selected action", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    await page.getByPlaceholder("Search actions, sessions, settings…").fill("new session");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();
  });

  test("a long title leaves room for the branch that tells two sessions apart", async ({ page }) => {
    const title = "The same long title, word for word, ".repeat(4);
    await installSidebarMocks(page, {
      sessions: ["one", "two"].map((id) => ({ id, title, project_path: "/src/widgets", branch: `branch-${id}` })),
    });
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    await page.getByPlaceholder("Search actions, sessions, settings…").fill("branch-two");
    const branch = page.getByRole("option").locator("mark", { hasText: "branch-two" });
    const cut = await branch.evaluate((mark) => {
      const right = (element: Element) => element.getBoundingClientRect().right;
      let room = Infinity;
      for (let box = mark.parentElement; box && box.role !== "dialog"; box = box.parentElement)
        room = Math.min(room, right(box));
      return right(mark) - room;
    });
    expect(cut).toBeLessThanOrEqual(0);
  });

  test("mobile: the session list's search pill opens the palette", async ({ page }) => {
    await page.setViewportSize({ width: 375, height: 812 });
    await page.goto("/");
    await page.getByTestId("topbar-menu").click();
    await expect(page.getByTestId("sidebar-search-pill")).toBeInViewport();
    await page.getByTestId("sidebar-search-pill").click();
    const search = page.getByPlaceholder("Search actions, sessions, settings…");
    // Focused, so a phone's keyboard comes up with it.
    await expect(search).toBeFocused();
    // Closing leaves nothing focused, so the keyboard goes away rather than coming back for a hidden input.
    await page.keyboard.press("Escape");
    await expect(search).toHaveCount(0);
    expect(await page.evaluate(() => document.activeElement?.hasAttribute("data-focus-primer") ?? false)).toBe(false);
  });

  test("cheat visual overlay auto-cleans and never blocks the palette", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    const search = page.getByPlaceholder("Search actions, sessions, settings…");
    await search.fill("rock on");
    await expect(page.locator('[data-testid="cheat-overlay"]')).toBeVisible();
    // Confetti lives ~2.2s; it must remove itself afterwards.
    await expect(page.locator('[data-testid="cheat-overlay"]')).toHaveCount(0, { timeout: 4000 });
    // Palette is still interactive: a normal search still filters.
    await search.fill("settings");
    await expect(page.getByRole("option", { name: /Open settings/i })).toBeVisible();
  });
});
