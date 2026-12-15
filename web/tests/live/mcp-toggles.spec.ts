// MCP server toggles against the real server: a global default and a Session override persist across a reload.

import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect } from "../helpers/liveTest";
import { appDirFor, resolveAoeBinary, seedSessionViaAoeAdd } from "../helpers/aoeServe";
import { enableStructuredViewAndWait, sessionIdByTitle } from "../helpers/acp";

test("a global MCP server switched off stays on for the Session that overrides it", async ({ page, spawnServe }) => {
  const seedSession = seedSessionViaAoeAdd({ title: "mcp-toggle-session" });
  const serve = await spawnServe({
    acp: true,
    seedFn: (seed) => {
      const appDir = appDirFor(seed.home, seed.xdg, resolveAoeBinary());
      mkdirSync(appDir, { recursive: true });
      writeFileSync(join(appDir, "mcp.json"), JSON.stringify({ mcpServers: { docs: { command: "mcp-docs" } } }));
      seedSession(seed);
    },
  });
  const sessionId = await sessionIdByTitle(serve.baseUrl, "mcp-toggle-session");
  await enableStructuredViewAndWait(serve.baseUrl, sessionId, 30_000, serve.home);

  await page.goto(`${serve.baseUrl}/settings/mcp-servers`);
  const globalDocs = page.getByTestId("mcp-server-row").filter({ hasText: "mcp-docs" });
  const globalChoices = globalDocs.getByRole("group", { name: "docs at this layer" });
  await expect(globalDocs).toContainText("On, by default");
  await globalChoices.getByRole("button", { name: "Off" }).click();
  await expect(globalDocs).toContainText("Off, set here");
  await expect(globalDocs.locator("span[data-tone='primary']", { hasText: "Off" })).toBeVisible();
  await expect(globalChoices.getByRole("button", { name: "Off" })).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId("mcp-toggle-docs")).toHaveCount(0);

  await page.goto(`${serve.baseUrl}/`);
  const row = page.getByTestId("sidebar-session-row");
  await expect(row).toContainText("mcp-toggle-session", { timeout: 10_000 });
  await row.click({ button: "right" });
  await page.getByTestId("sidebar-context-menu-more").click();
  await page.getByTestId("sidebar-context-menu-mcp-servers").click();
  const dialog = page.getByRole("dialog", { name: "MCP servers" });
  const sessionDocs = dialog.getByTestId("mcp-toggle-docs");
  await expect(sessionDocs).toContainText("Off, from global");
  await sessionDocs.getByRole("button", { name: "On" }).click();
  await expect(sessionDocs).toContainText("On, set here (inherits Off from global)");

  await page.reload();
  await expect(row).toContainText("mcp-toggle-session", { timeout: 10_000 });
  await row.click({ button: "right" });
  await page.getByTestId("sidebar-context-menu-more").click();
  await page.getByTestId("sidebar-context-menu-mcp-servers").click();
  await expect(sessionDocs).toContainText("On, set here (inherits Off from global)");
  await expect(sessionDocs.getByRole("button", { name: "On" })).toHaveAttribute("aria-pressed", "true");

  await page.goto(`${serve.baseUrl}/settings/mcp-servers`);
  await expect(globalDocs).toContainText("Off, set here");
  await expect(globalChoices.getByRole("button", { name: "Off" })).toHaveAttribute("aria-pressed", "true");
});
