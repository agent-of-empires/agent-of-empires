import { test, expect } from "./helpers/mockedTest";
import { mockStructuredSessionApis, openStructuredViewFor } from "./helpers/structuredSessionMocks";
import { devices, type Page } from "@playwright/test";
import { composer, toastGapAboveComposer } from "./helpers/acp";

// #2011: on iOS regular Safari the layout viewport does not shrink when the
// soft keyboard opens, so the composer footer stayed pinned behind it. The fix
// reserves `keyboardHeight` as bottom padding on the structured-view root. Where
// innerHeight does shrink (iOS PWA, iOS 26 Safari, Android Chrome) that height
// is 0 and the dvh path is untouched.

test.use({ ...devices["iPhone 13"] });

const SESSION_ID = "sess-acp-kbd";
const TITLE = "acp-kbd";

async function setup(page: Page) {
  await mockStructuredSessionApis(page, { id: SESSION_ID, title: TITLE, projectPath: "/tmp/acp-kbd" });
}

const openStructuredSession = (page: Page) => openStructuredViewFor(page, TITLE);

// Override visualViewport.height (and optionally innerHeight) to mimic the soft
// keyboard, then fire the resize the hook listens for.
async function simulateKeyboardOpen(page: Page, keyboardPx: number, opts: { innerHeightShrinks?: boolean } = {}) {
  await page.evaluate(
    ({ keyboardPx, shrinkInner }) => {
      const vv = window.visualViewport;
      if (!vv) return;
      const newVvH = window.innerHeight - keyboardPx;
      Object.defineProperty(vv, "height", {
        get: () => newVvH,
        configurable: true,
      });
      Object.defineProperty(vv, "offsetTop", {
        get: () => 0,
        configurable: true,
      });
      if (shrinkInner) {
        Object.defineProperty(window, "innerHeight", {
          get: () => newVvH,
          configurable: true,
        });
      }
      vv.dispatchEvent(new Event("resize"));
    },
    { keyboardPx, shrinkInner: opts.innerHeightShrinks ?? false },
  );
}

async function rootPaddingBottom(page: Page): Promise<number> {
  return page.evaluate(() => {
    const root = document.querySelector<HTMLElement>('[data-testid="structured-view-root"]');
    return parseInt(root?.style.paddingBottom || "0") || 0;
  });
}

test.describe("Structured-view composer keyboard reservation (#2011)", () => {
  test("reserves keyboard height on iOS Safari, but not once the layout viewport shrinks (PWA / Android)", async ({
    page,
  }) => {
    await setup(page);
    await openStructuredSession(page);
    // No keyboard: the root carries no bottom reservation.
    expect(await rootPaddingBottom(page)).toBe(0);

    const root = await page.getByTestId("structured-view-root").elementHandle();
    expect(root).not.toBeNull();
    const reservation = () =>
      root!.evaluate((element) => ({
        connected: element.isConnected,
        padding: parseInt(element.style.paddingBottom || "0") || 0,
      }));
    // iOS regular Safari: visualViewport shrinks but innerHeight stays full, so the
    // root reserves ~keyboard height and the composer lifts above the keyboard.
    await simulateKeyboardOpen(page, 300);
    await expect.poll(async () => (await reservation()).padding).toBeGreaterThanOrEqual(250);
    await simulateKeyboardOpen(page, 300, { innerHeightShrinks: true });
    await expect.poll(reservation).toEqual({ connected: true, padding: 0 });
  });

  test("an error toast sits above the composer, and stays above it when the keyboard lifts it (#7098)", async ({
    page,
  }) => {
    await setup(page);
    await page.route("**/api/sessions/*/acp/prompt", (r) => r.fulfill({ status: 500, body: "the worker went away" }));
    await openStructuredSession(page);
    await composer(page).fill("fix the flaky build");
    // On a phone Enter adds a line; the button sends.
    await page.getByRole("button", { name: "Send message" }).click();
    await expect(page.getByTestId("toast-list")).toContainText("Server error 500");
    await expect.poll(() => toastGapAboveComposer(page)).toBeCloseTo(16, 0);
    // Folding the composer away moves it below the window without resizing it; the list drops to its corner and
    // comes back up with it.
    const clearance = () => page.evaluate(() => document.documentElement.style.getPropertyValue("--toast-clearance"));
    await page.getByTestId("composer-collapse-toggle").click();
    await expect.poll(clearance).toBe("0px");
    await page.getByTestId("composer-collapse-toggle").click();
    await expect.poll(() => toastGapAboveComposer(page)).toBeCloseTo(16, 0);
    // A window too short for the whole clearance caps it; once it grows back, the list is 1rem above again.
    const size = page.viewportSize()!;
    await page.setViewportSize({ ...size, height: 200 });
    await expect.poll(() => toastGapAboveComposer(page)).toBeLessThan(16);
    await page.setViewportSize(size);
    await expect.poll(() => toastGapAboveComposer(page)).toBeCloseTo(16, 0);
    // iOS Safari, typing again: the root reserves the keyboard's height, which moves the composer up without
    // resizing it.
    await composer(page).focus();
    await simulateKeyboardOpen(page, 300);
    await expect.poll(() => rootPaddingBottom(page)).toBeGreaterThanOrEqual(250);
    await expect.poll(() => toastGapAboveComposer(page)).toBeGreaterThanOrEqual(0);
  });
});
