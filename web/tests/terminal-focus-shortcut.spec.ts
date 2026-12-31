import { test, expect, observeFor } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { clickSidebarSession, openMobileSidebar } from "./helpers/sidebar";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { openPanelsByDefault } from "./helpers/apiMocks";

async function openSession(page: Page) {
  // A phone keeps the list in the drawer ☰ opens.
  if ((page.viewportSize()?.width ?? 1280) < 768) await openMobileSidebar(page);
  await clickSidebarSession(page, "pinch-test");
  await expect(page.locator('[data-term="agent"]')).toHaveCount(1);
  await expect(
    page.locator('[data-term="agent"] .xterm, [data-term="agent"] [data-live-terminal]').first(),
  ).toBeVisible();
}

async function focusedKind(page: Page): Promise<"agent" | "paired" | null> {
  return page.evaluate(() => {
    const active = document.activeElement;
    if (!active) return null;
    if (document.querySelector('[data-term="agent"]')?.contains(active)) {
      return "agent";
    }
    const paired = document.querySelectorAll('[data-term="paired"]');
    for (const p of paired) {
      if (p.contains(active)) return "paired";
    }
    return null;
  });
}

async function focusKind(page: Page, kind: "agent" | "paired") {
  if (kind === "agent") {
    await page.locator('[data-term="agent"]').first().locator("textarea").focus();
    return;
  }
  // #2437: on desktop the paired shell mounts only while its tab is active.
  const termTab = page.locator('[data-testid^="pane-tab-terminal:"]').first();
  if (await termTab.count()) await termTab.click();
  const visiblePaired = page.locator('[data-term="paired"]:visible').first();
  await visiblePaired.locator("textarea").focus();
}

async function blurAll(page: Page) {
  await page.evaluate(() => {
    const a = document.activeElement as HTMLElement | null;
    a?.blur?.();
    document.body.focus();
  });
}

test.describe("Cmd/Ctrl+` desktop", () => {
  test.use({ viewport: { width: 1280, height: 800 }, hasTouch: false });

  test("toggles between agent and paired with the right panel open, stably under rapid presses", async ({ page }) => {
    await mockTerminalApis(page);
    await openPanelsByDefault(page);
    await page.goto("/");
    await openSession(page);
    await blurAll(page);
    await expect.poll(() => focusedKind(page)).toBe(null);

    // Like VS Code, from outside both panes focus goes to the paired shell.
    await page.keyboard.press("ControlOrMeta+`");
    await expect.poll(() => focusedKind(page)).toBe("paired");

    await page.keyboard.press("ControlOrMeta+`");
    await expect.poll(() => focusedKind(page)).toBe("agent");

    await page.keyboard.press("ControlOrMeta+`");
    await expect.poll(() => focusedKind(page)).toBe("paired");

    await focusKind(page, "agent");
    await expect.poll(() => focusedKind(page)).toBe("agent");
    for (let i = 0; i < 11; i++) {
      await page.keyboard.press("ControlOrMeta+`");
    }
    await expect.poll(() => focusedKind(page)).toBe("paired");
  });
});

test.describe("Cmd/Ctrl+` mobile", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true });
  test("Ctrl+Q returns from the mobile keyboard proxy without sending a terminal control byte", async ({ page }) => {
    const terminal = await mockTerminalApis(page);
    await openPanelsByDefault(page);
    await page.goto("/");
    await openSession(page);
    await terminal.waitForLiveReady();

    const sidebar = page.getByRole("navigation", { name: "Sessions sidebar" });
    await expect(sidebar).toBeHidden();
    const proxy = page.locator("[data-keyboard-proxy]");
    await expect(proxy).toHaveAttribute("data-session-input", "");
    await proxy.focus();
    await expect(proxy).toBeFocused();
    await page.keyboard.press("Control+a");
    await expect.poll(() => terminal.liveInput.some((input) => input.equals(Buffer.from([0x01])))).toBe(true);

    await page.keyboard.press("Control+q");
    await expect(sidebar.locator("[data-active-session-row]")).toBeFocused();
    await observeFor(page, 250, async () => {
      expect(terminal.liveInput.some((input) => input.includes(0x11))).toBe(false);
    });
  });
});
