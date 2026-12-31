import { test, expect, bootDashboard } from "../helpers/liveTest";

test("served dashboard matches the daemon's web build without a stale-dashboard banner", async ({ page, serve }) => {
  const aboutResponse = page.waitForResponse((response) => response.url().endsWith("/api/about") && response.ok());
  await bootDashboard(page, serve);
  const about = await (await aboutResponse).json();
  const entry = page.locator('script[type="module"][src]');
  await expect(entry).toHaveCount(1);
  const src = await entry.getAttribute("src");
  expect(src).not.toBeNull();
  const path = new URL(src!, page.url()).pathname;
  expect(path).toMatch(/^\/assets\/index-[^/]+\.js$/);
  expect(about.web_build_id).toEqual(expect.any(String));
  expect(about.web_build_id).toBe(path.split("/").at(-1));

  await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();
  // Observe the banner after the bootstrap read and the next paint.
  await page.evaluate(() => {
    const { promise, resolve } = Promise.withResolvers<void>();
    requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
    return promise;
  });
  await expect(page.getByRole("status", { name: "Dashboard update available", exact: true })).toHaveCount(0);
});
