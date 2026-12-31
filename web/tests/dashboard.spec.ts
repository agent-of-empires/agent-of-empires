import { test, expect, pressShortcut } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";

const NEW_SESSION_PANE_NAME = /New session Pick a project, then launch a new session/i;

test.describe("Sidebar", () => {
  test("closing a focused sidebar returns focus to its visible toggle", async ({ page }) => {
    await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
      route.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: {
          sessions: [sessionResponse({ id: "s", title: "Focus me", project_path: "/repo" })],
          workspace_ordering: [],
        },
      }),
    );
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const sidebar = page.getByRole("navigation", { name: "Sessions sidebar" });
    const row = sidebar.getByTestId("sidebar-session-row");
    await row.focus();
    await expect(row).toBeFocused();
    await pressShortcut(page, "ControlOrMeta+b");
    await expect(sidebar).toBeHidden();
    await expect(page.getByRole("button", { name: "Toggle sidebar" })).toBeFocused();

    await pressShortcut(page, "ControlOrMeta+b");
    const outside = page.getByRole("button", { name: "Go to dashboard" });
    await outside.focus();
    await pressShortcut(page, "ControlOrMeta+b");
    await expect(sidebar).toBeHidden();
    await expect(outside).toBeFocused();

    // Opening the sidebar takes the header's search away, so its focus goes to the toggle too.
    await page.getByRole("button", { name: "Open command palette" }).press("Enter");
    await page.getByRole("dialog").getByRole("combobox").fill("toggle sidebar");
    await page.keyboard.press("Enter");
    await expect(sidebar).toBeVisible();
    await expect(page.getByRole("button", { name: "Toggle sidebar" })).toBeFocused();
    await pressShortcut(page, "ControlOrMeta+b");
    await expect(sidebar).toBeHidden();

    await page.setViewportSize({ width: 375, height: 812 });
    const phoneToggle = page.getByRole("button", { name: "Show sessions" });
    await phoneToggle.click();
    await row.focus();
    await expect(row).toBeFocused();
    await pressShortcut(page, "ControlOrMeta+b");
    await expect(sidebar).toBeHidden();
    await expect(phoneToggle).toBeFocused();
  });

  test("a breakpoint that hides the focused resize handle leaves focus on the phone toggle", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const handle = page.getByRole("separator", { name: "Resize sidebar" });
    await handle.focus();
    await expect(handle).toBeFocused();
    await page.setViewportSize({ width: 375, height: 812 });
    await expect(handle).toBeHidden();
    await expect(page.getByRole("button", { name: "Show sessions" })).toBeFocused();
  });

  test("sidebar can be toggled closed and open on desktop", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    const addBtn = page.getByTestId("sidebar-new-session");
    await expect(addBtn).toBeVisible();

    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    await expect(addBtn).not.toBeVisible();

    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    await expect(addBtn).toBeVisible();
  });
});

test.describe("Create session from home screen", () => {
  test("opens with keyboard shortcut n", async ({ page }) => {
    await page.route("**/api/about", (r) => r.fulfill({ json: { profile: "default" } }));
    // Answer the session poll, or its failure marks the server unreachable and disables New session before `n`.
    await page.route("**/api/sessions", (r) =>
      r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: [], workspace_ordering: [] },
      }),
    );
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await pressShortcut(page, "n");
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();
  });

  test("sidebar New session opens wizard and the header X closes it", async ({ page }) => {
    // Ported from the live wizard-open-close story. Stub /api/sessions
    // so useSessions reports the server reachable; otherwise the
    // offline-state UI disables the sidebar "New session" trigger.
    await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
      r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: [], workspace_ordering: [] },
      }),
    );
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");

    await page.getByTestId("sidebar-new-session").first().click();
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();

    await page.getByRole("button", { name: "Close" }).click();
    await expect(page.getByRole("heading", { name: "New session" })).not.toBeVisible();
  });
});

test.describe("Phone session stack", () => {
  const phoneSessions = [
    sessionResponse({ id: "alpha", title: "Alpha", project_path: "/repo/shop", branch: "feat/cart" }),
    sessionResponse({ id: "beta", title: "Beta", project_path: "/repo/api", status: "Waiting" }),
    sessionResponse({ id: "gamma", title: "docs", project_path: "/repo/docs", status: "Idle" }),
  ];

  test.beforeEach(async ({ page }) => {
    await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
      route.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: phoneSessions, workspace_ordering: [] },
      }),
    );
    await page.setViewportSize({ width: 375, height: 812 });
  });

  test("the landing page is home; ☰ opens the session drawer, whose Home goes back to it", async ({ page }) => {
    await page.goto("/");
    await expect(page.getByRole("button", { name: NEW_SESSION_PANE_NAME })).toBeVisible();
    const drawer = page.getByTestId("sidebar-new-session-pill");
    await expect(drawer).toBeHidden();
    // Beta waits, so ☰ carries the count.
    const menu = page.getByTestId("topbar-menu");
    await expect(menu).toHaveAccessibleName("Show sessions, 1 needs you");

    await menu.click();
    await expect(drawer).toBeInViewport();
    await expect(page.getByTestId("sidebar-row-status-line").first()).toBeVisible();
    await page.getByTestId("sidebar-session-row").filter({ hasText: "Alpha" }).click();
    await expect(page).toHaveURL(/\/session\/alpha$/);
    const pill = page.getByTestId("session-title-pill");
    await expect(pill).toContainText("Alpha");
    await expect(pill).toContainText("feat/cart");
    await expect(drawer).toBeHidden();

    await menu.click();
    await expect(drawer).toBeInViewport();
    await page.getByTestId("sidebar-home").click();
    await expect(page).toHaveURL(/\/$/);
    await expect(drawer).toBeHidden();
    await expect(page.getByRole("button", { name: NEW_SESSION_PANE_NAME })).toBeVisible();
  });

  test("a phone turned upright starts with its drawer closed and gets its sidebar back sideways", async ({ page }) => {
    const sideways = { width: 844, height: 390 };
    const upright = { width: 390, height: 844 };
    await page.setViewportSize(sideways);
    await page.goto("/");
    const drawer = page.getByRole("navigation", { name: "Sessions sidebar" });
    const menu = page.getByTestId("topbar-menu");
    await expect(drawer).toBeVisible();
    await page.getByTestId("sidebar-session-row").first().focus();

    await page.setViewportSize(upright);
    await expect(drawer).toBeHidden();
    await expect(page.locator("[aria-label='Sessions sidebar'] :focus")).toHaveCount(0);
    // A real click: it fails while the drawer's scrim lies over the page.
    await menu.click();
    await expect(drawer).toBeVisible();
    // The keyboard and a narrow resize leave a drawer the person opened alone.
    await page.setViewportSize({ width: 390, height: 500 });
    await page.setViewportSize({ width: 430, height: 844 });
    await expect(drawer).toBeVisible();
    await page.getByTestId("sidebar-drawer-scrim").click({ position: { x: 30, y: 400 } });
    await expect(drawer).toBeHidden();

    await page.setViewportSize(sideways);
    await expect(drawer).toBeVisible();
    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    await page.setViewportSize(upright);
    await expect(menu).toBeVisible();
    await page.setViewportSize(sideways);
    await expect(menu).toBeHidden();
    await expect(drawer).toBeHidden();
  });
});
