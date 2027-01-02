// Sidebar session context menu against a real server: rename, group, delete, trash, fork.

import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { test, expect, type ServeHandle } from "../helpers/liveTest";
import { appDirFor, listSessions, resolveAoeBinary, seedSessionViaAoeAdd } from "../helpers/aoeServe";
import { startAcpSession } from "../helpers/acp";

/** Seed one session, open the dashboard, and wait for its row. */
async function openWithSession(
  page: Page,
  spawnServe: (opts?: { seedFn?: ReturnType<typeof seedSessionViaAoeAdd> }) => Promise<ServeHandle>,
  title: string,
) {
  const serve = await spawnServe({ seedFn: seedSessionViaAoeAdd({ title }) });
  const [session] = await listSessions(serve.baseUrl);
  await page.goto(`${serve.baseUrl}/`);
  const row = page.locator("[data-testid='sidebar-session-row']");
  // Cold parallel servers can paint the first row slowly.
  await expect(row).toContainText(title, { timeout: 10_000 });
  return { serve, sessionId: session!.id, row };
}

const menuItem = (page: Page, name: string) => page.locator(`[data-testid='sidebar-context-menu-${name}']`);
const firstSession = async (serve: ServeHandle) => (await listSessions(serve.baseUrl))[0];

// Fault injection: a real daemon handles the one POST, but its response never reaches the browser.
// This does not claim the daemon succeeded. The browser must retain the unknown outcome.
test("Recreate warns about a lost response without Safari 17.4 APIs or a duplicate POST", async ({
  page,
  spawnServe,
}, testInfo) => {
  const serve = await spawnServe({
    seedFn: (seed) => {
      seedSessionViaAoeAdd({ title: "unknown-recreate" })(seed);
      // Never use the builder's real container engine for this transport-failure fixture.
      for (const runtime of ["docker", "podman"]) {
        writeFileSync(join(seed.shimBin, runtime), "#!/bin/sh\nexit 1\n", { mode: 0o755 });
      }
      const profiles = join(appDirFor(seed.home, seed.xdg, resolveAoeBinary()), "profiles");
      let seeded = false;
      for (const profile of readdirSync(profiles)) {
        const path = join(profiles, profile, "sessions.json");
        if (!existsSync(path)) continue;
        const decoded: unknown = JSON.parse(readFileSync(path, "utf8"));
        if (!Array.isArray(decoded)) throw new Error("Expected a native session registry array");
        const rows: unknown[] = decoded;
        const row = rows.find(
          (candidate): candidate is Record<string, unknown> =>
            candidate !== null &&
            typeof candidate === "object" &&
            "title" in candidate &&
            candidate.title === "unknown-recreate",
        );
        if (row) {
          row.sandbox_info = {
            enabled: true,
            image: "aoe-transport-fixture:local",
            container_name: "aoe-transport-fixture",
            provider: "docker",
          };
          seeded = true;
        }
        writeFileSync(path, JSON.stringify(decoded));
      }
      if (!seeded) throw new Error("Missing Recreate fixture session");
    },
  });
  await page.addInitScript(() => {
    Object.defineProperty(Promise, "withResolvers", { configurable: true, value: undefined });
    Object.defineProperty(AbortSignal, "any", { configurable: true, value: undefined });
    const nativeTimeout = window.setTimeout.bind(window);
    // Scale only the preparation quiet window and its poll cadence, not daemon time or UI state.
    window.setTimeout = ((handler: TimerHandler, delay?: number, ...args: unknown[]) =>
      nativeTimeout(
        handler,
        delay === 1_800_000 ? 1_200 : delay === 300_000 ? 200 : delay,
        ...args,
      )) as typeof window.setTimeout;
  });
  const session = (await listSessions(serve.baseUrl)).find((row) => row.title === "unknown-recreate");
  expect(session?.is_sandboxed).toBe(true);
  const mutationPath = `/api/sessions/${session!.id}/recreate-container`;
  const released = Promise.withResolvers<void>();
  const posts: string[] = [];
  let preparationKey: string | undefined;
  let deliveredToDaemon = false;
  const lookups: string[] = [];
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (path.startsWith("/api/preparations/")) lookups.push(`${request.method()} ${path}`);
  });
  await page.route("**/api/sessions/*/recreate-container", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    posts.push(`${request.method()} ${path}`);
    expect(request.method()).toBe("POST");
    expect(path).toBe(mutationPath);
    preparationKey = request.headers()["aoe-preparation-key"];
    expect(preparationKey).toBeTruthy();
    const response = await route.fetch();
    // The unavailable fixture engine must refuse this exact Session, not return a wrong-ID 404.
    expect(response.status()).toBe(500);
    expect(await response.json()).toMatchObject({ error: "start_failed" });
    deliveredToDaemon = true;
    await released.promise;
    await route.abort().catch(() => {});
  });
  try {
    await page.goto(serve.baseUrl);
    const row = page.getByTestId("sidebar-session-row").filter({ hasText: "unknown-recreate" });
    await expect(row).toBeVisible();
    await row.click({ button: "right" });
    await menuItem(page, "more").click();
    await menuItem(page, "recreate-container").click();
    await page.getByTestId("recreate-container-confirm").click();
    const dialog = page.getByRole("dialog", { name: "Recreate container" });
    await expect(dialog.getByRole("alert")).toContainText(
      "The Recreate outcome is unknown. It may still be running. Inspect the Session before retrying.",
    );
    await expect.poll(() => deliveredToDaemon).toBe(true);
    expect(posts).toEqual([`POST ${mutationPath}`]);
    expect(lookups.length).toBeGreaterThan(0);
    expect(lookups.every((lookup) => lookup === `GET /api/preparations/${encodeURIComponent(preparationKey!)}`)).toBe(
      true,
    );
    await expect(page.getByText("Restarting unknown-recreate on a new container…", { exact: true })).toHaveCount(0);
    await page.screenshot({ path: testInfo.outputPath("recreate-unknown-safari.png"), animations: "disabled" });
  } finally {
    released.resolve();
    await page.unrouteAll({ behavior: "wait" });
  }
});

