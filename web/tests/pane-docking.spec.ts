// Dockable panes: tab strips, activity-bar toggles, moves between docks, split groups, and plugin panes.

import { test, expect } from "./helpers/mockedTest";
import type { Locator, Page } from "@playwright/test";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { openPanelsByDefault } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";

const SESSION = "pinch-test";

async function openSession(page: Page) {
  await mockTerminalApis(page);
  await openPanelsByDefault(page);
  await page.setViewportSize({ width: 1280, height: 720 });
}

/** The terminal opens in the right dock, in its own group below Diff, and the bottom dock stays empty. */
async function terminalBelowDiff(page: Page) {
  await expect(page.getByTestId("pane-tab-terminal:pinch-test:0")).toBeVisible();
  await expect.poll(() => dockGroupCount(page, "right")).toBe(2);
  await expect(page.getByTestId("bottom-dock-resize")).toHaveCount(0);
}

async function openFromPaneMenu(page: Page, id: string) {
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId(`pane-toggle-${id}`).click();
  await expect(page.getByTestId(`pane-tab-${id}`)).toBeVisible();
}

async function dockTabOrder(page: Page, dock: "right" | "bottom"): Promise<string[]> {
  return page.$$eval(`[data-pane-dock="${dock}"] [data-testid^="pane-tab-"]`, (els) =>
    els.map((el) => (el.getAttribute("data-testid") ?? "").replace("pane-tab-", "")),
  );
}

async function dockGroupCount(page: Page, dock: "right" | "bottom"): Promise<number> {
  return page.locator(`[data-pane-dock="${dock}"]`).count();
}

/** Drag a tab past the 8px MouseSensor threshold, run `mid` while held, then drop on `target`. */
async function dragTab(page: Page, fromId: string, target: { x: number; y: number }, mid?: () => Promise<void>) {
  const from = await page.getByTestId(`pane-tab-${fromId}`).boundingBox();
  if (!from) throw new Error(`missing tab ${fromId}`);
  await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
  await page.mouse.down();
  await page.mouse.move(from.x + from.width / 2 + 12, from.y + from.height / 2, { steps: 4 });
  await page.mouse.move(target.x, target.y, { steps: 12 });
  if (mid) await mid();
  await page.mouse.up();
}

/** Drag Diff to `target`, run `mid` while held, then cancel with Escape. */
async function cancelDiffDrag(page: Page, target: { x: number; y: number }, mid?: () => Promise<void>) {
  const dragging = page.getByTestId("pane-split-right-0-before");
  await dragTab(page, "diff", target, async () => {
    await expect(dragging).toBeAttached();
    await mid?.();
    await page.keyboard.press("Escape");
    await expect(dragging).toHaveCount(0);
    // Releasing over the pressed tab after cancellation can also activate it.
    await page.mouse.move(0, 0);
  });
}

async function tabCenter(page: Page, id: string): Promise<{ x: number; y: number }> {
  const b = await page.getByTestId(`pane-tab-${id}`).boundingBox();
  if (!b) throw new Error(`missing tab ${id}`);
  return { x: b.x + b.width / 2, y: b.y + b.height / 2 };
}

/** Diff and the active terminal share one 280px-wide group; `resolveDiff` lands Diff's count badge. */
async function terminalAfterPendingDiff(page: Page) {
  let count = 0;
  let release!: () => void;
  const diffReady = new Promise<void>((r) => {
    release = r;
  });
  await page.addInitScript(() => localStorage.setItem("aoe-split-ratio", "280"));
  await openSession(page);
  await mockSessionsList(page, () => [{ id: SESSION, title: "pinch-test" }]);
  await page.route("**/api/sessions/*/diff/files", async (r) => {
    await diffReady;
    const files = Array.from({ length: count }, (_, i) => ({
      path: `src/file-${i}.ts`,
      status: "modified",
      additions: 1,
      deletions: 0,
    }));
    await r.fulfill({ json: { files, per_repo_bases: [], warning: null } });
  });
  await page.goto(`/session/${SESSION}`);
  await terminalBelowDiff(page);
  const diff = await tabCenter(page, "diff");
  await dragTab(page, "terminal:pinch-test:0", { x: diff.x + 24, y: diff.y }, async () => {
    await expect(page.getByTestId("pane-insertion-marker")).toBeVisible();
  });
  await expect.poll(() => dockGroupCount(page, "right")).toBe(1);
  await expect(page.getByTestId("pane-tab-terminal:pinch-test:0")).toHaveAttribute("aria-selected", "true");
  return {
    strip: page.locator('[data-pane-dock="right"][data-pane-group="0"] [role="tablist"] > div').first(),
    resolveDiff: async (files = 123) => {
      count = files;
      release();
      await expect(page.getByTestId("pane-tab-diff")).toHaveText(`Diff${files}`);
    },
  };
}

