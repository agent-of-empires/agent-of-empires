// The MCP login dialog in a real browser: the real passphrase prompt a write raises, and that the pasted
// address leaves no trace in storage or the page URL. McpLogin.test.tsx pins the request payloads.

import type { Page } from "@playwright/test";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { test, expect } from "./helpers/mockedTest";

const AUTH_URL = "https://auth.example.test/authorize?client_id=c1&state=SAMPLE-STATE";
const REDIRECT = "http://127.0.0.1:1/callback?code=SAMPLE-CODE-1234&state=SAMPLE-STATE";

/** The first complete asks for the passphrase. */
async function openMcpSettings(page: Page) {
  const completes: unknown[] = [];
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/mcp/servers",
    (r) =>
      r.fulfill({
        json: {
          agent: "fake-agent",
          effective: [
            {
              name: "docs",
              transport: "http",
              url: "https://docs.example.test/mcp",
              provenance: "global",
              loginId: "a".repeat(64),
              loginAction: "log_in",
              loginSupport: "required",
            },
          ],
          keptOnRemoval: [],
          disabled: [],
          conflicts: [],
          driftPaused: false,
          nativeStore: "/h/.claude.json",
        },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/auth",
    (r) => r.fulfill({ json: { logins: [] } }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/auth/start",
    (r) => r.fulfill({ json: { attempt_id: "attempt-1", authorization_url: AUTH_URL, redirect_mode: "paste" } }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/auth/attempts/attempt-1",
    (r) => (r.request().method() === "DELETE" ? r.fulfill({ status: 204 }) : r.fallback()),
  );
  let elevate = true;
  await page.route(
    (url) => url.pathname === "/api/mcp/auth/complete",
    (r) => {
      completes.push(r.request().postDataJSON());
      if (elevate) {
        elevate = false;
        return r.fulfill({ status: 403, json: { error: "elevation_required" } });
      }
      return r.fulfill({ json: { id: "a".repeat(64), server: "docs", provenance: "global", verified: true } });
    },
  );
  await page.goto("/settings/mcp-servers");
  await expect(page.getByRole("button", { name: "log in docs" })).toBeVisible();
  return { completes };
}

test("a write that needs elevation raises the real passphrase prompt above the dialog", async ({ page }) => {
  const handle = await openMcpSettings(page);
  await page.getByRole("button", { name: "log in docs" }).click();
  const dialog = page.getByRole("dialog", { name: "Log in to docs" });
  await dialog.getByLabel("Address the browser ended up on").fill(REDIRECT);
  await page.keyboard.press("Enter");

  const passphrase = page.getByPlaceholder("Enter passphrase");
  await passphrase.click();
  await expect(passphrase).toBeFocused();
  const prompt = page.locator('[role="dialog"]').filter({ has: passphrase });
  await prompt.getByRole("button", { name: "Cancel" }).click();
  await expect(passphrase).toHaveCount(0);
  await expect(dialog.getByRole("alert")).toHaveText("Confirm your passphrase, then try again.");

  await dialog.getByRole("button", { name: "Complete login" }).click();
  await expect(dialog.getByText("Logged in. Structured sessions restart once idle.")).toBeVisible();
  expect(handle.completes).toEqual([
    { attempt_id: "attempt-1", redirect_url: REDIRECT },
    { attempt_id: "attempt-1", redirect_url: REDIRECT },
  ]);
  await expect(dialog.getByRole("button", { name: "Close" })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);
  await expect(page.getByRole("button", { name: "log in docs" })).toBeFocused();

  const traces = await page.evaluate(() =>
    JSON.stringify([{ ...localStorage }, { ...sessionStorage }, location.href, document.body.innerHTML]),
  );
  expect(traces).not.toContain("SAMPLE-CODE-1234");
  expect(traces).not.toContain("SAMPLE-STATE");
});
