// Tips of the day and telemetry pings.
import type { Page } from "@playwright/test";
import { test, expect } from "../helpers/liveTest";

type ApiJson = {
  enabled?: boolean;
} | null;
const fetchJson = (page: Page, path: string): Promise<ApiJson> =>
  page.evaluate(async (p) => {
    const res = await fetch(p, { cache: "no-store" });
    return res.ok ? res.json() : null;
  }, path);

async function openTopBarMenuItem(page: Page, name: string) {
  await page.getByRole("button", { name: "More options" }).click();
  await page.getByRole("menuitem", { name }).click();
}

// #2292: tip of the day, shared seen state with the TUI.
test.describe("tips", () => {
  test("tips: reopen from the menu and persist the startup toggle", async ({ page, serve }) => {
    await page.goto(serve.baseUrl);
    await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible({ timeout: 10_000 });
    await openTopBarMenuItem(page, "Tips");
    await expect(page.getByRole("heading", { name: "Tip of the day" })).toBeVisible();
    const checkbox = page.getByRole("checkbox", { name: "Show tips on startup" });
    await expect(checkbox).toBeChecked();

    const postShow = page.waitForResponse(
      (r) => r.url().includes("/api/tips/show") && r.request().method() === "POST",
      { timeout: 10_000 },
    );
    await checkbox.uncheck();
    expect((await postShow).status()).toBe(200);
    await page.getByRole("button", { name: "Close" }).click();

    await page.reload();
    await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible({ timeout: 10_000 });
    const tips = await fetchJson(page, "/api/tips");
    expect(tips === null ? true : tips.enabled).toBe(false);
    await openTopBarMenuItem(page, "Tips");
    await expect(page.getByRole("checkbox", { name: "Show tips on startup" })).not.toBeChecked();
  });
});

test.describe("telemetry signals", () => {
  type Ping = { surface?: string; form_factor?: string };
  /** Record `POST /api/telemetry/seen` bodies the page sends. */
  function captureSeenPings(page: Page): () => Ping[] {
    const pings: Ping[] = [];
    page.on("request", (req) => {
      const body = req.postData();
      if (req.method() === "POST" && req.url().includes("/api/telemetry/seen") && body) pings.push(JSON.parse(body));
    });
    return () => pings;
  }

  test("desktop and mobile-PWA clients report distinct form-factor classes", async ({ browser, serve }) => {
    // #1883. The mobile context forces the classifier's media queries instead of relying on emulation.
    const desktopCtx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
    const mobileCtx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      hasTouch: true,
      isMobile: true,
    });
    await mobileCtx.addInitScript(() => {
      const orig = window.matchMedia.bind(window);
      const forced: Record<string, boolean> = {
        "(display-mode: standalone)": true,
        "(pointer: coarse)": true,
        "(min-width: 768px)": false,
      };
      window.matchMedia = ((query: string) =>
        query in forced
          ? ({
              matches: forced[query],
              media: query,
              onchange: null,
              addListener: () => {},
              removeListener: () => {},
              addEventListener: () => {},
              removeEventListener: () => {},
              dispatchEvent: () => false,
            } as unknown as MediaQueryList)
          : orig(query)) as typeof window.matchMedia;
    });
    try {
      const desktopPage = await desktopCtx.newPage();
      const desktopPings = captureSeenPings(desktopPage);
      await desktopPage.goto(serve.baseUrl);
      const mobilePage = await mobileCtx.newPage();
      const mobilePings = captureSeenPings(mobilePage);
      await mobilePage.goto(serve.baseUrl);

      const hasPing = (pings: () => Ping[], formFactor: string) =>
        expect
          .poll(() => pings().some((p) => p.surface === "web" && p.form_factor === formFactor), {
            timeout: 10_000,
          })
          .toBe(true);
      await hasPing(desktopPings, "desktop");
      await hasPing(mobilePings, "mobile_pwa");
      expect(desktopPings().some((p) => p.form_factor === "mobile_pwa")).toBe(false);
    } finally {
      await desktopCtx.close();
      await mobileCtx.close();
    }
  });

  test("a read-only server fires no feature-usage signals", async ({ serveReadOnly, page }) => {
    const pings = captureSeenPings(page);
    const about = page.waitForResponse((r) => r.url().endsWith("/api/about") && r.status() === 200, {
      timeout: 10_000,
    });
    await page.goto(serveReadOnly.baseUrl);
    await about;
    await expect(page.getByText("This dashboard is in read-only mode.")).toBeVisible();
    expect(pings()).toHaveLength(0);
  });
});
