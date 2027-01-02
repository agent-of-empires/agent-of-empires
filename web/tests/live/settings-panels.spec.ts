// Settings panels backed by the real server: MCP servers, skills, plugins, and profile overrides.

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import {
  test,
  expect,
  authHeaders,
  bootDashboard,
  confirmPassphraseElevation,
  type ServeHandle,
} from "../helpers/liveTest";

test.describe("MCP servers", () => {
  test("MCP panel shows native servers with provenance and redacts secrets", async ({ page, spawnServe }) => {
    // #1996
    const serve = await spawnServe({
      seedFn: ({ home }) =>
        writeFileSync(
          join(home, ".claude.json"),
          JSON.stringify({
            mcpServers: {
              fs: { command: "mcp-fs", args: ["--root", "."], env: { TOKEN: "SUPER_SECRET_DO_NOT_LEAK" } },
              remote: {
                type: "http",
                url: "https://example/mcp",
                headers: { Authorization: "Bearer HEADER_SECRET_DO_NOT_LEAK" },
              },
            },
          }),
        ),
    });
    await page.goto(`${serve.baseUrl}/settings/mcp-servers`);
    const panel = page.getByTestId("mcp-panel");
    await expect(panel).toBeVisible();
    await expect(panel.getByText("fs", { exact: true })).toBeVisible();
    await expect(panel.getByText("remote", { exact: true })).toBeVisible();
    await expect(panel.getByText("agent-native:claude").first()).toBeVisible();
    // Secret values never render; their names do.
    await expect(panel).not.toContainText("SUPER_SECRET_DO_NOT_LEAK");
    await expect(panel).not.toContainText("HEADER_SECRET_DO_NOT_LEAK");
    await expect(panel).toContainText("TOKEN");
    await expect(panel).toContainText("Authorization");
  });
});

test("MCP panel adds, edits, and deletes an AoE-owned server and never shows secrets", async ({ page, spawnServe }) => {
  // #3045
  const serve = await spawnServe({
    seedFn: ({ home }) =>
      writeFileSync(join(home, ".claude.json"), JSON.stringify({ mcpServers: { native: { command: "n" } } })),
  });
  await page.goto(`${serve.baseUrl}/settings/mcp-servers`);
  const panel = page.getByTestId("mcp-panel");
  await expect(panel.getByText("native", { exact: true })).toBeVisible();
  // Agent-native rows are read-only.
  await expect(panel.getByLabel("edit native")).toHaveCount(0);

  await panel.getByRole("button", { name: "Add server" }).click();
  const dialog = page.getByRole("dialog", { name: "Add MCP server" });
  await dialog.getByLabel("Name").fill("fs");
  await dialog.getByLabel("Command").fill("mcp-fs");
  await dialog.getByRole("button", { name: "Add env" }).click();
  await dialog.getByLabel("env name 1").fill("TOKEN");
  await dialog.getByLabel("env value 1").fill("SUPER_SECRET_DO_NOT_LEAK");
  await dialog.getByRole("button", { name: "Save" }).click();
  await expect(dialog).toBeHidden();

  // Persisted: a fresh load still lists it as AoE-owned, with the secret name only.
  await page.reload();
  const row = panel.getByText("fs", { exact: true });
  await expect(row).toBeVisible();
  await expect(panel).toContainText("TOKEN");
  await expect(panel).not.toContainText("SUPER_SECRET_DO_NOT_LEAK");

  // Edit the command, leaving the secret untouched.
  await panel.getByLabel("edit fs").click();
  const edit = page.getByRole("dialog", { name: "Edit MCP server fs" });
  await edit.getByLabel("Command").fill("mcp-fs2");
  await edit.getByRole("button", { name: "Save" }).click();
  await expect(edit).toBeHidden();
  await expect(panel).toContainText("mcp-fs2");
  await expect(panel).toContainText("TOKEN");

  page.once("dialog", (d) => d.accept());
  await panel.getByLabel("delete fs").click();
  await expect(panel.getByText("fs", { exact: true })).toHaveCount(0);
  await expect(panel.getByText("native", { exact: true })).toBeVisible();
});