test.describe("rename (#1220)", () => {
  // #2624: real Claude titles with shell metacharacters used to break.
  test("Enter commits a title with shell metacharacters through PATCH /api/sessions/:id", async ({
    page,
    spawnServe,
  }) => {
    const updated = "Goal: I've fixed the parser, right?";
    const { serve, sessionId, row } = await openWithSession(page, spawnServe, "rename-source");
    await row.click({ button: "right" });
    const patch = page.waitForResponse(
      (res) => res.url().endsWith(`/api/sessions/${sessionId}`) && res.request().method() === "PATCH",
    );
    await menuItem(page, "rename").click();
    const input = page.locator("[data-testid='sidebar-rename-input']");
    await expect(input).toBeVisible();
    await input.fill(updated);
    await input.press("Enter");

    const patchRes = await patch;
    expect(patchRes.ok(), `rename should succeed, got ${patchRes.status()}`).toBe(true);
    expect(patchRes.request().postDataJSON()).toEqual({ title: updated });
    await expect(page.getByText(updated)).toBeVisible({ timeout: 5_000 });
    await expect.poll(async () => (await firstSession(serve))?.title, { timeout: 5_000 }).toBe(updated);
  });
});

test.describe("group edit (#1726)", () => {
  async function saveGroup(page: Page, sessionId: string, value: string, prefilled = "") {
    const patch = page.waitForResponse(
      (res) => res.url().endsWith(`/api/sessions/${sessionId}/group`) && res.request().method() === "PATCH",
    );
    await menuItem(page, "more").click();
    await menuItem(page, "edit-group").click();
    const modal = page.locator("[data-testid='session-group-modal']");
    await expect(modal).toBeVisible();
    const input = modal.locator("[data-testid='session-group-modal-input']");
    await expect(input).toHaveValue(prefilled);
    await input.fill(value);
    await modal.locator("[data-testid='session-group-modal-save']").click();
    const patchRes = await patch;
    expect(patchRes.ok(), `group save should succeed, got ${patchRes.status()}`).toBe(true);
    expect(patchRes.request().postDataJSON()).toEqual({ group: value });
    await expect(modal).toBeHidden();
  }

  // #2624: apostrophes in group paths are accepted.
  test("Save commits a new group, creating it; clearing the field ungroups the session", async ({
    page,
    spawnServe,
  }) => {
    const group = "Sam's Team/imports";
    const { serve, sessionId, row } = await openWithSession(page, spawnServe, "group-edit-new");
    expect((await firstSession(serve))?.group_path).toBe("");
    await row.click({ button: "right" });
    await saveGroup(page, sessionId, group);
    await expect.poll(async () => (await firstSession(serve))?.group_path, { timeout: 5_000 }).toBe(group);
    const groups = (await fetch(`${serve.baseUrl}/api/groups`).then((r) => r.json())) as Array<{ path: string }>;
    expect(groups.map((g) => g.path)).toContain(group);

    // The modal prefills from the session row, which a reload refreshes.
    await page.reload();
    await expect(row).toContainText("group-edit-new", { timeout: 10_000 });
    await row.click({ button: "right" });
    await saveGroup(page, sessionId, "", group);
    await expect.poll(async () => (await firstSession(serve))?.group_path, { timeout: 5_000 }).toBe("");
  });
});

