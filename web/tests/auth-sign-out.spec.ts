// Signing out from the topbar overflow menu brings the LoginPage back. The
// entry renders only when `loginRequired` is true, so /api/login/status reports
// an authenticated passphrase session and POST /api/logout is stubbed for
// App.tsx's handleLogout.

import { test, expect } from "./helpers/mockedTest";

test("topbar overflow menu signs the user out and clears the persisted ACP cache and the errors", async ({ page }) => {
  await page.route("**/api/login/status*", (r) =>
    r.fulfill({
      json: { required: true, authenticated: true, elevated: true, elevated_until_secs: 600 },
    }),
  );
  await page.route("**/api/login", (r) => r.fulfill({ json: { ok: true } }));
  await page.route("**/api/boom", (r) => r.fulfill({ status: 500, json: {} }));
  await page.route("**/api/logout", (r) => r.fulfill({ json: { ok: true } }));
  await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
    r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: [], workspace_ordering: [] },
    }),
  );

  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();

  const acpKeys = [
    "aoe:acp-state:v1:sign-out-session",
    "aoe:acp-pending:v1:sign-out-session:queued",
    "aoe:acp-pending-done:v1:sign-out-session:confirmed",
  ];
  await page.evaluate((keys) => {
    const entry = JSON.stringify({ savedAt: Date.now() });
    for (const key of keys) localStorage.setItem(key, entry);
  }, acpKeys);
  const storedAcpKeys = () =>
    page.evaluate((keys) => keys.filter((key) => localStorage.getItem(key) !== null), acpKeys);

  const draftKey = "aoe:file-draft:v1:sign-out-session /repo/notes.txt";
  await page.evaluate((key) => {
    sessionStorage.setItem(
      key,
      JSON.stringify({
        original: { content: "original", version: "v1", is_binary: false, truncated: false },
        text: "unsaved edit",
      }),
    );
    sessionStorage.setItem("unrelated-tab-storage", "keep");
  }, draftKey);

  await page.evaluate(() => fetch("/api/boom").then(() => {}));
  await expect(page.getByTestId("error-line")).toBeVisible();

  await page.getByRole("button", { name: "More options" }).click();
  expect(await storedAcpKeys()).toEqual(acpKeys);
  await page.getByRole("menuitem", { name: "Sign out" }).click();

  await expect(page.locator("input#passphrase")).toBeVisible();
  expect(await storedAcpKeys()).toEqual([]);
  expect(await page.evaluate((key) => sessionStorage.getItem(key), draftKey)).toBeNull();
  expect(await page.evaluate(() => sessionStorage.getItem("unrelated-tab-storage"))).toBe("keep");

  await page.locator("input#passphrase").fill("secret");
  await page.keyboard.press("Enter");
  await expect(page.getByRole("button", { name: "Go to dashboard" })).toBeVisible();
  await expect(page.getByTestId(/^error-(line|count)$/)).toHaveCount(0);
});
