// Mobile single-pane layout: the right-panel picker promotes a view into the full viewport, and drawer swipes.

import { test, expect } from "./helpers/mockedTest";
import type { Page } from "@playwright/test";
import { iPhone13 } from "./helpers/viewports";
import {
  agentMessageChunk,
  mockAcpSession,
  openStructuredSession,
  stopped,
  toolCallStarted,
  waitForComposerConnected,
} from "./helpers/acpMock";
import { diffFileResponse, diffFilesResponse, mockDiffFiles, openDiffFile } from "./helpers/diffMocks";
import { expectPhoneView, pickPhoneView } from "./helpers/phoneViews";
import { liveContent, openLiveTerminal } from "./helpers/liveTerminal";

const liveTerminal = (page: Page) => page.locator("[data-live-terminal]").first();
const picker = (page: Page) => page.getByTestId("mobile-right-panel-picker");

/** One-finger horizontal swipe dispatched on the window, where useDrawerSwipe listens. */
async function swipe(page: Page, fromX: number, toX: number, y: number) {
  await page.evaluate(
    ({ fromX, toX, y }) => {
      const fire = (type: string, x: number) => {
        const touch = new Touch({ identifier: 0, target: document.body, clientX: x, clientY: y });
        const lifted = type === "touchend";
        document.body.dispatchEvent(
          new TouchEvent(type, {
            bubbles: true,
            touches: lifted ? [] : [touch],
            changedTouches: [touch],
          }),
        );
      };
      fire("touchstart", fromX);
      for (let i = 1; i <= 5; i++) fire("touchmove", fromX + ((toX - fromX) * i) / 5);
      fire("touchend", toX);
    },
    { fromX, toX, y },
  );
}

/** Shrink `visualViewport` the way an on-screen keyboard does. */
async function simulateKeyboardOpen(page: Page, keyboardPx: number) {
  await page.evaluate((keyboardPx) => {
    const vv = window.visualViewport;
    if (!vv) return;
    const height = window.innerHeight - keyboardPx;
    Object.defineProperty(vv, "height", { get: () => height, configurable: true });
    Object.defineProperty(vv, "offsetTop", { get: () => 0, configurable: true });
    vv.dispatchEvent(new Event("resize"));
  }, keyboardPx);
}

/** The picked pane must reserve the home-indicator inset the App root no longer
 *  does (moved per-surface; see index.css .safe-area-inset). */
async function expectSafeAreaInset(page: Page, testId: string) {
  const layer = page.getByTestId(testId);
  // Terminal layers clear it through a class the mobile key row can turn off.
  if (await layer.evaluate((el) => el.classList.contains("home-indicator-clearance"))) return;
  const inset = await layer.evaluate((el) => (el as HTMLElement).style.paddingBottom);
  expect(inset).toContain("safe-area-inset-bottom");
}

