import type { Page, WebSocketRoute } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSessionShellApis, mockStaticApis } from "./helpers/apiMocks";
import { mockSessionsList, sessionResponse } from "./helpers/sessions";
import { DELAYED_AFTER_MS } from "../src/hooks/useLiveUpdatesStatus";

const TEXT = "Live updates are delayed";
// The dashboard's grace before saying so, plus room for the poll and a render.
const SHOWN_WITHIN = DELAYED_AFTER_MS + 5_000;

type Evidence = { t: number; event: string; socket?: number; code?: number }[];

/** Records, in the page, each status-stream socket's construct, open and close, and each time the header status
 *  appears or goes, so a failure can say which happened. Test-side only: the shipped app has no hook for it. */
async function recordEvidence(page: Page) {
  await page.addInitScript(() => {
    const log: { t: number; event: string; socket?: number; code?: number }[] = [];
    (window as unknown as { __liveUpdatesEvidence: typeof log }).__liveUpdatesEvidence = log;
    const note = (event: string, extra: { socket?: number; code?: number } = {}) =>
      log.push({ t: Math.round(performance.now()), event, ...extra });
    // Playwright's routeWebSocket installs its own WebSocket class, before or after this script; wrap whichever
    // class is current when the app constructs a socket.
    let current = globalThis.WebSocket;
    let wrappedFor: typeof WebSocket | null = null;
    let wrapped: typeof WebSocket = current;
    let sockets = 0;
    Object.defineProperty(globalThis, "WebSocket", {
      configurable: true,
      set(value: typeof WebSocket) {
        current = value;
      },
      get() {
        if (wrappedFor !== current) {
          const Base = current;
          wrapped = class extends Base {
            constructor(url: string | URL, protocols?: string | string[]) {
              super(url, protocols);
              if (!String(url).endsWith("/api/sessions/status/ws")) return;
              const socket = ++sockets;
              note("construct", { socket });
              this.addEventListener("open", () => note("open", { socket }));
              this.addEventListener("close", (e) => note("close", { socket, code: e.code }));
            }
          };
          wrappedFor = Base;
        }
        return wrapped;
      },
    });
    const watch = () => {
      let shown = false;
      const check = () => {
        const now = [...document.querySelectorAll("header [role=status], [role=status] button[aria-expanded]")].some(
          (el) =>
            (el.textContent ?? "").includes("Live updates are delayed") ||
            el.getAttribute("aria-label") === "Live updates are delayed",
        );
        if (now !== shown) note(now ? "status shown" : "status gone");
        shown = now;
      };
      new MutationObserver(check).observe(document.documentElement, {
        childList: true,
        subtree: true,
        characterData: true,
      });
      check();
    };
    if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", watch);
    else watch();
  });
}

/** The sessions poll answers while the status stream's upgrade is refused until `accept()`. */
async function streamRefused(page: Page, sessions: ReturnType<typeof sessionResponse>[] = []) {
  const stream = { dials: 0, refuse: true, open: [] as WebSocketRoute[] };
  await recordEvidence(page);
  await mockStaticApis(page);
  await mockSessionsList(page, () => sessions);
  await page.routeWebSocket(/\/api\/sessions\/status\/ws$/, async (ws) => {
    stream.dials++;
    if (stream.refuse) await ws.close();
    else stream.open.push(ws);
  });
  return stream;
}

