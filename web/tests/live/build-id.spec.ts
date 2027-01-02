import type { ReplacedBinaryStatus, ServerAbout, UpdateStatus } from "../../src/lib/api";
import { test, expect, bootDashboard } from "../helpers/liveTest";

test("served dashboard matches the daemon's web build and warns when stale", async ({ page, serve }) => {
  const { origin } = new URL(serve.baseUrl);
  const aboutUrl = `${origin}/api/about`;
  const releaseUpdate: UpdateStatus = {
    update_check_mode: "notify",
    current_version: "1.0.0",
    latest_version: "2.0.0",
    update_available: true,
    release_url: null,
    error: null,
    dismissed_version: null,
  };
  await page.route(`${origin}/api/system/update-status`, (route) => route.fulfill({ json: releaseUpdate }));
  const scriptsServed = new Set<string>();
  page.on("response", (res) => {
    if (res.ok() && res.request().resourceType() === "script") scriptsServed.add(res.url());
  });
  const [aboutResponse] = await Promise.all([
    page.waitForResponse((res) => res.url() === aboutUrl && res.request().method() === "GET" && res.ok()),
    bootDashboard(page, serve),
  ]);
  const about: ServerAbout = await aboutResponse.json();
  await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();
  const scripts = await page
    .locator('script[type="module"][src]')
    .evaluateAll((nodes) => nodes.map((node) => (node as HTMLScriptElement).src));
  const entries = scripts
    .map((src) => new URL(src))
    .filter((url) => url.origin === origin && /^\/assets\/index-[A-Za-z0-9_-]+\.js$/.test(url.pathname));
  expect(entries, "hashed dashboard module entries").toHaveLength(1);
  const entry = entries[0]!;
  entry.hash = ""; // A URL fragment is not sent in the module's HTTP request.
  expect(scriptsServed, "the entry module was served to the browser").toContain(entry.href);
  const buildId = entry.pathname.slice("/assets/".length);
  expect(about.web_build_id, "live About must identify the served entry").toBe(buildId);

  const replaced: ReplacedBinaryStatus = {
    report_id: 1,
    app_version: about.version,
    build_version: about.version,
    schema_version: 2,
    daemon_build_version: about.version,
    daemon_schema_version: 1,
    can_restart: false,
    restarting: false,
    restart_failure: null,
  };
  const refreshAbout = () => page.evaluate(() => window.dispatchEvent(new Event("vite:preloadError")));
  let override: ServerAbout | null = { ...about, replaced_binary: replaced };
  await page.route(aboutUrl, (route) => (override ? route.fulfill({ json: override }) : route.continue()));

  const replacedBanner = page.getByRole("status", { name: "Out of date: the aoe binary was replaced", exact: true });
  const releaseBanner = page.getByRole("status", { name: `Update available: v${releaseUpdate.latest_version}` });
  const dashboardBanner = page.getByRole("status", { name: "Dashboard update available", exact: true });
  await refreshAbout();
  await expect(replacedBanner).toBeVisible();
  override = null;
  await refreshAbout();
  // The lower-priority release notice proves the real matching About cleared the
  // replaced marker without a dashboard warning or another banner masking it.
  await expect(releaseBanner).toBeVisible();

  override = { ...about, web_build_id: `index-stale-check-${buildId}` };
  await refreshAbout();
  await expect(dashboardBanner).toBeVisible();
  await expect(dashboardBanner).toContainText(`Dashboard updated to v${about.version}.`);
});