test("skills panel adopts, edits, creates, and deletes skills", async ({ page, spawnServe }) => {
  // #3050
  const original = "---\nname: Review\ndescription: Review code carefully\n---\n\nOriginal body\n";
  const serve = await spawnServe({
    seedFn: ({ home }) => {
      const skill = join(home, ".claude", "skills", "review");
      mkdirSync(skill, { recursive: true });
      writeFileSync(join(skill, "SKILL.md"), original);
    },
  });
  // #3263: the update banner is also role=status, so force it on to keep status queries honest.
  await page.route("**/api/system/update-status", (route) =>
    route.fulfill({
      json: {
        update_check_mode: "notify",
        current_version: "0.0.1",
        latest_version: "99.0.0",
        update_available: true,
        release_url: null,
        error: null,
        dismissed_version: null,
      },
    }),
  );
  const notice = (text: string) => page.getByRole("status").filter({ hasText: text });
  const content = page.getByLabel("SKILL.md content");

  await page.goto(`${serve.baseUrl}/settings/skills`);
  await expect(page.getByRole("status", { name: /^Update available/ })).toBeVisible();
  await expect(page.getByRole("heading", { name: "Skills Library" })).toBeVisible();
  // Anchored: the "Preview" toggle also contains "review".
  await page.getByRole("button", { name: /^review/i }).click();
  await expect(page.getByText("claude-user").first()).toBeVisible();
  await expect(content).toHaveAttribute("readonly", "");

  await page.getByRole("button", { name: "Adopt into AoE" }).click();
  await expect(notice("adopted")).toBeVisible();
  await expect(content).not.toHaveAttribute("readonly");
  expect(readFileSync(join(serve.home, ".claude", "skills", "review", "SKILL.md"), "utf8")).toBe(original);

  const edited = "---\nname: Review\ndescription: Updated review\n---\n\nEdited body\n";
  await content.fill(edited);
  await page.getByRole("button", { name: "Save" }).click();
  await expect(notice("saved")).toBeVisible();
  const persisted = await page.request.get(`${serve.baseUrl}/api/skills/aoe-managed/review`);
  expect(persisted.ok()).toBe(true);
  expect((await persisted.json()).content).toBe(edited);

  await page.getByRole("button", { name: "+ New skill" }).click();
  await page.getByLabel("New skill directory").fill("new-skill");
  await page.getByLabel("New skill description").fill("Use for new work");
  // The notice can be replaced before it is observed; assert the response and durable state instead.
  const created = page.waitForResponse((r) => r.url().endsWith("/api/skills") && r.request().method() === "POST");
  await page.getByRole("button", { name: "Create" }).click();
  expect((await created).ok()).toBe(true);
  await expect(content).toHaveValue(/name: new-skill/);

  page.once("dialog", (dialog) => void dialog.accept());
  await page.getByRole("button", { name: "Delete" }).click();
  await expect(notice("deleted")).toBeVisible();
  expect((await page.request.get(`${serve.baseUrl}/api/skills/aoe-managed/new-skill`)).status()).toBe(404);
});

test("Skills sharing requires elevation and persists globally across reloads and profiles", async ({
  servePreauthed,
  page,
}) => {
  const serve = servePreauthed;
  const headers = authHeaders(serve);
  const sharing = async (profile: string): Promise<boolean> => {
    const response = await fetch(`${serve.baseUrl}/api/settings?profile=${profile}`, { headers });
    expect(response.ok).toBe(true);
    const settings = (await response.json()) as { skills: { auto_propagate: boolean } };
    return settings.skills.auto_propagate;
  };
  const before = await sharing("default");
  const control = page.getByRole("switch", { name: "Give skills to each Agent" });
  await bootDashboard(page, serve, "/settings/skills");
  await expect(control).toHaveAttribute("aria-checked", String(before));
  await control.click();
  await expect(page.getByRole("dialog", { name: "Confirm passphrase" })).toBeVisible();
  await expect(control).toHaveAttribute("aria-checked", String(before));
  expect(await sharing("default")).toBe(before);

  await confirmPassphraseElevation(page, serve);
  // Elevation does not replay a rejected change.
  expect(await sharing("default")).toBe(before);
  const created = await fetch(`${serve.baseUrl}/api/profiles`, {
    method: "POST",
    headers: { ...headers, "Content-Type": "application/json" },
    body: JSON.stringify({ name: "work" }),
  });
  expect(created.ok).toBe(true);
  expect(await sharing("work")).toBe(before);

  await control.click();
  await expect.poll(() => sharing("default")).toBe(!before);
  await expect.poll(() => sharing("work")).toBe(!before);
  await expect(control).toHaveAttribute("aria-checked", String(!before));
  // Reload through the authenticated root: deep document loads lack the binding header.
  await bootDashboard(page, serve, "/settings/skills");
  await expect(control).toHaveAttribute("aria-checked", String(!before));
  expect(await sharing("work")).toBe(!before);
});

test("read-only Skills retries a failed schema without enabling writes", async ({ serveReadOnly, page }, testInfo) => {
  testInfo.annotations.push({
    type: "fault injection",
    description:
      "Only the first GET /api/settings/schema returns an injected 503; all other requests use the real read-only daemon.",
  });
  await page.route("**/api/settings/schema", (route) => route.fulfill({ status: 503, body: "Schema unavailable" }), {
    times: 1,
  });
  await bootDashboard(page, serveReadOnly, "/settings/skills");
  await expect(page.getByText("Failed to load settings schema.")).toBeVisible();
  const retry = page.getByRole("button", { name: "Retry", exact: true });
  await expect(retry).toBeEnabled();
  await expect(page.getByRole("button", { name: "+ New skill" })).toBeDisabled();
  await testInfo.attach("read-only-skills-retry-enabled", {
    body: await page.screenshot({ fullPage: true, animations: "disabled" }),
    contentType: "image/png",
  });

  const recovered = page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/settings/schema") && response.request().method() === "GET" && response.ok(),
  );
  await retry.click();
  await recovered;
  await expect(page.getByText("Failed to load settings schema.")).toBeHidden();
  await expect(page.getByRole("switch", { name: "Give skills to each Agent" })).toBeDisabled();
  await expect(page.getByRole("button", { name: "+ New skill" })).toBeDisabled();
  await testInfo.attach("read-only-skills-schema-recovered-writes-disabled", {
    body: await page.screenshot({ fullPage: true, animations: "disabled" }),
    contentType: "image/png",
  });
});