/** Adds a terminal to the group of `terminalAfterPendingDiff`. */
async function openSecondTerminal(page: Page) {
  const diffTab = page.getByTestId("pane-tab-diff");
  // dnd-kit swallows clicks for a moment after a drop.
  await expect(async () => {
    await diffTab.click();
    await expect(diffTab).toHaveAttribute("aria-selected", "true", { timeout: 100 });
  }).toPass();
  await page.getByLabel("New terminal for pinch-test").first().click();
  await expect(page.getByTestId("pane-tab-terminal:pinch-test:1")).toHaveAttribute("aria-selected", "true");
}

/** Splits the bottom dock into Diff and a sandboxed terminal; returns the terminal's strip. */
async function splitSandboxedTerminal(page: Page, title: string) {
  await openSession(page);
  await mockSessionsList(page, () => [{ id: SESSION, title, is_sandboxed: true }]);
  await page.goto(`/session/${SESSION}`);
  await terminalBelowDiff(page);
  await page.getByLabel("Move diff to bottom dock").click();
  await page.getByLabel(`Move ${title} · 1 to bottom dock`).click();
  await expect.poll(() => dockTabOrder(page, "bottom")).toEqual(["diff", "terminal:pinch-test:0"]);
  const target = await tabCenter(page, "diff");
  await dragTab(page, "terminal:pinch-test:0", target, async () => {
    const zone = (await page.getByTestId("pane-split-bottom-0-after").boundingBox())!;
    await page.mouse.move(zone.x + zone.width / 2, zone.y + zone.height / 2, { steps: 6 });
  });
  await expect.poll(() => dockGroupCount(page, "bottom")).toBe(2);
  return page.locator('[data-pane-dock="bottom"][data-pane-group="1"] [role="tablist"] > div').first();
}

async function expectWithinStrip(strip: Locator, el: Locator) {
  const stripBox = (await strip.boundingBox())!;
  const box = (await el.boundingBox())!;
  expect(box.x).toBeGreaterThanOrEqual(stripBox.x - 1);
  expect(box.x + box.width).toBeLessThanOrEqual(stripBox.x + stripBox.width + 1);
}

