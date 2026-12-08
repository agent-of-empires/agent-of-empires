// Shared setup for the mocked live-terminal specs: the session boot, and the
// locators and byte readers the assertions key on.

import { expect, type Locator, type Page } from "@playwright/test";
import { clickSidebarSession, openMobileSidebar } from "./sidebar";
import { makeLiveFrame, mockTerminalApis, seedSettings, type MockHandle } from "./terminal-mocks";

export const scroller = (page: Page) => page.locator("[data-live-terminal] > div").first();
export const liveContent = (page: Page) => page.locator("[data-live-content]");

export const liveTexts = (h: MockHandle) => h.liveMessages.map((b) => b.toString("latin1"));
export const liveMatches = (h: MockHandle, re: RegExp) => liveTexts(h).some((s) => re.test(s));

/** What still moves the element: running animations on it or an ancestor, or a box outside the viewport's width. */
const notAtRest = (el: Locator) =>
  el.evaluate((node) => {
    const running = document
      .getAnimations()
      .filter((a) => a.playState === "running" && a.effect instanceof KeyframeEffect && a.effect.target?.contains(node))
      .map((a) =>
        a instanceof CSSTransition
          ? `transition ${a.transitionProperty}`
          : a instanceof CSSAnimation
            ? `animation ${a.animationName}`
            : "script animation",
      );
    if (running.length > 0) return `still animating: ${running.join(", ")}`;
    // Half a pixel absorbs a box that rests at a fractional edge, such as 375.0008 in a 375 px viewport.
    const box = node.getBoundingClientRect();
    if (box.left < -0.5 || box.right > innerWidth + 0.5)
      return `off-screen: left ${box.left}, right ${box.right} of ${innerWidth}`;
    return "";
  });

/** Open the live view of a seeded session on an already-mocked page. */
export async function openLiveSession(
  page: Page,
  handle: MockHandle,
  opts: {
    mobile?: boolean;
    title?: string;
    settings?: Parameters<typeof seedSettings>[1] | null;
    /** False for a structured-view session, which mounts no live terminal. */
    waitForLive?: boolean;
  } = {},
): Promise<MockHandle> {
  await page.goto("/");
  if (opts.settings !== null) {
    await seedSettings(page, opts.settings ?? { mobileFontSize: 14 });
    await page.reload();
  }
  if (opts.mobile) await openMobileSidebar(page);
  await clickSidebarSession(page, opts.title ?? "pinch-test");
  if (opts.waitForLive === false) return handle;
  const terminal = page.locator("[data-live-terminal]").first();
  await terminal.waitFor({ state: "visible", timeout: 10_000 });
  await handle.waitForLiveReady();
  // On a phone the view slides in after the Session is picked, and the slide can stall between frames under load.
  if (opts.mobile)
    await expect.poll(() => notAtRest(terminal), { message: "phone live view stops sliding in" }).toBe("");
  return handle;
}

/** Mock the terminal APIs and open the live view of the `pinch-test` session. */
export async function openLiveTerminal(page: Page, opts: Parameters<typeof openLiveSession>[2] = {}) {
  return openLiveSession(page, await mockTerminalApis(page), opts);
}

/** A standard 24-row frame carrying the alt-screen / mouse flags under test. */
export async function pushModeFrame(
  handle: MockHandle,
  flags: { altScreen: boolean; mouse: boolean; mouseSgr: boolean },
) {
  await handle.pushLiveFrame({ ...makeLiveFrame({ rows: 24, history: 120, window: 24 }), ...flags });
}

/** The scroller's side insets inside the pane frame, the frame's inset ring width, and the cell maths. */
export async function gridGeometry(page: Page) {
  return page.evaluate(() => {
    const frame = document.querySelector<HTMLElement>("[data-term] > [data-pane-frame]")!;
    const grid = document.querySelector<HTMLElement>("[data-live-terminal] > div")!;
    const f = frame.getBoundingClientRect();
    const g = grid.getBoundingClientRect();
    const spreads = [...getComputedStyle(frame).boxShadow.matchAll(/0px 0px 0px ([\d.]+)px inset/g)];
    return {
      left: g.left - f.left,
      right: f.right - g.right,
      frameWidth: Math.max(0, ...spreads.map((m) => Number(m[1]))),
      paneWidth: f.width,
      gridWidth: grid.clientWidth,
      cell: parseFloat(grid.style.getPropertyValue("--term-cell")),
    };
  });
}

/** The column count of the last resize sent to tmux. */
export function lastResizeCols(h: MockHandle): number | undefined {
  return liveTexts(h)
    .filter((s) => s.startsWith("{"))
    .map((s) => JSON.parse(s) as { type?: string; cols?: number })
    .filter((m) => m.type === "resize")
    .at(-1)?.cols;
}

/** Wait for the scroller to settle into forwarding (pinned) or reading mode. */
export async function expectScrollMode(page: Page, mode: "forward" | "read") {
  await expect
    .poll(() => scroller(page).getAttribute("class"))
    .toContain(mode === "forward" ? "overflow-hidden" : "overflow-y-auto");
}