// The builtin aoe.web needs no install; disabling it at runtime does not stop the running server.
test.describe("plugins", () => {
  async function webEnabled(handle: ServeHandle): Promise<boolean> {
    const data: { plugins: { id: string; enabled: boolean }[] } = await fetch(`${handle.baseUrl}/api/plugins`, {
      headers: authHeaders(handle),
    }).then((r) => r.json());
    const web = data.plugins.find((p) => p.id === "aoe.web");
    expect(web, "aoe.web must be present in the live registry").toBeTruthy();
    return web!.enabled;
  }
  const webToggle = (page: Page) => page.getByLabel("Enable Web Dashboard");
  // Unchecking aoe.web asks first (#4582); only Turn off sends the request.
  const turnOffWeb = async (page: Page) => {
    await webToggle(page).click();
    await page.getByTestId("web-dashboard-off-confirm").click();
  };

  test("authenticated TCP plugin changes require passphrase elevation and persist after retry", async ({
    servePreauthed,
    page,
  }) => {
    expect(await webEnabled(servePreauthed)).toBe(true);
    await bootDashboard(page, servePreauthed, "/settings/plugins");
    await expect(webToggle(page)).toBeVisible({ timeout: 10_000 });
    await expect(webToggle(page)).toBeChecked();
    await turnOffWeb(page);
    const prompt = page.getByRole("dialog").filter({ hasText: "Confirm passphrase" });
    await expect(prompt).toBeVisible({ timeout: 5_000 });
    expect(await webEnabled(servePreauthed)).toBe(true);
    await expect(webToggle(page)).toBeChecked();

    await confirmPassphraseElevation(page, servePreauthed);
    expect(await webEnabled(servePreauthed)).toBe(true);
    await turnOffWeb(page);
    await expect.poll(() => webEnabled(servePreauthed)).toBe(false);
    await expect(webToggle(page)).not.toBeChecked();
    await expect(prompt).toHaveCount(0);
    // Re-open the SPA through its authenticated root; deep document navigations lack the binding header.
    await bootDashboard(page, servePreauthed, "/settings/plugins");
    await expect(webToggle(page)).not.toBeChecked({ timeout: 10_000 });
  });
});

test("per-profile setting override leaves global state untouched", async ({ serve, page }) => {
  type Settings = { session?: { default_tool?: string | null } };
  const getSettings = (path: string): Promise<Settings> => fetch(`${serve.baseUrl}${path}`).then((r) => r.json());
  const createRes = await fetch(`${serve.baseUrl}/api/profiles`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ name: "work" }),
  });
  expect(createRes.ok).toBeTruthy();

  const sentinel = "claude-code-override-test";
  const globalBefore = await getSettings("/api/settings?layer=machine");
  expect(globalBefore?.session?.default_tool).not.toBe(sentinel);
  expect((await getSettings("/api/profiles/work/settings"))?.session?.default_tool).not.toBe(sentinel);

  const patches: string[] = [];
  page.on("request", (req) => {
    if (req.method() === "PATCH" && req.url().includes("/api/")) patches.push(req.url());
  });
  await page.goto(`${serve.baseUrl}/settings/defaults`);
  const profileSelect = page.getByTestId("settings-profile-picker").locator("select");
  await expect(profileSelect).toBeVisible();
  await profileSelect.selectOption("work");
  await expect(profileSelect).toHaveValue("work");

  // The TextField saves on blur.
  const defaultTool = page.getByRole("textbox", { name: "Default Agent", exact: true });
  await defaultTool.fill(sentinel);
  await defaultTool.blur();
  await expect(async () => {
    expect((await getSettings("/api/profiles/work/settings"))?.session?.default_tool).toBe(sentinel);
  }).toPass({ timeout: 5_000 });

  // The server omits unset fields, so compare as null.
  const globalAfter = await getSettings("/api/settings?layer=machine");
  expect(globalAfter?.session?.default_tool ?? null).toBe(globalBefore?.session?.default_tool ?? null);
  expect(globalAfter?.session?.default_tool ?? null).not.toBe(sentinel);
  // One save naming the profile; the server routes the field to it.
  expect(patches.some((url) => url.endsWith("/api/settings?profile=work"))).toBe(true);
  expect(patches.some((url) => url.endsWith("/api/settings") || url.includes("layer=machine"))).toBe(false);
});