test.describe("Dockable pane system", () => {
  test("the header toggles the review panel and terminal, the pane menu toggles panes, and the new-terminal button adds a closable tab", async ({
    page,
  }) => {
    await openSession(page);
    await page.goto(`/session/${SESSION}`);

    const panelToggle = page.getByTestId("right-dock-toggle");
    const termToggle = page.getByTestId("pane-toggle-terminal");
    await expect(panelToggle).toHaveAttribute("aria-pressed", "true");
    await expect(termToggle).toHaveAttribute("aria-pressed", "true");

    // The pane menu checks open panes and toggles them independently of the terminal.
    await page.getByTestId("pane-menu-toggle").click();
    await expect(page.getByTestId("pane-toggle-diff")).toHaveAttribute("aria-checked", "true");
    await expect(page.getByTestId("pane-toggle-files")).toHaveAttribute("aria-checked", "false");
    await expect(page.getByTestId("pane-toggle-diff")).toBeFocused();
    await page.keyboard.press("ArrowDown");
    await expect(page.getByTestId("pane-toggle-files")).toBeFocused();
    await page.getByTestId("pane-toggle-files").click();
    await expect(page.getByTestId("pane-tab-files")).toBeVisible();
    await page.getByTestId("pane-menu-toggle").click();
    await page.getByTestId("pane-toggle-diff").click();
    await expect(page.getByTestId("pane-tab-diff")).toHaveCount(0);
    await expect(termToggle).toHaveAttribute("aria-pressed", "true");

    // The header toggle hides and restores the whole review panel, keeping its panes.
    await panelToggle.click();
    await expect(panelToggle).toHaveAttribute("aria-pressed", "false");
    await expect(page.getByTestId("pane-tab-files")).toHaveCount(0);
    await panelToggle.click();
    await expect(page.getByTestId("pane-tab-files")).toBeVisible();

    // The new-terminal button opens a second terminal tab that can be closed.
    await expect(page.getByTestId("pane-tab-terminal:pinch-test:1")).toHaveCount(0);
    await page.getByLabel("New terminal for pinch-test").first().click();
    await expect(page.getByTestId("pane-tab-terminal:pinch-test:1")).toBeVisible();
    await page.getByLabel("Close pinch-test · 2").click();
    await expect(page.getByTestId("pane-tab-terminal:pinch-test:1")).toHaveCount(0);
    await expect(page.getByTestId("pane-tab-terminal:pinch-test:0")).toBeVisible();
  });

  test("a plugin pane renders as a dockable tool-window, its action hits the worker, and it survives a dock collapse", async ({
    page,
  }) => {
    await openSession(page);

    await page.route("**/api/plugins/ui-state", (route) =>
      route.fulfill({
        json: {
          entries: [
            {
              plugin_id: "acme.demo",
              slot: "pane",
              id: "demo_pane",
              session_id: SESSION,
              payload: {
                title: "Demo",
                default_location: "right",
                blocks: [
                  { kind: "heading", text: "Demo" },
                  { kind: "action", label: "Reload", method: "demo.reload" },
                ],
              },
            },
          ],
          notifications: [],
        },
      }),
    );

    let actionBody: { method?: string } | null = null;
    await page.route("**/api/plugins/acme.demo/action", async (route) => {
      actionBody = route.request().postDataJSON();
      await route.fulfill({ status: 202, json: { ok: true } });
    });

    await page.goto(`/session/${SESSION}`);

    // Plugin panes get a pane-menu entry but open only on demand (`autoOpenPluginPanes` defaults off).
    const paneId = "plugin:acme.demo:demo_pane";
    await page.getByTestId("pane-menu-toggle").click();
    await expect(page.locator(`[data-testid="pane-toggle-${paneId}"]`)).toBeVisible();
    await expect(page.getByTestId(`pane-tab-${paneId}`)).toHaveCount(0);
    await page.locator(`[data-testid="pane-toggle-${paneId}"]`).click();
    await expect(page.getByTestId(`pane-tab-${paneId}`)).toBeVisible();
    await expect(page.locator('[data-testid="plugin-pane-body"][data-plugin-id="acme.demo"]')).toBeVisible();

    await page.getByTestId("plugin-pane-action").click();
    await expect.poll(() => actionBody?.method).toBe("demo.reload");

    // Collapsing and re-expanding the right dock keeps the active plugin pane.
    const handle = page.getByTestId("content-split-resize-handle");
    await page.keyboard.press("ControlOrMeta+Alt+b");
    await expect(handle).toBeHidden();
    await page.keyboard.press("ControlOrMeta+Alt+b");
    await expect(handle).toBeVisible();
    await expect(page.getByTestId(`pane-tab-${paneId}`)).toBeVisible();
    await expect(page.locator('[data-testid="plugin-pane-body"][data-plugin-id="acme.demo"]')).toBeVisible();
  });

  test("a cross-dock drag shows an insertion marker and moves the pane", async ({ page }) => {
    await openSession(page);
    await page.goto(`/session/${SESSION}`);
    await terminalBelowDiff(page);

    await page.getByTestId("pane-tab-diff").click();
    await page.getByLabel("Move diff to bottom dock").click();
    await expect(page.getByTestId("bottom-dock-resize")).toBeVisible();
    expect(await dockTabOrder(page, "right")).toEqual(["terminal:pinch-test:0"]);
    expect(await dockTabOrder(page, "bottom")).toEqual(["diff"]);

    // Cross-dock inserts show a marker because the destination strip does not shift.
    const diff = await tabCenter(page, "diff");
    await dragTab(page, "terminal:pinch-test:0", diff, async () => {
      await expect(page.getByTestId("pane-insertion-marker")).toBeVisible();
    });

    await expect.poll(() => dockTabOrder(page, "right")).toEqual([]);
    await expect.poll(() => dockTabOrder(page, "bottom")).toContain("terminal:pinch-test:0");
  });

  test("dragging a tab onto a pane body splits the right dock into two groups that persist", async ({ page }) => {
    await openSession(page);
    await page.goto(`/session/${SESSION}`);

    await terminalBelowDiff(page);
    await openFromPaneMenu(page, "files");

    // Dropping on the trailing split half creates another group instead of reordering.
    await dragTab(page, "files", { x: 1000, y: 200 }, async () => {
      const zone = page.getByTestId("pane-split-right-0-after");
      await expect(zone).toBeVisible();
      const box = await zone.boundingBox();
      if (box) await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2, { steps: 6 });
    });

    await expect.poll(() => dockGroupCount(page, "right")).toBe(3);
    await expect(page.getByTestId("pane-tab-diff")).toBeVisible();
    await expect(page.getByTestId("pane-tab-files")).toBeVisible();

    // The split layout round-trips through localStorage.
    await page.reload();
    await expect(page.getByTestId("pane-tab-diff")).toBeVisible();
    await expect.poll(() => dockGroupCount(page, "right")).toBe(3);

    // Closing one group's pane prunes only that group; the others stay valid.
    await page.getByLabel("Close Files").click();
    await expect(page.getByTestId("pane-tab-files")).toHaveCount(0);
    await expect.poll(() => dockGroupCount(page, "right")).toBe(2);
    await expect(page.getByTestId("pane-tab-diff")).toBeVisible();
  });

  test("narrow dock shrinks tab titles so the active close button stays visible, and scrolls when full", async ({
    page,
  }) => {
    await page.addInitScript(() => localStorage.setItem("aoe-split-ratio", "280"));
    await openSession(page);
    await mockSessionsList(page, () => [{ id: SESSION, title: "very-long-session-title-that-overflows" }]);
    await page.goto(`/session/${SESSION}`);
    await terminalBelowDiff(page);

    const expectTabInStrip = async (strip: Locator, tab: Locator, close: Locator) => {
      const stripBox = (await strip.boundingBox())!;
      const tabBox = (await tab.boundingBox())!;
      const closeBox = (await close.boundingBox())!;
      expect(tabBox.x).toBeGreaterThanOrEqual(stripBox.x - 1);
      expect(tabBox.x + tabBox.width).toBeLessThanOrEqual(stripBox.x + stripBox.width + 1);
      expect(closeBox.x).toBeGreaterThanOrEqual(stripBox.x - 1);
      expect(closeBox.x + closeBox.width).toBeLessThanOrEqual(stripBox.x + stripBox.width + 1);
    };

    const strip = page.locator('[data-pane-dock="right"][data-pane-group="1"] [role="tablist"] > div').first();
    const firstTab = page.getByTestId("pane-tab-terminal:pinch-test:0");
    const firstClose = page.getByLabel("Close very-long-session-title-that-overflows · 1");
    await expectTabInStrip(strip, firstTab, firstClose);
    expect(await strip.evaluate((el) => el.scrollWidth <= el.clientWidth + 1)).toBe(true);

    // Too many tabs: strip scrolls, and the newly active tab (with its close button) scrolls into view.
    for (let i = 0; i < 4; i++) {
      await page.getByLabel("New terminal for very-long-session-title-that-overflows").first().click();
    }
    const lastTab = page.getByTestId("pane-tab-terminal:pinch-test:4");
    const lastClose = page.getByLabel("Close very-long-session-title-that-overflows · 5");
    await expect(lastTab).toHaveAttribute("aria-selected", "true");
    expect(await strip.evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
    await expectTabInStrip(strip, lastTab, lastClose);

    // The number is all that tells one session's terminals apart, so truncation spares it.
    for (let i = 0; i < 5; i++) {
      const tab = page.getByTestId(`pane-tab-terminal:pinch-test:${i}`);
      await expect(tab).toHaveText(`very-long-session-title-that-overflows · ${i + 1}`);
      const overflow = await tab.evaluate((el) => {
        const text = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        while (text.nextNode());
        const lastChar = document.createRange();
        lastChar.setStart(text.currentNode, text.currentNode.textContent!.length - 1);
        lastChar.setEndAfter(text.currentNode);
        return lastChar.getBoundingClientRect().right - el.getBoundingClientRect().right;
      });
      expect(overflow).toBeLessThanOrEqual(0);
      await expect(tab).toHaveAttribute("title", `very-long-session-title-that-overflows · ${i + 1}`);
    }

    // Switching back to an off-screen earlier tab via the terminal switcher scrolls it into view.
    await page.getByTestId("terminal-switcher-toggle").first().click();
    await page.getByTestId("terminal-switcher-menu").getByTestId(`terminal-switcher-item-${SESSION}-0-host`).click();
    await expect(firstTab).toHaveAttribute("aria-selected", "true");
    await expectTabInStrip(strip, firstTab, firstClose);

    // Maximizing, picking the last tab, then restoring back to 280px keeps the active tab in view.
    await page.getByTestId("dock-maximize").click();
    await lastTab.click();
    await expect(lastTab).toHaveAttribute("aria-selected", "true");
    await page.getByTestId("dock-maximize").click();
    await expect(() => expectTabInStrip(strip, lastTab, lastClose)).toPass();
  });

  test("badged tabs keep readable titles and never overlap the close button at 280px", async ({ page }) => {
    await page.addInitScript(() => localStorage.setItem("aoe-split-ratio", "280"));
    await openSession(page);
    await mockSessionsList(page, () => [{ id: SESSION, title: "sandboxed-session-title", is_sandboxed: true }]);
    await page.goto(`/session/${SESSION}`);
    await terminalBelowDiff(page);

    const strip = page.locator('[data-pane-dock="right"][data-pane-group="1"] [role="tablist"] > div').first();
    const tab = page.getByTestId("pane-tab-terminal:pinch-test:0");
    const title = tab.locator("span span").first();
    const badge = tab.locator("span").last();
    const close = page.getByLabel("Close sandboxed-session-title · 1");

    await expectWithinStrip(strip, close);
    const badgeBox = (await badge.boundingBox())!;
    const closeBox = (await close.boundingBox())!;
    expect(badgeBox.x + badgeBox.width).toBeLessThanOrEqual(closeBox.x + 1);

    // The mode switch changes the badge but not the tab's width, which is more than the strip's.
    await page.getByRole("button", { name: "Container", exact: true }).click();
    await expect(badge).toHaveText("ctr");
    await expectWithinStrip(strip, close);

    // The Host/Container switch leaves less strip than one tab needs, so the title is read by scrolling back.
    await strip.evaluate((el) => (el.scrollLeft = 0));
    const boxes = await Promise.all([title, tab, strip].map(async (l) => (await l.boundingBox())!));
    const visibleTitle = Math.min(...boxes.map((b) => b.x + b.width)) - Math.max(...boxes.map((b) => b.x));
    expect(visibleTitle).toBeGreaterThanOrEqual(28);
  });

  test("active tab close button stays visible when an earlier Diff tab gains a count badge", async ({ page }) => {
    const { resolveDiff, strip } = await terminalAfterPendingDiff(page);
    await resolveDiff();
    await expect(() => expectWithinStrip(strip, page.getByLabel("Close pinch-test · 1"))).toPass();
  });

  test("a Diff badge that lands while a drag displaces the active tab leaves its close button visible", async ({
    page,
  }) => {
    const { resolveDiff, strip } = await terminalAfterPendingDiff(page);
    const terminal = page.getByTestId("pane-tab-terminal:pinch-test:0");
    const shift = () => terminal.evaluate((el) => getComputedStyle(el.parentElement!).transform);
    const { x, y } = await tabCenter(page, "terminal:pinch-test:0");
    await cancelDiffDrag(page, { x: x + 10, y }, async () => {
      await expect.poll(shift).not.toBe("none");
      await resolveDiff();
    });
    await expect.poll(shift).toBe("none");
    await expectWithinStrip(strip, page.getByLabel("Close pinch-test · 1"));
  });

  test("a tab focused by a cancelled mouse drag does not keep the strip from the active tab", async ({ page }) => {
    const { resolveDiff, strip } = await terminalAfterPendingDiff(page);
    const { x, y } = await tabCenter(page, "diff");
    await cancelDiffDrag(page, { x: x + 14, y });
    await expect(page.getByTestId("pane-tab-diff")).toBeFocused();
    await expect(page.getByTestId("pane-tab-terminal:pinch-test:0")).toHaveAttribute("aria-selected", "true");
    await resolveDiff();
    await expectWithinStrip(strip, page.getByLabel("Close pinch-test · 1"));
  });

  test("a Diff badge does not scroll a keyboard-focused tab out of view", async ({ page }) => {
    const { resolveDiff, strip } = await terminalAfterPendingDiff(page);
    await openSecondTerminal(page);
    await page.getByTestId("pane-tab-diff").click();
    const lastClose = page.getByLabel("Close pinch-test · 2");
    for (let i = 0; i < 5; i++) await page.keyboard.press("Tab");
    await expect(lastClose).toBeFocused();
    await expectWithinStrip(strip, lastClose);

    await resolveDiff();
    await expectWithinStrip(strip, lastClose);
  });

  test("a Diff badge that lands during a drag does not scroll a keyboard-focused control out of view", async ({
    page,
  }) => {
    const { resolveDiff, strip } = await terminalAfterPendingDiff(page);
    await openSecondTerminal(page);
    await strip.evaluate((el) => (el.scrollLeft = 0));
    const diffClose = page.getByLabel("Close Diff");
    const { x, y } = await tabCenter(page, "diff");
    await cancelDiffDrag(page, { x: x + 14, y }, async () => {
      await page.keyboard.press("Tab");
      await expect(diffClose).toBeFocused();
      await resolveDiff();
    });
    await expect(diffClose).toBeFocused();
    await expectWithinStrip(strip, diffClose);
  });

  test("a Diff count update keeps an inactive tab's close button where the user scrolled to it", async ({ page }) => {
    await page.clock.install();
    const { resolveDiff, strip } = await terminalAfterPendingDiff(page);
    await resolveDiff(5);
    await openSecondTerminal(page);
    const lastClose = page.getByLabel("Close pinch-test · 2");
    await expectWithinStrip(strip, lastClose);
    await page.getByTestId("pane-tab-diff").click();
    await expect(page.getByTestId("pane-tab-diff")).toHaveAttribute("aria-selected", "true");
    await expectWithinStrip(strip, page.getByLabel("Close Diff"));

    await strip.evaluate((el) => (el.scrollLeft = el.scrollWidth));
    await expectWithinStrip(strip, lastClose);
    const scrollLeft = () => strip.evaluate((el) => el.scrollLeft);
    const before = await scrollLeft();
    // 6 is as wide as 5; 123 widens the active tab's button.
    for (const files of [6, 123]) {
      const updated = resolveDiff(files);
      await page.clock.fastForward(10_000);
      await updated;
      expect(await scrollLeft()).toBe(before);
    }

    // A resize still brings the active tab back.
    const handle = (await page.getByTestId("content-split-resize-handle").boundingBox())!;
    await page.mouse.move(handle.x + 2, 300);
    await page.mouse.down();
    await page.mouse.move(handle.x - 18, 300, { steps: 4 });
    await page.mouse.up();
    await expect(() => expectWithinStrip(strip, page.getByLabel("Close Diff"))).toPass({ timeout: 5000 });
  });

  test("shrinking a split terminal dock keeps a keyboard-focused tab button in view, not its close button", async ({
    page,
  }) => {
    const strip = await splitSandboxedTerminal(page, "pinch-test");
    const tab = page.getByTestId("pane-tab-terminal:pinch-test:0");
    await page.getByLabel("Close pinch-test · 1").focus();
    await page.keyboard.press("Shift+Tab");
    await expect(tab).toBeFocused();

    await page.setViewportSize({ width: 770, height: 720 });
    await expect.poll(() => strip.evaluate((el) => el.clientWidth)).toBeLessThan(24);
    // The strip realigns after the first frame's callbacks, so the second one sees the result.
    await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
    const [stripBox, tabBox] = await Promise.all([strip, tab].map(async (l) => (await l.boundingBox())!));
    // The button is wider than the strip, so it fills it.
    expect(tabBox!.x).toBeLessThanOrEqual(stripBox!.x + 1);
    expect(tabBox!.x + tabBox!.width).toBeGreaterThanOrEqual(stripBox!.x + stripBox!.width - 1);
  });

  test("a short-titled terminal's close button stays in view in a strip narrower than its tab", async ({ page }) => {
    const strip = await splitSandboxedTerminal(page, "a");
    await page.getByLabel("Move a · 1 to right dock").focus();
    await page.setViewportSize({ width: 790, height: 720 });
    await expect.poll(() => strip.evaluate((el) => el.clientWidth)).toBeLessThan(36);
    const expectCloseInStrip = () => expectWithinStrip(strip, page.getByLabel("Close a · 1"));
    await expect(expectCloseInStrip).toPass({ timeout: 5000 });

    // A wider app font moves the close button without resizing the tab.
    await page.evaluate(async () => {
      await document.fonts.load('12px "JetBrains Mono"');
      document.documentElement.style.setProperty("--aoe-app-font", '"JetBrains Mono"');
    });
    await expect(expectCloseInStrip).toPass({ timeout: 5000 });
  });

  test("a font change keeps a short inactive tab's keyboard-focused close button in view", async ({ page }) => {
    const title = "very-long-session-title-that-overflows";
    await page.addInitScript(() => localStorage.setItem("aoe-sidebar-width", "480"));
    await openSession(page);
    await mockSessionsList(page, () => [{ id: SESSION, title }]);
    await page.goto(`/session/${SESSION}`);
    await terminalBelowDiff(page);
    await page.getByLabel("Move diff to bottom dock").click();
    await page.getByLabel(`Move ${title} · 1 to bottom dock`).click();
    await openFromPaneMenu(page, "files");
    await dragTab(page, "files", await tabCenter(page, "diff"), async () => {
      const zone = (await page.getByTestId("pane-split-bottom-0-after").boundingBox())!;
      await page.mouse.move(zone.x + zone.width / 2, zone.y + zone.height / 2, { steps: 6 });
    });
    await expect.poll(() => dockTabOrder(page, "bottom")).toEqual(["diff", "terminal:pinch-test:0", "files"]);
    const strip = page.locator('[data-pane-dock="bottom"][data-pane-group="0"] [role="tablist"] > div').first();
    const active = page.getByTestId("pane-tab-terminal:pinch-test:0");
    await expect(active).toHaveAttribute("aria-selected", "true");
    const diffClose = page.getByLabel("Close Diff");
    await page.getByTestId("pane-tab-diff").focus();
    await page.keyboard.press("Tab");
    await expect(diffClose).toBeFocused();
    await page.setViewportSize({ width: 790, height: 720 });
    await expect.poll(() => strip.evaluate((el) => el.clientWidth)).toBeLessThan(88);
    await expect(() => expectWithinStrip(strip, diffClose)).toPass({ timeout: 5000 });

    const widths = () => Promise.all([strip, active].map((l) => l.evaluate((el) => el.clientWidth)));
    const before = await widths();
    await page.evaluate(async () => {
      await document.fonts.load('12px "JetBrains Mono"');
      document.documentElement.style.setProperty("--aoe-app-font", '"JetBrains Mono"');
    });
    // Neither the strip nor the active tab's button resizes: only the focused tab's close button moves.
    expect(await widths()).toEqual(before);
    await expect(() => expectWithinStrip(strip, diffClose)).toPass({ timeout: 5000 });
  });

  test("a font change keeps a keyboard-focused close button in view when its tab fits the strip", async ({ page }) => {
    const title = "very-long-session-title-that-overflows";
    await page.addInitScript(() => localStorage.setItem("aoe-sidebar-width", "480"));
    await openSession(page);
    await mockSessionsList(page, () => [{ id: SESSION, title }]);
    await page.goto(`/session/${SESSION}`);
    await terminalBelowDiff(page);
    await page.getByLabel(`Move ${title} · 1 to bottom dock`).click();
    await page.getByLabel("Move diff to bottom dock").click();
    await openFromPaneMenu(page, "files");
    await dragTab(page, "files", await tabCenter(page, "diff"), async () => {
      const zone = (await page.getByTestId("pane-split-bottom-0-after").boundingBox())!;
      await page.mouse.move(zone.x + zone.width / 2, zone.y + zone.height / 2, { steps: 6 });
    });
    await expect.poll(() => dockTabOrder(page, "bottom")).toEqual(["terminal:pinch-test:0", "diff", "files"]);
    const strip = page.locator('[data-pane-dock="bottom"][data-pane-group="0"] [role="tablist"] > div').first();
    const active = page.getByTestId("pane-tab-terminal:pinch-test:0");
    // The click right after a drag is swallowed.
    await expect(async () => {
      await active.click();
      await expect(active).toHaveAttribute("aria-selected", "true", { timeout: 500 });
    }).toPass({ timeout: 5000 });
    const diffTab = page.getByTestId("pane-tab-diff").locator("..");
    const diffClose = page.getByLabel("Close Diff");
    await page.setViewportSize({ width: 860, height: 720 });
    const slack = () => strip.evaluate((el) => [el.clientWidth, el.scrollWidth - el.clientWidth]);
    await expect.poll(async () => (await slack())[1]).toBeGreaterThan(20);
    await page.getByTestId("pane-tab-diff").focus();
    await page.keyboard.press("Tab");
    await expect(diffClose).toBeFocused();
    const tabWidth = await diffTab.evaluate((el) => (el as HTMLElement).offsetWidth);
    expect(tabWidth).toBeLessThanOrEqual((await slack())[0]);
    // Scroll until the close button just fits, so that a small move takes it past the strip's edge.
    await diffClose.evaluate((el) => {
      const strip = el.closest("[role=tablist]")!.firstElementChild!;
      strip.scrollLeft += el.getBoundingClientRect().right - strip.getBoundingClientRect().right + 1;
    });
    await expectWithinStrip(strip, diffClose);

    const layout = () =>
      Promise.all([strip, active, diffTab].map((l) => l.evaluate((el) => (el as HTMLElement).offsetWidth)));
    const before = await layout();
    const closeLeft = () => diffClose.evaluate((el) => (el as HTMLElement).offsetLeft);
    const left = await closeLeft();
    await page.evaluate(async () => {
      await document.fonts.load('12px "JetBrains Mono"');
      document.documentElement.style.setProperty("--aoe-app-font", '"JetBrains Mono"');
    });
    await expect.poll(closeLeft).toBeGreaterThan(left + 2);
    // The tab and the strip keep their widths: only the close button moves inside the tab.
    expect(await layout()).toEqual(before);
    await expect(() => expectWithinStrip(strip, diffClose)).toPass({ timeout: 5000 });
  });
});