// #1452: on mobile a tab bar promotes the Session's views into the single full-viewport pane, so the paired
// terminal stays tall under the keyboard; More holds the rest.
test.describe("Mobile session view tabs (#1452)", () => {
  test.use(iPhone13);

  test("the header's ⋯ lists the Session's views, and a swipe right goes back", async ({ page }) => {
    await openLiveTerminal(page, { mobile: true, settings: null });
    const viewport = page.viewportSize()!;
    await expectPhoneView(page, "Agent");
    await page.locator("header").getByRole("button", { name: "More options" }).click();
    // More panes shows only with something to hold, such as another Session's shell.
    await expect(page.getByRole("menuitemradio")).toHaveText(["Agent", "Terminal", "Diff", "Files"]);
    await expect(page.getByRole("menuitemradio", { name: "Agent" })).toHaveAttribute("aria-checked", "true");
    await page.keyboard.press("Escape");
    // The header holds no panels toggle: the ⋯ replaces it.
    await expect(page.getByRole("button", { name: "Toggle panels" })).toHaveCount(0);

    // A swipe left opens the header's ⋯, which a tap outside closes; a swipe right opens the session drawer, and a
    // swipe left closes it.
    const y = viewport.height / 2;
    const drawer = page.getByTestId("sidebar-new-session-pill");
    await swipe(page, viewport.width / 2 + 80, viewport.width / 2 - 80, y);
    await expect(page.getByRole("menuitemradio", { name: "Agent" })).toBeVisible();
    await expect(picker(page)).toBeHidden();
    await expect(drawer).toBeHidden();
    // The backdrop takes the closing tap, so it never lands on the Session beneath.
    expect((await page.getByTestId("overflow-menu-backdrop").boundingBox())?.height).toBe(viewport.height);
    await page.mouse.click(24, viewport.height - 120);
    await expect(page.getByRole("menuitemradio", { name: "Agent" })).toBeHidden();
    await swipe(page, viewport.width / 2 - 80, viewport.width / 2 + 80, y);
    await expect(drawer).toBeInViewport();
    await expect(page.getByTestId("sidebar-drawer-scrim")).toBeVisible();
    await swipe(page, viewport.width / 2 + 80, viewport.width / 2 - 80, y);
    await expect(drawer).toBeHidden();
    // A tap on the pushed Session's edge closes it too.
    await page.getByTestId("topbar-menu").click();
    await expect(drawer).toBeInViewport();
    await page.getByTestId("sidebar-drawer-scrim").click();
    await expect(drawer).toBeHidden();
  });

  test("the header's ⋯ lists the Session's plugin links, and one opens inside the dashboard", async ({ page }) => {
    const link = {
      plugin_id: "acme.board",
      plugin_name: "Board",
      slot: "row-badge",
      id: "page",
      session_id: "pinch-test",
      payload: { items: [{ text: "", tooltip: "board settings", href: "/settings" }] },
    };
    await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: [link], notifications: [] } }));
    let documentRequests = 0;
    page.on("request", (request) => {
      if (request.resourceType() === "document" && new URL(request.url()).pathname === "/settings") {
        documentRequests += 1;
      }
    });
    await openLiveTerminal(page, { mobile: true, settings: null });
    await page.locator("header").getByRole("button", { name: "More options" }).click();
    const item = page.getByRole("menuitem", { name: "Open board settings in Board" });
    await expect(item).toHaveAttribute("href", "/settings");
    await item.click();
    await expect(page).toHaveURL(/\/settings$/);
    await expect(page.getByRole("heading", { name: "Settings" }).first()).toBeVisible();
    expect(documentRequests).toBe(0);
  });

  test("adjusting selected chat text neither raises More nor opens the drawer", async ({ page }) => {
    await openLiveTerminal(page, { mobile: true, settings: null });
    const content = liveContent(page).first();
    await expect(content).toContainText("$ ready");
    const selected = await content.evaluate((el) => {
      const range = document.createRange();
      range.selectNodeContents(el);
      const selection = document.getSelection()!;
      selection.removeAllRanges();
      selection.addRange(range);
      return selection.toString();
    });
    expect(selected).toContain("$ ready");
    const { width, height } = page.viewportSize()!;
    for (const [from, to] of [
      [width / 2 + 80, width / 2 - 80],
      [width / 2 - 80, width / 2 + 80],
    ]) {
      await swipe(page, from, to, height / 2);
      await expect(picker(page)).toBeHidden();
      await expect(page.getByTestId("sidebar-new-session-pill")).toBeHidden();
      expect(await page.evaluate(() => document.getSelection()?.toString())).toBe(selected);
    }
    await page.evaluate(() => document.getSelection()?.removeAllRanges());
    await swipe(page, width / 2 - 80, width / 2 + 80, height / 2);
    await expect(page.getByTestId("sidebar-new-session-pill")).toBeInViewport();
  });

  test("Terminal promotes the paired terminal, survives the keyboard, and stays mounted behind the agent", async ({
    page,
  }) => {
    await openLiveTerminal(page, { mobile: true, settings: { mobileFontSize: 10 } });
    await pickPhoneView(page, "Terminal");
    await expectPhoneView(page, "Terminal");
    const paired = page.locator('[data-term="paired"]');
    await paired.waitFor({ state: "visible", timeout: 10_000 });
    await expectSafeAreaInset(page, "mobile-paired-layer");

    await simulateKeyboardOpen(page, 300);
    await expect
      .poll(async () => (await paired.boundingBox())?.height ?? 0, {
        message: "paired terminal collapsed under the keyboard",
      })
      .toBeGreaterThan(150);

    // Back to the agent: the paired shell stays mounted, keeping its PTY and scrollback.
    await pickPhoneView(page, "Agent");
    await expectPhoneView(page, "Agent");
    await expect(paired).toHaveCount(1);
    await expect(liveTerminal(page)).toBeVisible();
  });

  test("a file opened from the conversation closes back to it, one from the Diff list to that list", async ({
    page,
  }) => {
    const filler = Array.from({ length: 40 }, (_, i) => `Filler paragraph ${i + 1}.`).join("\n\n");
    const mock = await mockAcpSession(page, {
      title: "notes",
      initialEvents: [
        agentMessageChunk(`See [notes.md](/tmp/notes/docs/notes.md:3).\n\n${filler}`),
        toolCallStarted({ id: "r", name: "Read", kind: "read", args_preview: '{"file_path":"/elsewhere/plan.txt"}' }),
        { ToolCallCompleted: { tool_call_id: "r", content: "read" } },
        stopped(),
      ],
    });
    await mockDiffFiles(page, diffFilesResponse([{ path: "docs/notes.md" }, { path: "docs/log.md" }]));
    await page.route(/\/sessions\/[^/]+\/diff\/file\?/, (r) => {
      const path = new URL(r.request().url()).searchParams.get("path")!;
      return r.fulfill({ json: diffFileResponse({ path }, "", `Text of ${path}\n`) });
    });
    await page.route(/\/sessions\/[^/]+\/file\?/, (r) =>
      r.fulfill({ json: { content: "Outside the repo", is_binary: false, truncated: false } }),
    );
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);

    const link = page.getByRole("link", { name: "notes.md" });
    const path = page.getByRole("button", { name: "/elsewhere/plan.txt", exact: true });
    for (const [opener, text, close] of [
      [path, "Outside the repo", "Back to files"],
      [link, "Text of docs/notes.md", "Back to terminal"],
    ] as const) {
      await opener.tap();
      await expectPhoneView(page, "Diff");
      await expect(page.getByText(text)).toBeVisible();
      await page.getByRole("button", { name: close }).tap();
      await expectPhoneView(page, "Agent");
      await expect(opener).toBeInViewport();
    }

    await pickPhoneView(page, "Diff");
    await openDiffFile(page, "log.md");
    await expect(page.getByText("Text of docs/log.md")).toBeVisible();
    await page.getByRole("button", { name: "Back to terminal" }).tap();
    await expect(page.getByRole("button", { name: "log.md" })).toBeVisible();
    await expectPhoneView(page, "Diff");
  });
});
