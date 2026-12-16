import { test, expect } from "./helpers/mockedTest";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { mockStaticApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";

test.describe("Top bar", () => {
  test("renders sidebar toggle, brand, palette pill and overflow, and says once that the Daemon is down", async ({
    page,
  }) => {
    // No Daemon: the session poll fails.
    await page.route(
      (url) => url.pathname === "/api/sessions",
      (r) => r.fulfill({ status: 503 }),
    );
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await expect(page.getByRole("button", { name: "Toggle sidebar" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Open command palette" }).first()).toBeVisible();
    await expect(page.getByRole("button", { name: "More options" })).toBeVisible();
    // No backend behind vite preview: the app banner says so, and nothing in the header repeats it.
    await expect(page.getByRole("alert").filter({ hasText: "Daemon unreachable" })).toHaveCount(1);
    await expect(page.locator("header").getByText(/offline|unreachable|disconnected/i)).toHaveCount(0);
  });

  test("says live updates are delayed in the header, once and without an alert, while the API answers", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await mockStaticApis(page);
    await mockSessionsList(page, () => []);
    await page.routeWebSocket(/\/api\/sessions\/status\/ws$/, async (ws) => {
      await ws.close();
    });
    await page.goto("/");
    const status = page.locator("header").getByRole("status").filter({ hasText: "Live updates are delayed" });
    await expect(status).toBeVisible({ timeout: 15_000 });
    await expect(page.getByText("Live updates are delayed")).toHaveCount(1);
    await expect(page.getByRole("alert")).toHaveCount(0);
    // Before the header's own controls, as the pane buttons and the ⋯ follow it.
    const statusFirst = await page.locator("header").evaluate((header) => {
      const notice = header.querySelector('[data-testid="live-updates-status"]');
      const more = header.querySelector('[aria-label="More options"]');
      return !!notice && !!more && !!(notice.compareDocumentPosition(more) & Node.DOCUMENT_POSITION_FOLLOWING);
    });
    expect(statusFirst).toBe(true);
  });

  test("overflow About and Help open their modals; Escape and the X close About", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await page.getByRole("button", { name: "More options" }).click();
    await page.getByRole("menuitem", { name: "About" }).click();
    await expect(page.getByRole("heading", { name: "Agent of Empires" })).toBeVisible();
    await expect(page.getByRole("link", { name: /agent-of-empires\.com/i })).toBeVisible();
    await expect(page.getByRole("link", { name: /github\.com\/agent-of-empires/i })).toBeVisible();
    await expect(page.getByRole("link", { name: /@agentofempires/i })).toBeVisible();

    // Escape closes it; reopened, the header X closes it too.
    await page.keyboard.press("Escape");
    await expect(page.getByRole("heading", { name: "Agent of Empires" })).not.toBeVisible();
    await page.getByRole("button", { name: "More options" }).click();
    await page.getByRole("menuitem", { name: "About" }).click();
    const dialog = page.getByRole("dialog");
    await expect(dialog.getByText("Agent of Empires")).toBeVisible();
    await dialog.getByRole("button", { name: "Close" }).click();
    await expect(dialog).toBeHidden();

    // Help opens from the same overflow menu.
    await page.getByRole("button", { name: "More options" }).click();
    await page.getByRole("menuitem", { name: "Help" }).click();
    await expect(page.getByRole("heading", { name: "Help" })).toBeVisible();
    // A sample binding row, proving the shortcuts list rendered and not
    // just the heading (ported from the live modal-help story).
    await expect(page.getByText(/Toggle this help/i)).toBeVisible();
  });

  test("Go to dashboard returns to / from a session view", async ({ page }) => {
    await mockTerminalApis(page);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/session/pinch-test");
    await expect(page).toHaveURL((url) => url.pathname === "/session/pinch-test");
    await expect(page.locator("[data-live-terminal]").first()).toBeVisible();

    await page.getByRole("button", { name: "Go to dashboard" }).click();
    await expect(page).toHaveURL("/");
  });
});