test.describe("Live updates delayed", () => {
  test.afterEach(async ({ page }, testInfo) => {
    if (testInfo.status === testInfo.expectedStatus) return;
    const evidence = await page
      .evaluate(() => (window as unknown as { __liveUpdatesEvidence?: Evidence }).__liveUpdatesEvidence ?? null)
      .catch(() => null);
    await testInfo.attach("live-updates-evidence", {
      body: JSON.stringify(evidence, null, 2),
      contentType: "application/json",
    });
  });

  test("a refused stream with the API up shows the header status; Reconnect redials, Dismiss holds until the next drop", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 1280, height: 720 });
    const stream = await streamRefused(page);
    await page.goto("/");
    await expect.poll(() => stream.dials).toBeGreaterThan(0);
    const status = page.locator("header").getByRole("status").filter({ hasText: TEXT });
    await expect(status).toHaveCount(0);
    await expect(status).toBeVisible({ timeout: SHOWN_WITHIN });
    await expect(page.getByRole("alert")).toHaveCount(0);

    // Reconnect dials now rather than at the backoff's next step, and an accepted stream clears it.
    stream.refuse = false;
    const before = stream.dials;
    await status.getByRole("button", { name: "Reconnect" }).click();
    await expect.poll(() => stream.dials, { timeout: 2_000 }).toBe(before + 1);
    await expect(status).toHaveCount(0);

    // The next drop is a new episode; Dismiss hides it and it stays hidden while the stream stays down.
    stream.refuse = true;
    await stream.open.at(-1)!.close();
    await expect(status).toBeVisible({ timeout: SHOWN_WITHIN });
    await status.getByRole("button", { name: "Dismiss" }).click();
    await expect(status).toHaveCount(0);
    const dismissedAt = stream.dials;
    await expect.poll(() => stream.dials, { timeout: SHOWN_WITHIN }).toBeGreaterThan(dismissedAt);
    await expect(status).toHaveCount(0);
  });

  const BOARD = {
    plugin_id: "acme.kit",
    id: "board",
    title: "Quarterly release planning board for every team",
    icon: "kanban",
    url: "/api/plugins/acme.kit/pages/board",
    capabilities: ["session.read"],
    split_view: true,
  };
  for (const { name, url, controls } of [
    { name: "Settings, opened while it shows,", url: "/", controls: [] },
    {
      name: "a plugin page with a Session in the split",
      url: "/plugins/acme.kit/board?session=s-1",
      controls: ["Split view", "Toggle terminal pane", "Panes"],
    },
  ]) {
    test(`${name} keeps its header controls beside the status, a dot below 1024px`, async ({ page }) => {
      await page.setViewportSize({ width: url === "/" ? 768 : 1024, height: 800 });
      // First, as it also answers the status stream.
      await mockSessionShellApis(page);
      await streamRefused(page, [sessionResponse({ id: "s-1", title: "alpha", project_path: "/repo" })]);
      await page.route("**/api/plugins/ui-state", (r) =>
        r.fulfill({ json: { entries: [], notifications: [], pages: [BOARD] } }),
      );
      await page.route(`**${BOARD.url}/ticket`, (r) => r.fulfill({ status: 204 }));
      await page.route(`**${BOARD.url}`, (r) => r.fulfill({ contentType: "text/html", body: "<p>board</p>" }));
      await page.addInitScript(() => {
        if (window.origin !== "null") localStorage.setItem("aoe-plugin-page-split:acme.kit/board", "true");
      });
      await page.goto(url);
      const header = page.getByRole("banner");
      const dot = header.getByRole("button", { name: TEXT });
      await expect(header.getByText(TEXT)).toBeVisible({ timeout: SHOWN_WITHIN });
      if (url === "/") await page.getByRole("button", { name: "Settings", exact: true }).click();
      for (const width of [768, 1023, 1024, 768]) {
        await page.setViewportSize({ width, height: 800 });
        const status = width < 1024 ? dot : header.getByRole("button", { name: "Dismiss" });
        const named = ["Back", ...controls, "More options"].map((n) =>
          header.getByRole("button", { name: n, exact: true }),
        );
        for (const control of [...named, status]) {
          await expect(control, `at ${width}px`).toBeInViewport({ ratio: 1 });
          // Checks that nothing covers it.
          await control.click({ trial: true });
        }
      }
      await dot.click();
      const popover = page.getByRole("dialog", { name: TEXT });
      await expect(popover).toBeInViewport({ ratio: 1 });
      await popover.getByRole("button", { name: "Dismiss" }).click();
      await expect(dot).toHaveCount(0);
    });
  }

  test("on a full page, focus follows the status between its notice and its dot, and stays put elsewhere", async ({
    page,
  }) => {
    const narrow = () => page.setViewportSize({ width: 1023, height: 800 });
    const widen = () => page.setViewportSize({ width: 1024, height: 800 });
    await widen();
    await streamRefused(page);
    await page.goto("/settings");
    const header = page.getByRole("banner");
    const reconnect = header.getByRole("button", { name: "Reconnect" });
    const dot = header.getByRole("button", { name: TEXT });
    const more = header.getByRole("button", { name: "More options" });
    await expect(reconnect).toBeVisible({ timeout: SHOWN_WITHIN });

    await reconnect.focus();
    await narrow();
    await expect(dot).toBeFocused();
    await widen();
    await expect(reconnect).toBeFocused();

    await narrow();
    await dot.press("Enter");
    await page.getByRole("dialog", { name: TEXT }).getByRole("button", { name: "Dismiss" }).focus();
    await widen();
    await expect(reconnect).toBeFocused();

    await more.focus();
    await narrow();
    await expect(dot).toBeVisible();
    await expect(more).toBeFocused();
    await widen();
    await expect(reconnect).toBeVisible();
    await expect(more).toBeFocused();
  });

  test("a phone shows a dot named for the status, which opens Reconnect and Dismiss", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await streamRefused(page);
    await page.goto("/");
    const dot = page.getByRole("button", { name: TEXT });
    await expect(dot).toBeVisible({ timeout: SHOWN_WITHIN });
    await dot.click();
    const popover = page.getByRole("dialog", { name: TEXT });
    await expect(popover.getByRole("button", { name: "Reconnect" })).toBeVisible();
    await popover.getByRole("button", { name: "Dismiss" }).click();
    await expect(dot).toHaveCount(0);
  });

  test("on a 320px phone the popover fits, takes taps, and keeps keyboard focus in the header", async ({ page }) => {
    await page.setViewportSize({ width: 320, height: 640 });
    await streamRefused(page);
    await page.goto("/");
    const dot = page.getByRole("button", { name: TEXT });
    await expect(dot).toBeVisible({ timeout: SHOWN_WITHIN });
    await dot.click();
    const popover = page.getByRole("dialog", { name: TEXT });
    const box = (await popover.boundingBox())!;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(320);
    // Its text is not pointer-transparent, so a tap there is not an outside tap.
    await popover.getByText(TEXT).click();
    await expect(popover).toBeVisible();

    await popover.getByRole("button", { name: "Reconnect" }).focus();
    await page.keyboard.press("Escape");
    await expect(popover).toHaveCount(0);
    await expect(dot).toBeFocused();

    await dot.press("Enter");
    await popover.getByRole("button", { name: "Dismiss" }).focus();
    await page.keyboard.press("Enter");
    await expect(dot).toHaveCount(0);
    expect(await page.evaluate(() => document.activeElement?.closest("header") !== null)).toBe(true);
  });

  test("on a phone with an active Session, Dismiss hands focus past the hidden desktop controls", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await streamRefused(page, [sessionResponse({ id: "s-1", title: "alpha", project_path: "/repo" })]);
    await page.goto("/session/s-1");
    const dot = page.getByRole("button", { name: TEXT });
    await expect(dot).toBeVisible({ timeout: SHOWN_WITHIN });
    // The case under test: a desktop-only control follows the notice in the header, rendered but hidden.
    await expect(page.getByTestId("right-dock-toggle")).toBeAttached();
    await expect(page.getByTestId("right-dock-toggle")).toBeHidden();

    await dot.press("Enter");
    await page.getByRole("dialog", { name: TEXT }).getByRole("button", { name: "Dismiss" }).focus();
    await page.keyboard.press("Enter");
    await expect(dot).toHaveCount(0);
    const focused = page.locator("header :focus");
    await expect(focused).toHaveCount(1);
    await expect(focused).toBeVisible();
  });
});
