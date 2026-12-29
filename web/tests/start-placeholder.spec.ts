// A start asks for the sign-in, then for /api/about and /api/setup. The page keeps its loading shape through all three.
import { test, expect, waitForResponseBody } from "./helpers/mockedTest";

const ANSWERS = {
  "/api/login/status": { required: false, authenticated: true },
  "/api/about": { read_only: false },
  "/api/setup": { finished: true, deferred: false, agent_installed: true },
};

test("the loading shape stays until the dashboard opens", async ({ page }) => {
  const steps = [];
  for (const [path, json] of Object.entries(ANSWERS)) {
    const asked = Promise.withResolvers<void>();
    const answer = Promise.withResolvers<void>();
    await page.route(
      (url) => url.pathname === path,
      async (route) => {
        asked.resolve();
        await answer.promise;
        await route.fulfill({ json });
      },
    );
    steps.push({ path, asked: asked.promise, answer: answer.resolve });
  }
  await page.goto("/", { waitUntil: "commit" });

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
