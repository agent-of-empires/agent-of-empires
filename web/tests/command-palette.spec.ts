import { test, expect, pressShortcut } from "./helpers/mockedTest";

test.describe("Command palette", () => {
  test("opens with Ctrl+K", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    const search = page.getByPlaceholder("Search actions, sessions, settings…");
    await expect(search).toBeVisible();
    // The search input must receive focus on open so the user can type
    // immediately (ported from the live shortcut-palette story).
    await expect(search).toBeFocused();
  });

  test("opens with Meta+K", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "Meta+k");
    await expect(page.getByPlaceholder("Search actions, sessions, settings…")).toBeVisible();
  });

  test("closes on Escape", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    await expect(page.getByPlaceholder("Search actions, sessions, settings…")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(page.getByPlaceholder("Search actions, sessions, settings…")).not.toBeVisible();
  });

  test("empty state on no matches", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    await page.getByPlaceholder("Search actions, sessions, settings…").fill("zzzxxqqq");
    await expect(page.getByText("No matches")).toBeVisible();
  });

  test("enter executes selected action", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    await page.getByPlaceholder("Search actions, sessions, settings…").fill("new session");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();
  });

  test("opens from within a focused input", async ({ page }) => {
    // The wizard needs a reachable server and a known project scope.
    await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
      r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: [], workspace_ordering: [] },
      }),
    );
    await page.route("**/api/profiles", (r) => r.fulfill({ json: [{ name: "default", is_default: true }] }));
    await page.route("**/api/projects*", (r) => r.fulfill({ json: [] }));
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await page.getByTestId("sidebar-new-session").first().click();
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();
    await page.getByTestId("session-wizard").getByTestId("wizard-more-options").click();
    await page.getByTestId("session-wizard").getByPlaceholder("Auto-generated if empty").click();
    await page.keyboard.press("ControlOrMeta+k");
    await expect(page.getByPlaceholder("Search actions, sessions, settings…")).toBeVisible();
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

  test("cheat code fires a toast and clears the input", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "ControlOrMeta+k");
    const search = page.getByPlaceholder("Search actions, sessions, settings…");
    await search.fill("wololo");
    await expect(page.getByText(/converts to your cause/i)).toBeVisible();
    await expect(search).toHaveValue("");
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
