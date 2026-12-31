// Terminal tabs bind to one Session's paired shell and stay as the selection changes; the switcher reaches any live
// shell. Layout and binding logic: paneLayout.test.ts; the list: pairedShells.test.ts, TerminalSwitcher.test.tsx.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";
import { mockSessionsList } from "./helpers/sessions";
import { clickSidebarSession } from "./helpers/sidebar";

const alive = (index: number) => ({ target: { kind: "host", index }, state: "alive" });

async function boot(page: Page) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await page.route(/\/api\/sessions\/[^/]+\/(container-)?terminal(\?.*)?$/, (r) =>
    r.fulfill({ status: 200, body: "" }),
  );
  await mockSessionsList(page, () => [
    { id: "alpha", title: "alpha", auxiliary: [alive(0)] },
    { id: "beta", title: "beta", auxiliary: [alive(0), alive(2)] },
  ]);
  const sockets: string[] = [];
  page.on("websocket", (ws) => sockets.push(new URL(ws.url()).pathname + new URL(ws.url()).search));
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
  return sockets;
}

const pairedSocket = (sockets: string[], session: string, index: number) =>
  sockets.some((url) => url === `/sessions/${session}/terminal/live-ws?index=${index}`);

test("a terminal tab keeps its Session's shell across a sidebar switch, and the switcher opens another's", async ({
  page,
}) => {
  const sockets = await boot(page);
  await clickSidebarSession(page, "alpha");
  await page.getByTestId("pane-toggle-terminal").click();
  const alphaTab = page.getByTestId("pane-tab-terminal:alpha:0");
  await expect(alphaTab).toContainText("alpha · 1");
  await expect.poll(() => pairedSocket(sockets, "alpha", 0)).toBe(true);

  await clickSidebarSession(page, "beta");
  await expect(page).toHaveURL(/\/session\/beta$/);
  await expect(alphaTab).toBeVisible();
  await expect(alphaTab).toHaveAttribute("aria-selected", "true");
  await expect(page.getByTestId("pane-tab-terminal:beta:0")).toHaveCount(0);
  // The tab still shows alpha's shell: nothing connected to beta's.
  expect(sockets.some((url) => url.startsWith("/sessions/beta/terminal/"))).toBe(false);

  await page.getByTestId("terminal-switcher-toggle").click();
  const menu = page.getByTestId("terminal-switcher-menu");
  // The selected Session lists first, then the home terminal.
  await expect(menu.getByRole("group")).toHaveText([/^beta/, /^This computer/, /^alpha/]);
  await expect(menu.getByTestId("terminal-switcher-item-alpha-0-host")).toContainText("open");
  await expect(menu.getByTestId("terminal-switcher-item-beta-2-host")).toBeVisible();
  await expect(menu.getByTestId("terminal-switcher-new")).toHaveText("New terminal for beta");

  await menu.getByTestId("terminal-switcher-item-beta-2-host").click();
  await expect(menu).toBeHidden();
  const betaTab = page.getByTestId("pane-tab-terminal:beta:2");
  await expect(betaTab).toHaveAttribute("aria-selected", "true");
  await expect(betaTab).toContainText("beta · 3");
  await expect(alphaTab).toBeVisible();
  await expect.poll(() => pairedSocket(sockets, "beta", 2)).toBe(true);

  // The keyboard switcher picks alpha's open tab back.
  await page.keyboard.press("ControlOrMeta+Shift+Backquote");
  await page.getByTestId("terminal-switcher-menu").getByTestId("terminal-switcher-item-alpha-0-host").click();
  await expect(alphaTab).toHaveAttribute("aria-selected", "true");
});

test("Escape closes the keyboard switcher in front of a group menu first", async ({ page }) => {
  await boot(page);
  await clickSidebarSession(page, "alpha");
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  await page.getByTestId("sidebar-group-header").first().click({ button: "right" });
  const groupMenu = page.getByTestId("sidebar-group-context-menu");
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("ControlOrMeta+Shift+Backquote");
  const switcher = page.getByTestId("terminal-switcher-menu");
  await expect(switcher).toBeVisible();
  // Focus can leave the switcher while it stays open; it is still in front.
  await switcher.locator(":focus").blur();

  await page.keyboard.press("Escape");
  await expect(switcher).toBeHidden();
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
});

test("Escape closes the keyboard switcher first while a group menu item holds focus", async ({ page }) => {
  await boot(page);
  await clickSidebarSession(page, "alpha");
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  await page.getByTestId("sidebar-group-header").first().click({ button: "right" });
  const groupMenu = page.getByTestId("sidebar-group-context-menu");
  await page.keyboard.press("ControlOrMeta+Shift+Backquote");
  const switcher = page.getByTestId("terminal-switcher-menu");
  await expect(switcher).toBeVisible();
  const item = groupMenu.getByRole("button").first();
  await item.focus();

  await page.keyboard.press("Escape");
  await expect(switcher).toBeHidden();
  await expect(groupMenu).toBeVisible();

  await item.focus();
  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
  await expect(page.locator("body")).not.toBeFocused();
});

for (const opener of ["group header", "Session row"] as const) {
  test(`Escape closes the keyboard switcher first while the ${opener} that opened a menu holds focus`, async ({
    page,
  }) => {
    await boot(page);
    await clickSidebarSession(page, "alpha");
    await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
    const inHeader = opener === "group header";
    const button = inHeader
      ? page.getByTestId("sidebar-group-header").first().locator("[aria-keyshortcuts='Shift+F10']")
      : page.getByTestId("sidebar-row-actions").first();
    await button.focus();
    await page.keyboard.press("Shift+F10");
    const menu = page.getByTestId(inHeader ? "sidebar-group-context-menu" : "sidebar-context-menu");
    await expect(menu.locator(":focus")).toHaveCount(1);
    await page.keyboard.press("ControlOrMeta+Shift+Backquote");
    const switcher = page.getByTestId("terminal-switcher-menu");
    await expect(switcher).toBeVisible();
    await button.focus();

    await page.keyboard.press("Escape");
    await expect(switcher).toBeHidden();
    await expect(menu).toBeVisible();

    await button.focus();
    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
  });
}

test("Escape closes the keyboard switcher, not the file behind it, while a Session link holds focus", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 720 });
  await setupDiffSession(page, {
    files: diffFilesResponse([{ path: "src/example.ts" }]),
    contents: diffFileResponse({ path: "src/example.ts" }, "const before = 1;\n", "const after = 2;\n"),
  });
  await openDiffSession(page);
  await openDiffFile(page, "example.ts");
  const file = page.getByText("const after = 2;").first();
  await expect(file).toBeVisible({ timeout: 15000 });
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);

  const link = page.getByTestId("sidebar-session-row").first();
  await link.focus();
  await page.keyboard.press("Shift+F10");
  const menu = page.getByTestId("sidebar-context-menu");
  await expect(menu.locator(":focus")).toHaveCount(1);
  await page.keyboard.press("ControlOrMeta+Shift+Backquote");
  const switcher = page.getByTestId("terminal-switcher-menu");
  await expect(switcher).toBeVisible();
  await link.focus();

  await page.keyboard.press("Escape");
  await expect(switcher).toBeHidden();
  await expect(menu).toBeVisible();
  await expect(file).toBeVisible();

  await link.focus();
  await page.keyboard.press("Escape");
  await expect(menu).toBeHidden();
  await expect(file).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(file).toBeHidden();
});
