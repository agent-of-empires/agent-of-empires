// The home terminal opens from pages without a Session: a panel on desktop, a full page on a phone. How its tabs share
// the store with the Sessions' docks: paneLayout.test.ts; who may open it: src/server/api/home_terminal.rs, auth.rs.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { mockTerminalApis } from "./helpers/terminal-mocks";

async function boot(page: Page, path: string, running: number[] = []) {
  await mockTerminalApis(page);
  await mockSettingsApis(page);
  const calls: string[] = [];
  await page.route(/\/api\/home-terminal(\?.*)?$/, (r) => {
    const method = r.request().method();
    calls.push(method + new URL(r.request().url()).search);
    return method === "GET" ? r.fulfill({ json: { running } }) : r.fulfill({ status: 204, body: "" });
  });
  const inputs: string[] = [];
  await page.routeWebSocket(/\/api\/home-terminal\/live-ws/, (ws) => {
    ws.onMessage((m) => {
      if (Buffer.isBuffer(m)) inputs.push(new URL(ws.url()).search + m.toString());
      else ws.send(JSON.stringify({ type: "size_owner", is_owner: true }));
    });
  });
  await page.goto(path);
  return { calls, inputs };
}

test("Ctrl+` and the top bar open This computer on a page without a Session, and + starts a free shell", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  // Shell 1 was left running by another browser.
  const { calls, inputs } = await boot(page, "/settings", [1]);
  const toggle = page.getByTestId("pane-toggle-terminal");
  await expect(toggle).toHaveAttribute("aria-pressed", "false");
  await page.keyboard.press("ControlOrMeta+Backquote");
  const first = page.getByTestId("pane-tab-terminal:home:0");
  await expect(first).toHaveText("This computer");
  await expect(toggle).toHaveAttribute("aria-pressed", "true");
  await expect(page).toHaveURL(/\/settings/);

  const input = page.locator("[data-page-terminal-panel] textarea");
  await expect(input).toBeFocused();
  await expect(async () => {
    await page.keyboard.type("l");
    expect(inputs).toContain("?index=0l");
  }).toPass();

  await page.getByRole("button", { name: "New terminal for This computer" }).click();
  await expect(page.getByTestId("pane-tab-terminal:home:2")).toHaveText("This computer · 3");
  await page.getByRole("button", { name: "Close this computer · 3" }).click();
  await expect(page.getByTestId("pane-tab-terminal:home:2")).toHaveCount(0);
  expect(calls).toContain("DELETE?index=2");

  await toggle.click();
  await expect(first).toHaveCount(0);
  await toggle.click();
  await expect(first).toBeVisible();
  // Shell 0 only hides: the TUI shows it too.
  await page.getByRole("button", { name: "Close this computer", exact: true }).click();
  await expect(first).toHaveCount(0);
  expect(calls).not.toContain("DELETE?index=0");
});

test.describe("phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("the header's menu opens it full screen, ready to type", async ({ page }) => {
    const { calls } = await boot(page, "/");
    await page.getByRole("banner").getByRole("button", { name: "More options" }).click();
    await page.getByRole("menuitem", { name: "Terminal" }).click();
    await expect(page).toHaveURL(/\/terminal/);
    await expect(page.getByRole("heading", { name: "This computer" })).toBeVisible();
    await expect(page.getByRole("button", { name: /Type in terminal/ })).toBeVisible();
    expect(calls).toContain("POST?index=0");
    await page.getByRole("button", { name: "Back" }).click();
    await expect(page).not.toHaveURL(/\/terminal/);
  });
});
