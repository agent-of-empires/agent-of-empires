// MCP server toggles against the real server: a global default and a Session override persist across a reload.

import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect } from "../helpers/liveTest";
import { appDirFor, resolveAoeBinary, seedSessionViaAoeAdd } from "../helpers/aoeServe";
import { enableStructuredViewAndWait, sessionIdByTitle } from "../helpers/acp";

const DOCS_SERVER = `
import { createInterface } from "node:readline";
const tools = [
  { name: "search", inputSchema: { type: "object" }, annotations: { readOnlyHint: true } },
  { name: "publish", inputSchema: { type: "object" } },
];
createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method } = JSON.parse(line);
  if (id === undefined) return;
  const result = method === "tools/list" ? { tools } : {};
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, result }) + "\\n");
});
`;

test("tool switches of a Session persist across a reload", async ({ page, spawnServe }) => {
  const seedSession = seedSessionViaAoeAdd({ title: "mcp-tool-session" });
  const serve = await spawnServe({
    acp: true,
    seedFn: (seed) => {
      const appDir = appDirFor(seed.home, seed.xdg, resolveAoeBinary());
      mkdirSync(appDir, { recursive: true });
      const script = join(appDir, "docs-server.mjs");
      writeFileSync(script, DOCS_SERVER);
      const docs = { command: process.execPath, args: [script] };
      writeFileSync(join(appDir, "mcp.json"), JSON.stringify({ mcpServers: { docs } }));
      seedSession(seed);
    },
  });
  const sessionId = await sessionIdByTitle(serve.baseUrl, "mcp-tool-session");
  await enableStructuredViewAndWait(serve.baseUrl, sessionId, 30_000, serve.home);

  const row = page.getByTestId("sidebar-session-row");
  const dialog = page.getByRole("dialog", { name: "MCP servers" });
  const openTools = async () => {
    await expect(row).toContainText("mcp-tool-session", { timeout: 10_000 });
    await row.click({ button: "right" });
    await page.getByTestId("sidebar-context-menu-more").click();
    await page.getByTestId("sidebar-context-menu-mcp-servers").click();
    await dialog.getByRole("button", { name: "Tools of docs" }).click();
  };
  const choice = (name: string, label: string) =>
    dialog.getByRole("group", { name: `${name} of docs at this layer` }).getByRole("button", { name: label });

  await page.goto(`${serve.baseUrl}/`);
  await openTools();
  await choice("write tools", "Off").click();
  await choice("publish", "On").click();
  await expect(choice("publish", "On")).toHaveAttribute("aria-pressed", "true");
  await dialog.screenshot({ path: test.info().outputPath("session-tool-switches.png") });

  await page.reload();
  await openTools();
  await expect(choice("write tools", "Off")).toHaveAttribute("aria-pressed", "true");
  await expect(choice("publish", "On")).toHaveAttribute("aria-pressed", "true");
  await expect(choice("search", "Inherit")).toHaveAttribute("aria-pressed", "true");

  await page.goto(`${serve.baseUrl}/settings/mcp-servers`);
  await page.getByRole("button", { name: "Tools of docs" }).click();
  await expect(page.getByRole("group", { name: "publish of docs at this layer" })).toBeVisible();
  await page.screenshot({ path: test.info().outputPath("settings-tool-switches.png"), fullPage: true });
});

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
