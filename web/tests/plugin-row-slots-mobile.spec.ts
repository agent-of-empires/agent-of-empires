// A Home pane's linked title wraps on a phone. Real CSS at a mobile viewport, which jsdom cannot reproduce.

import { test, expect } from "./helpers/mockedTest";
import { sessionResponse as baseSession } from "./helpers/sessions";
import { mockStaticApis } from "./helpers/apiMocks";
import { Page } from "@playwright/test";

const sessionResponse = () =>
  baseSession({
    id: "s1",
    title: "s1",
    project_path: "/tmp/repo",
    created_at: "2025-01-01T00:00:00Z",
    branch: "feature/x",
    urgent: false,
  });

async function mockApis(page: Page, entries: unknown[]) {
  await mockStaticApis(page);
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: [sessionResponse()], workspace_ordering: ["/tmp/repo::feature/x"] },
    });
  });
  await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries, notifications: [] } }));
}

test("a Home pane's linked title wraps instead of being cut off", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const title = "Nightly build of the payments service on the staging cluster: two checks failed";
  const payload = { title, body: "Last run 04:10", href: "/plugins/acme.kit/board" };
  await mockApis(page, [{ plugin_id: "acme.kit", slot: "home-pane", id: "nightly", payload }]);
  await page.goto("/");
  const text = page.getByRole("link", { name: title }).getByText(title);
  await expect(text).toBeVisible();
  expect(await text.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
});
