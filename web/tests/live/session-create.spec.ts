// Creating sessions against a real server: Yolo mode and scratch sessions, plus content search.

import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Locator, Page } from "@playwright/test";
import { test, expect, type ServeHandle } from "../helpers/liveTest";
import { appDirFor, listSessions, resolveAoeBinary, waitForSessions } from "../helpers/aoeServe";
import { postPrompt, startAcpSession, waitForReplayContains, waitForStructuredView } from "../helpers/acp";
import { showMoreOptions } from "../helpers/wizard";

async function openWizard(page: Page, serve: ServeHandle): Promise<Locator> {
  await page.goto(serve.baseUrl);
  await page.getByRole("button", { name: "New session", exact: true }).first().click();
  const wizard = page.locator('[data-testid="session-wizard"]');
  await expect(wizard).toBeVisible({ timeout: 15_000 });
  await showMoreOptions(page);
  return wizard;
}

/** A fresh server has no remembered project; its row opens the picker. */
async function pickScratch(wizard: Locator) {
  await wizard.getByTestId("wizard-project-row").click();
  await wizard.getByRole("button", { name: "Scratch", exact: true }).click();
}

function structuredViewConfig() {
  return ({ home, xdg }: { home: string; xdg: string }) => {
    const config = join(appDirFor(home, xdg, resolveAoeBinary()), "config.toml");
    writeFileSync(config, `${readFileSync(config, "utf8")}\n[acp]\nstructured_view = "structured"\n`);
  };
}

test.describe("wizard", () => {
  test("wizard Yolo mode starts Codex in full-access mode", async ({ page, spawnServe }) => {
    const serve = await spawnServe({
      acp: true,
      extraEnv: { FAKE_ACP_MODE_VIA_CONFIG_OPTION: "codex" },
      seedFn: structuredViewConfig(),
    });
    const wizard = await openWizard(page, serve);
    await pickScratch(wizard);
    await wizard.getByTestId("wizard-agent-row").click();
    await wizard.getByRole("button", { name: "codex", exact: true }).click();
    await wizard.getByRole("button", { name: "Done" }).click();
    const yolo = wizard.getByRole("switch", { name: "Yolo mode" });
    await yolo.click();
    await expect(yolo).toBeChecked();
    await wizard.getByRole("button", { name: /Launch session/ }).click();

    await waitForStructuredView(page);
    await expect(page.getByRole("button", { name: /Agent \(full access\)/ }).first()).toBeVisible({ timeout: 15_000 });
    const sessions = await waitForSessions(serve.baseUrl);
    expect(sessions).toHaveLength(1);
    expect(sessions[0]!.tool).toBe("codex");
    expect(sessions[0]!.yolo_mode).toBe(true);
  });
});

// #1324
test.describe("scratch sessions", () => {
  test("deleting a scratch session removes its scratch dir", async ({ page, spawnServe }) => {
    const profile = "scratch-owner";
    let stallMarker = "";
    const serve = await spawnServe({
      acp: true,
      extraEnv: (home) => ({ FAKE_ACP_STALL_NEW: (stallMarker = join(home, "stall-new")) }),
      seedFn: ({ home, xdg, env }) => {
        for (const args of [
          ["profile", "create", profile],
          ["profile", "default", profile],
        ]) {
          const result = spawnSync(resolveAoeBinary(), args, { env, encoding: "utf8" });
          expect(result.status, result.stderr).toBe(0);
        }
        structuredViewConfig()({ home, xdg });
      },
    });
    const wizard = await openWizard(page, serve);
    await pickScratch(wizard);
    const createPromise = page.waitForResponse(
      (res) => res.url().endsWith("/api/sessions") && res.request().method() === "POST",
    );
    await wizard.getByRole("button", { name: /Launch session/ }).click();
    const createRes = await createPromise;
    expect(createRes.status()).toBe(201);
    expect(((await createRes.json()) as { profile: string }).profile).toBe(profile);
    const [created] = await waitForSessions(serve.baseUrl);
    const projectPath = created!.project_path as string;
    expect(existsSync(projectPath)).toBe(true);
    // Delete during a real unanswered session/new rather than racing an adapter that exits on launch.
    await expect.poll(() => existsSync(stallMarker), { timeout: 15_000 }).toBe(true);

    const row = page.locator("[data-testid='sidebar-session-row']").first();
    await expect(row).toBeVisible({ timeout: 10_000 });
    await row.click({ button: "right" });
    await page.locator("[data-testid='sidebar-context-menu-delete']").click();
    const dialog = page.locator("[data-testid='delete-session-dialog']");
    await expect(dialog).toBeVisible();
    // Trash is the default; only a permanent delete purges the directory.
    await dialog.locator("[data-testid='delete-session-permanent']").click();
    const deletePromise = page.waitForResponse(
      (res) => res.url().endsWith(`/api/workspaces`) && res.request().method() === "DELETE",
    );
    await dialog.getByRole("button", { name: /^Delete$/ }).click();
    const deleteRes = await deletePromise;
    // The marker proves an unanswered session/new, not that launch completion
    // or its reservation is still pending: readiness can precede this request.
    // HTTP 200 can still be partial (row removed, resources retained), so
    // require complete deletion while the agent's request is unanswered.
    expect(deleteRes.ok()).toBe(true);
    const deletion = await deleteRes.json();
    expect(deletion, JSON.stringify(deletion)).toMatchObject({
      status: "deleted",
      deleted: [created!.id],
      kept: [],
      failed: [],
      busy: [],
    });
    expect((deleteRes.request().postDataJSON() as { session_ids: string[] }).session_ids).toEqual([created!.id]);

    await expect.poll(async () => (await listSessions(serve.baseUrl)).length, { timeout: 10_000 }).toBe(0);
    await expect.poll(() => existsSync(projectPath), { timeout: 5_000 }).toBe(false);
  });
});

test("search surfaces a session by its conversation content", async ({ spawnServe }) => {
  // #2515: the token appears only in the prompt, so a hit proves content search.
  const needle = "xyzzycontentneedle";
  const { serve, sessionId } = await startAcpSession(spawnServe, {
    title: "content-search",
  });
  const promptRes = await postPrompt(serve.baseUrl, sessionId, `please remember ${needle} for later`);
  expect(promptRes.status).toBeGreaterThanOrEqual(200);
  expect(promptRes.status).toBeLessThan(300);
  await waitForReplayContains(serve.baseUrl, sessionId, ["user_prompt_sent", "UserPromptSent"]);

  const search = async (q: string) => {
    const res = await fetch(`${serve.baseUrl}/api/sessions/search?q=${q}`);
    return res.ok ? ((await res.json()).results ?? []).map((h: { session_id: string }) => h.session_id) : [];
  };
  await expect.poll(() => search(needle), { timeout: 10_000 }).toContain(sessionId);
  expect(await search("zzznevertypedthis")).toHaveLength(0);
});
