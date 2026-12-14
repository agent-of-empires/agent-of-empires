// The MCP login dialog in a real browser: focus, Escape, the real passphrase prompt a write raises, and that
// the pasted address leaves no trace in storage or the page URL. McpLogin.test.tsx pins the request payloads.

import type { Page } from "@playwright/test";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { test, expect } from "./helpers/mockedTest";

const AUTH_URL = "https://auth.example.test/authorize?client_id=c1&state=SAMPLE-STATE";
const REDIRECT = "http://127.0.0.1:1/callback?code=SAMPLE-CODE-1234&state=SAMPLE-STATE";

async function openMcpSettings(page: Page, opts: { elevateFirstComplete?: boolean } = {}) {
  const completes: unknown[] = [];
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/mcp/servers",
    (r) =>
      r.fulfill({
        json: {
          agent: "claude",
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
  let elevate = opts.elevateFirstComplete ?? false;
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

test("the paste field takes focus, Escape closes and returns focus to Log in", async ({ page }) => {
  await openMcpSettings(page);
  const logIn = page.getByRole("button", { name: "log in docs" });
  await logIn.click();
  const dialog = page.getByRole("dialog", { name: "Log in to docs" });
  await expect(dialog.getByRole("link", { name: "Open login page" })).toHaveAttribute("href", AUTH_URL);
  await expect(dialog.getByRole("link", { name: "Open login page" })).toHaveAttribute("target", "_blank");
  const field = dialog.getByLabel("Address the browser ended up on");
  await expect(field).toBeFocused();
  await field.fill(REDIRECT);

  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(logIn).toBeFocused();

  await logIn.click();
  await expect(page.getByLabel("Address the browser ended up on")).toHaveValue("");
});

test("a write that needs elevation raises the real passphrase prompt above the dialog", async ({ page }) => {
  const handle = await openMcpSettings(page, { elevateFirstComplete: true });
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
  await expect(dialog.getByText("Logged in. Running sessions need a respawn.")).toBeVisible();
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

test("a daemon-mode login finishes by itself while the dialog waits, then focuses Close", async ({ page }) => {
  await openMcpSettings(page);
  await page.route(
    (url) => url.pathname === "/api/mcp/auth/start",
    (r) => r.fulfill({ json: { attempt_id: "attempt-1", authorization_url: AUTH_URL, redirect_mode: "daemon" } }),
  );
  let polls = 0;
  await page.route(
    (url) => url.pathname === "/api/mcp/auth/attempts/attempt-1",
    (r) => {
      polls += 1;
      return r.fulfill({ json: polls < 2 ? { status: "pending" } : { status: "logged_in", verified: true } });
    },
  );
  await page.getByRole("button", { name: "log in docs" }).click();
  const dialog = page.getByRole("dialog", { name: "Log in to docs" });
  await expect(dialog.getByText("Waiting for the browser...")).toBeVisible();
  await expect(dialog.getByLabel("Address the browser ended up on")).toHaveCount(0);
  await expect(dialog.getByText("Logged in. Running sessions need a respawn.")).toBeVisible();
  await expect(dialog.getByRole("button", { name: "Close" })).toBeFocused();
  expect(polls).toBeGreaterThanOrEqual(2);
});

test("Check login probes again and then offers Log in; a server that needs none shows no action", async ({ page }) => {
  let refreshed = false;
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/mcp/servers",
    (r) => {
      const refresh = new URL(r.request().url()).searchParams.get("refresh") === "true";
      refreshed ||= refresh;
      const row = (name: string, extra: Record<string, unknown>) => ({
        name,
        transport: "http",
        url: `https://${name}.example.test/mcp`,
        provenance: "global",
        loginId: name.padEnd(64, "a"),
        ...extra,
      });
      return r.fulfill({
        json: {
          agent: "claude",
          effective: [
            row(
              "docs",
              refresh
                ? { loginAction: "log_in", loginSupport: "required" }
                : { loginAction: "check_login", loginSupport: "unknown", loginSupportReason: "timeout" },
            ),
            row("open", { loginAction: "none", loginSupport: "not_required" }),
          ],
          keptOnRemoval: [],
          disabled: [row("paused", { loginAction: "log_in", loginSupport: "required" })],
          conflicts: [],
          driftPaused: false,
        },
      });
    },
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/auth",
    (r) => r.fulfill({ json: { logins: [] } }),
  );
  await page.goto("/settings/mcp-servers");
  await expect(page.getByTestId("mcp-login-unknown")).toHaveText("The server did not answer in time");
  await expect(page.getByRole("button", { name: "log in open" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "log in paused" })).toBeVisible();
  await page.getByRole("button", { name: "check login docs" }).click();
  await expect(page.getByRole("button", { name: "log in docs" })).toBeVisible();
  expect(refreshed).toBe(true);
});