test.describe("delete and trash (#1220, #2489)", () => {
  async function openDeleteDialog(page: Page, row: import("@playwright/test").Locator) {
    await row.click({ button: "right" });
    await menuItem(page, "delete").click();
    const dialog = page.locator("[data-testid='delete-session-dialog']");
    await expect(dialog).toBeVisible();
    return dialog;
  }

  test("Delete permanently fires DELETE /api/workspaces and removes the row", async ({ page, spawnServe }) => {
    const { serve, row } = await openWithSession(page, spawnServe, "delete-me");
    const dialog = await openDeleteDialog(page, row);
    // Trash is the default, so opt into the purge path.
    await dialog.locator("[data-testid='delete-session-permanent']").click();
    const deletePromise = page.waitForResponse(
      (res) => res.url().endsWith(`/api/workspaces`) && res.request().method() === "DELETE",
    );
    await dialog.getByRole("button", { name: /^Delete$/ }).click();

    const deleteRes = await deletePromise;
    expect(deleteRes.ok()).toBe(true);
    await expect.poll(async () => (await listSessions(serve.baseUrl)).length, { timeout: 10_000 }).toBe(0);
    await expect(row).toHaveCount(0, { timeout: 10_000 });
  });

  test("Move to Trash hides the row, Restore brings it back", async ({ page, spawnServe }) => {
    const { serve, sessionId, row } = await openWithSession(page, spawnServe, "trash-me");
    const dialog = await openDeleteDialog(page, row);
    await expect(dialog.locator("[data-testid='delete-session-permanent']")).toBeVisible();
    const trashed = async () => {
      const ss = await listSessions(serve.baseUrl);
      return ss.length === 1 && ss[0]!.trashed_at != null;
    };

    const trashPromise = page.waitForResponse(
      (res) => res.url().endsWith(`/api/sessions/${sessionId}/trash`) && res.request().method() === "POST",
    );
    await dialog.getByRole("button", { name: /^Delete$/ }).click();
    expect((await trashPromise).ok()).toBe(true);
    await expect.poll(trashed).toBe(true);
    await expect(row).toHaveCount(0, { timeout: 10_000 });

    const trashToggle = page.locator("[data-testid='sidebar-trash-toggle']");
    await expect(trashToggle).toHaveAttribute("aria-label", "Trash, 1 session");
    await trashToggle.click();
    const restorePromise = page.waitForResponse(
      (res) => res.url().endsWith(`/api/sessions/${sessionId}/restore`) && res.request().method() === "POST",
    );
    await page.locator("[data-testid='sidebar-trash-restore']").click();
    expect((await restorePromise).ok()).toBe(true);
    await expect.poll(async () => (await listSessions(serve.baseUrl)).length === 1 && !(await trashed())).toBe(true);
    await expect(row).toContainText("trash-me", { timeout: 10_000 });
  });
});

// Fork is gated on the server's `acp_can_fork` (Rust acp_can_fork_tracks_acp_capable_and_fork_strategy);
// this spec checks the resulting child session, not the session/fork handshake.
test.describe("fork", () => {
  test("forks a structured session into a distinct child, parent untouched", async ({ page, spawnServe }) => {
    const title = "fork-source";
    const { serve, sessionId: parentId } = await startAcpSession(spawnServe, { title, tool: "claude" });
    await expect
      .poll(
        async () => {
          const id = (await listSessions(serve.baseUrl)).find((s) => s.id === parentId)?.acp_session_id;
          return typeof id === "string" && id.length > 0;
        },
        {
          timeout: 10_000,
          intervals: [100, 200, 500, 1000],
          message: "parent session should expose acp_session_id before sidebar fork",
        },
      )
      .toBe(true);

    await page.goto(`${serve.baseUrl}/`);
    const row = page.locator("[data-testid='sidebar-session-row']");
    await expect(row).toContainText(title, { timeout: 10_000 });
    await row.click({ button: "right" });
    const menu = page.locator("[data-testid='sidebar-context-menu']");
    await expect(menu).toBeVisible();
    const forkButton = menu.locator("[data-testid='sidebar-context-menu-fork']");
    await expect(forkButton).toBeVisible({ timeout: 10_000 });

    const createPromise = page.waitForResponse(
      (res) => res.url().endsWith("/api/sessions") && res.request().method() === "POST",
    );
    await forkButton.click();
    const createRes = await createPromise;
    expect(createRes.ok(), `fork create failed: ${createRes.status()}`).toBe(true);
    expect(createRes.request().postDataJSON()).toMatchObject({ view: "structured", tool: "claude" });
    const childId: string = (await createRes.json()).id;
    expect(childId).toBeTruthy();
    expect(childId).not.toBe(parentId);

    await expect
      .poll(async () => (await listSessions(serve.baseUrl)).map((s) => s.id), { timeout: 10_000 })
      .toEqual(expect.arrayContaining([parentId, childId]));
    expect((await listSessions(serve.baseUrl)).find((s) => s.id === parentId)?.title).toBe(title);
  });
});
