// First-run surfaces and usage signals: Settings tab intros, tips of the day, and telemetry pings.

import { spawnSync } from "node:child_process";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { test, expect } from "../helpers/liveTest";
import { resolveAoeBinary, seedSessionViaAoeAdd } from "../helpers/aoeServe";
import { commitAll, initWorkingRepo, writeFiles } from "../helpers/gitFixture";

/** The tips auto-pop is suppressed for automated browsers; present as a real one. */
const presentAsRealBrowser = (page: Page) =>
  page.addInitScript(() => Object.defineProperty(navigator, "webdriver", { get: () => false }));

/** Skip first run so `/` opens the dashboard without the New Session form. */
async function deferSetup(page: Page, baseUrl: string) {
  const res = await page.request.patch(`${baseUrl}/api/setup`, { data: { deferred: true } });
  expect(res.ok(), "failed to defer first run").toBeTruthy();
}

type ApiJson = {
  tips?: { id: string; seen?: boolean }[];
  enabled?: boolean;
} | null;
const fetchJson = (page: Page, path: string): Promise<ApiJson> =>
  page.evaluate(async (p) => {
    const res = await fetch(p, { cache: "no-store" });
    return res.ok ? res.json() : null;
  }, path);

/** The intro folds the Daemon holds in synced web UI state. */
const storedIntros = (page: Page) =>
  page.evaluate(async () => {
    const res = await fetch("/api/app-state/web-ui-state", { cache: "no-store" });
    const state: Record<string, string> = res.ok ? await res.json() : {};
    return Object.fromEntries(Object.entries(state).filter(([k]) => k.startsWith("aoe-settings-intro-")));
  });

async function openTopBarMenuItem(page: Page, name: string) {
  await page.getByRole("button", { name: "More options" }).click();
  await page.getByRole("menuitem", { name }).click();
}

test("a Settings tab intro reads on a phone, folds into About, and stays folded on another Device", async ({
  page,
  serve,
}) => {
  // #4594
  const intro = page.getByRole("region", { name: "About this tab" });
  const about = page.getByRole("button", { name: "About this tab" });
  await deferSetup(page, serve.baseUrl);
  await page.setViewportSize({ width: 375, height: 800 });
  await page.goto(`${serve.baseUrl}/settings/worktrees`);
  await expect(intro).toBeVisible({ timeout: 10_000 });
  const box = await intro.boundingBox();
  expect(box && box.x >= 0 && box.x + box.width <= 375).toBe(true);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);

  const details = intro.getByRole("button", { name: "Details" });
  await details.focus();
  await page.keyboard.press("Enter");
  await expect(details).toHaveAttribute("aria-expanded", "true");
  await expect(intro.getByText(/path template expands/)).toBeVisible();
  await intro.getByRole("button", { name: "Got it" }).click();
  await expect(about).toBeVisible();
  await expect.poll(() => storedIntros(page)).toEqual({ "aoe-settings-intro-worktree": "folded" });
  // Drop this browser's copy so only the Daemon's can fold it again, as on another Device.
  await page.evaluate(() => localStorage.removeItem("aoe-settings-intro-worktree"));
  await page.reload();
  await expect(about).toBeVisible({ timeout: 10_000 });
  await expect(intro).toBeHidden();
});

test("a read-only dashboard keeps a Settings intro fold on the device across a reload", async ({
  serveReadOnly,
  page,
}) => {
  const intro = page.getByRole("region", { name: "About this tab" });
  const about = page.getByRole("button", { name: "About this tab" });
  await page.goto(`${serveReadOnly.baseUrl}/settings/worktrees`);
  await expect(intro).toBeVisible({ timeout: 10_000 });
  await intro.getByRole("button", { name: "Got it" }).click();
  await expect(about).toBeVisible();
  // The Daemon refuses the write, so the fold lives only in this browser's device key.
  expect(await storedIntros(page)).toEqual({});
  expect(await page.evaluate(() => localStorage.getItem("aoe-local-settings-intro-worktree"))).toBe("folded");
  await page.reload();
  await expect(about).toBeVisible({ timeout: 10_000 });
  await expect(intro).toBeHidden();
});

// #2292: tip of the day, shared seen state with the TUI.
test.describe("tips", () => {
  const PWA_TIP = "Install the dashboard as an app";

  test("tips: auto-pops on startup and marks the shown tip seen", async ({ page, spawnServe }) => {
    // Tips wait until the user has created five Sessions.
    const serve = await spawnServe({
      seedFn: (env) => {
        for (let i = 0; i < 5; i++) seedSessionViaAoeAdd({ title: `tips-anchor-${i}`, subdir: `project-${i}` })(env);
      },
    });
    await presentAsRealBrowser(page);
    await deferSetup(page, serve.baseUrl);
    const postSeen = page.waitForResponse(
      (r) => r.url().includes("/api/app-state/tip-seen") && r.request().method() === "POST",
      { timeout: 15_000 },
    );
    await page.goto(serve.baseUrl);

    await expect(page.getByRole("heading", { name: "Tip of the day" })).toBeVisible({ timeout: 15_000 });
    await expect(page.getByRole("heading", { name: PWA_TIP })).toBeVisible();
    // The TUI-only tip never appears on the web.
    await expect(page.getByText("Reuse the selected session's settings")).toBeHidden();
    await expect(page.getByText(/Tip 1 of \d+/)).toBeVisible();

    expect((await postSeen).status()).toBe(200);
    await page.getByRole("button", { name: "Close" }).click();
    await page.reload();
    await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible({ timeout: 10_000 });
    // The POST returns before config.toml is flushed.
    await expect
      .poll(
        () =>
          fetchJson(page, "/api/tips").then(
            (data) => data?.tips?.find((t) => t.id === "install-dashboard-pwa")?.seen === true,
          ),
        { timeout: 10_000 },
      )
      .toBe(true);
  });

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

  test("opening a session and its diff fires the diff_panel and web_terminal signals", async ({ page, spawnServe }) => {
    // #1881
    const serve = await spawnServe({
      seedFn: ({ home, env }) => {
        const projectDir = initWorkingRepo(join(home, "project"), env).path;
        writeFiles(projectDir, { "src/a.ts": "export const a = 1;\n" });
        commitAll(projectDir, "baseline", env);
        // An uncommitted edit gives the diff panel something to show.
        writeFiles(projectDir, { "src/a.ts": "export const a = 11;\n" });
        const addRes = spawnSync(resolveAoeBinary(), ["add", projectDir, "-t", "usage-signals", "-c", "claude"], {
          env,
        });
        if (addRes.status !== 0) {
          throw new Error(`aoe add failed: status=${addRes.status} stderr=${addRes.stderr?.toString() ?? "<none>"}`);
        }
      },
    });
    const pings = captureSeenPings(page);
    await page.goto(`${serve.baseUrl}/`);
    const sessionRow = page.getByRole("link").filter({ hasText: "usage-signals" }).first();
    await expect(sessionRow).toBeVisible({ timeout: 10_000 });
    await sessionRow.click();
    // Diff starts closed; the signal fires once it shows.
    await page.getByTestId("right-dock-toggle").first().click();
    for (const surface of ["web_terminal", "diff_panel"]) {
      await expect.poll(() => pings().some((p) => p.surface === surface), { timeout: 10_000 }).toBe(true);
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
