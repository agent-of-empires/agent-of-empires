// A start asks for the sign-in, then for /api/about, then for what the page shows. It keeps its loading shape until then.
import { test, expect, waitForResponseBody } from "./helpers/mockedTest";

for (const [address, last] of [
  ["/", "/api/setup"],
  ["/session/s-1", "/api/sessions"],
] as const) {
  test(`the loading shape stays until ${address} opens`, async ({ page }) => {
    const steps = [];
    for (const path of ["/api/login/status", "/api/about", last]) {
      const asked = Promise.withResolvers<void>();
      const answer = Promise.withResolvers<void>();
      await page.route(
        (url) => url.pathname === path,
        async (route) => {
          asked.resolve();
          await answer.promise;
          await route.fallback();
        },
      );
      steps.push({ path, asked: asked.promise, answer: answer.resolve });
    }
    await page.goto(address, { waitUntil: "commit" });

    for (const { path, asked, answer } of steps) {
      await asked;
      // What the answer before changed is drawn by then.
      await page.evaluate(() => new Promise((done) => requestAnimationFrame(() => requestAnimationFrame(done))));
      await expect(page.locator("#root [class*=animate-pulse]").first(), `before ${path} answers`).toBeVisible();
      await expect(page.locator("#root .animate-fade-in"), "a fade would blink between two steps").toHaveCount(0);
      answer();
      await waitForResponseBody(page, path);
    }
    await expect(page.getByRole("button", { name: /New session/ }).first()).toBeVisible();
  });
}
