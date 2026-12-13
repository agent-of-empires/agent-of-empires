// MCP login against the real Daemon and a loopback OAuth server. The consent page lives on another
// site (`localhost`) than the Daemon (`127.0.0.1`), so the browser comes back to the Daemon's callback
// without any Daemon cookie, as it does from a real authorization server.

import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Locator, Page } from "@playwright/test";
import { bootDashboard, test, expect } from "../helpers/liveTest";
import { appDirFor, resolveAoeBinary } from "../helpers/aoeServe";
import { startFakeOAuth, type FakeOAuth } from "../helpers/fakeOAuth";

let fake: FakeOAuth;
test.beforeEach(async () => {
  fake = await startFakeOAuth();
});
test.afterEach(async () => {
  await fake.close();
});

function seedServerAt(url: () => string) {
  return (seed: { home: string; xdg: string }) => {
    const appDir = appDirFor(seed.home, seed.xdg, resolveAoeBinary());
    mkdirSync(appDir, { recursive: true });
    writeFileSync(join(appDir, "mcp.json"), JSON.stringify({ mcpServers: { docs: { type: "http", url: url() } } }));
  };
}

const seedServers = seedServerAt(() => fake.resource);

async function logInThroughTheBrowser(page: Page, passphrase?: string): Promise<Locator> {
  const serveOrigin = new URL(page.url()).origin;
  await page.getByRole("button", { name: "check login docs" }).click();
  await page.getByRole("button", { name: "log in docs" }).click();
  const dialog = page.getByRole("dialog", { name: "Log in to docs" });
  if (passphrase) {
    await page.getByPlaceholder("Enter passphrase").fill(passphrase);
    await page.getByRole("button", { name: "Confirm" }).click();
    await expect(page.getByPlaceholder("Enter passphrase")).toHaveCount(0);
    await dialog.getByRole("button", { name: "Try again" }).click();
  }
  await expect(dialog.getByText("Waiting for the browser...")).toBeVisible();
  const [consent] = await Promise.all([
    page.context().waitForEvent("page"),
    dialog.getByRole("link", { name: "Open login page" }).click(),
  ]);
  await expect(consent.getByRole("button", { name: "Allow" })).toBeVisible();
  expect(new URL(consent.url()).hostname).toBe("localhost");
  const callback = consent.waitForRequest((request) => request.url().includes("/api/mcp/auth/callback"));
  await consent.getByRole("button", { name: "Allow" }).click();
  const headers = await (await callback).allHeaders();
  expect(headers["cookie"] ?? "").not.toMatch(/aoe_(token|session)=/);
  await expect.poll(() => new URL(consent.url()).origin).toBe(serveOrigin);
  const loggedInRow = consent.getByTestId("mcp-server-row").filter({ hasText: "docs" }).getByText("Logged in");
  if (passphrase) {
    await expect(consent.getByRole("button", { name: "New session" }).first()).toBeVisible();
    await expect(consent.getByPlaceholder("Enter passphrase")).toHaveCount(0);
    await consent.evaluate(() => {
      window.history.pushState({}, "", "/settings/mcp");
      window.dispatchEvent(new PopStateEvent("popstate"));
    });
  } else {
    // The callback page links the old /settings/mcp; the dashboard replaces it with the page that took it over.
    await expect(consent).toHaveURL(/\/settings\/mcp-servers$/);
  }
  await expect(loggedInRow).toBeVisible();
  await expect(dialog.getByText("Logged in. Running sessions need a respawn.")).toBeVisible();
  expect(fake.authorizedInitializes()).toBe(1);
  await consent.close();
  return dialog;
}

test("a token-mode Daemon finishes an MCP login from the browser's cross-site redirect, and logs out", async ({
  page,
  spawnServe,
}) => {
  const serve = await spawnServe({ authMode: "token", seedFn: seedServers });
  await page.goto(`${serve.baseUrl}/?token=${serve.authToken}`);
  await page.goto(`${serve.baseUrl}/settings/mcp-servers`);

  const dialog = await logInThroughTheBrowser(page);
  await dialog.getByRole("button", { name: "Close" }).click();
  const row = page.getByTestId("mcp-server-row").filter({ hasText: "docs" });
  await expect(row.getByText("Logged in")).toBeVisible();

  const traces = await page.evaluate(() =>
    JSON.stringify([{ ...localStorage }, { ...sessionStorage }, location.href, document.body.innerHTML]),
  );
  for (const secret of fake.issued()) expect(traces).not.toContain(secret);

  page.once("dialog", (confirm) => void confirm.accept());
  await row.getByRole("button", { name: "log out docs" }).click();
  await expect(row.getByRole("button", { name: "log in docs" })).toBeVisible();
});

test("a passphrase Daemon finishes an MCP login from the browser's cross-site redirect", async ({
  page,
  spawnServe,
}) => {
  const serve = await spawnServe({ authMode: "passphrase", preloginViaHarness: true, seedFn: seedServers });
  await bootDashboard(page, serve, "/settings/mcp");
  await logInThroughTheBrowser(page, serve.passphrase);
});

test("a server that asks for no login shows no login action, and an unreachable one offers Check login", async ({
  page,
  spawnServe,
}) => {
  await fake.close();
  fake = await startFakeOAuth({ protectedResource: false });
  const open = await spawnServe({ authMode: "token", seedFn: seedServers });
  await page.goto(`${open.baseUrl}/?token=${open.authToken}`);
  await page.goto(`${open.baseUrl}/settings/mcp-servers`);
  const row = page.getByTestId("mcp-server-row").filter({ hasText: "docs" });
  await expect(row).toBeVisible();
  await expect(row.getByTestId("mcp-login-unknown")).toHaveText("Not checked yet");
  await row.getByRole("button", { name: "check login docs" }).click();
  await expect(row.getByRole("button", { name: /^(log in|check login) docs$/ })).toHaveCount(0);
  await expect(row.getByTestId("mcp-login-unknown")).toHaveCount(0);

  const closedUrl = fake.resource;
  await fake.close();
  const gone = await spawnServe({ authMode: "token", seedFn: seedServerAt(() => closedUrl) });
  await page.goto(`${gone.baseUrl}/?token=${gone.authToken}`);
  await page.goto(`${gone.baseUrl}/settings/mcp-servers`);
  const goneRow = page.getByTestId("mcp-server-row").filter({ hasText: "docs" });
  await goneRow.getByRole("button", { name: "check login docs" }).click();
  await expect(goneRow.getByTestId("mcp-login-unknown")).toHaveText("The server could not be reached");
  await expect(goneRow.getByRole("button", { name: "check login docs" })).toBeVisible();
  await expect(goneRow.getByRole("button", { name: "log in docs" })).toHaveCount(0);
});
