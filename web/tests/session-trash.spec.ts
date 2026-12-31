import { test, expect, pressShortcut } from "./helpers/mockedTest";
import type { Locator, Page } from "@playwright/test";
import {
  confirmDelete,
  installTrashMocks,
  openDeleteDialogFromRow,
  openPurgeDialog,
  openTrash,
  sessionRows,
  trashRows,
  trashToggle,
} from "./helpers/trashMocks";

test.use({ viewport: { width: 1280, height: 720 } });

// #2530, #2533: sessions on one `repoPath::branch` form one workspace even when
// split across user groups; trash, restore and delete act on the whole workspace.
test.describe("Multi-session workspace trash", () => {
  // The group axis slices the workspace by group_path; the repo axis cannot reproduce #2533.
  const workspace = (
    ...parts: Array<{
      id: string;
      groupPath: string;
      trashed: boolean;
      deleteToTrash?: boolean;
      status?: string;
      cleanableWorktree?: boolean;
    }>
  ) => parts.map((p) => ({ ...p, projectPath: "/tmp/repo", mainRepoPath: "/tmp/repo", branch: "feat/x" }));
  const install = (page: Page, sessions: ReturnType<typeof workspace>, failDeleteIds?: string[]) =>
    installTrashMocks(page, sessions, { groupAxis: true, ownerLast: true, failDeleteIds });

  const affected = (dialog: Locator) => ({
    count: dialog.locator('[data-testid="delete-session-affected-count"]'),
    list: dialog.locator('[data-testid="delete-session-affected-list"]'),
  });

  // #2538: the dialog is workspace-shaped and trash-first when any live session defaults to Trash.
  test("live workspace Delete presents workspace trash scope, trash-first if any session defaults to Trash (#2538)", async ({
    page,
  }) => {
    const handle = await install(
      page,
      workspace(
        { id: "sess-a", groupPath: "alpha", trashed: false, deleteToTrash: false },
        { id: "sess-b", groupPath: "alpha", trashed: false, deleteToTrash: true },
      ),
    );
    await page.goto("/");

    const dialog = await openDeleteDialogFromRow(page, sessionRows(page).first());
    await expect(dialog.locator("#delete-session-dialog-title")).toContainText("Delete Workspace");
    await expect(dialog).toContainText("Move this workspace to Trash?");
    await expect(dialog.locator('[data-testid="delete-session-permanent"]')).toBeVisible();
    await expect(affected(dialog).count).toContainText("all 2 sessions");
    await expect(affected(dialog).list).toContainText("sess-a");
    await expect(affected(dialog).list).toContainText("sess-b");

    await confirmDelete(dialog);
    await expect.poll(() => [...handle.trashedIds].sort(), { timeout: 10_000 }).toEqual(["sess-a", "sess-b"]);
  });

  test("stop, start, and delete on a group slice act only on that row's sessions (#4019)", async ({ page }) => {
    const handle = await install(
      page,
      workspace(
        { id: "sess-a", groupPath: "alpha", trashed: false, status: "Stopped" },
        { id: "sess-b", groupPath: "beta", trashed: false },
        { id: "sess-c", groupPath: "gamma", trashed: false, status: "Stopped" },
        { id: "sess-d", groupPath: "gamma", trashed: false, status: "Stopped" },
      ),
    );
    const lifecycle: string[] = [];
    await page.route(/\/api\/sessions\/[^/]+\/(stop|start)$/, (r) => {
      const [, id, verb] = new URL(r.request().url()).pathname.match(/sessions\/([^/]+)\/(\w+)$/)!;
      lifecycle.push(`${verb} ${id}`);
      return r.fulfill({ json: { id } });
    });
    await page.goto("/");
    // A two-session row is labelled by its branch, so gamma is the row naming neither single session.
    const beta = sessionRows(page).filter({ hasText: "sess-b" });
    const gamma = sessionRows(page).filter({ hasNotText: /sess-[ab]/ });
    const menu = async (row: Locator, item: string) => {
      await expect(row).toBeVisible({ timeout: 10_000 });
      await row.click({ button: "right" });
      await page.locator(`[data-testid="sidebar-context-menu-${item}"]`).click();
    };

    await menu(beta, "stop");
    await page
      .locator('[data-testid="stop-session-dialog"]')
      .getByRole("button", { name: /^Stop$/ })
      .click();
    // Both gamma sessions are stopped, so Start asks which one; the second proves it is not the first.
    await menu(gamma, "start");
    await page.locator('[data-testid="sidebar-context-menu-start-target"]').nth(1).click();
    await expect.poll(() => lifecycle, { timeout: 10_000 }).toEqual(["stop sess-b", "start sess-d"]);

    const dialog = await openDeleteDialogFromRow(page, gamma);
    await expect(affected(dialog).list).not.toContainText("sess-a");
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);

    await confirmDelete(await openDeleteDialogFromRow(page, gamma));
    await expect.poll(() => [...handle.trashedIds].sort(), { timeout: 10_000 }).toEqual(["sess-c", "sess-d"]);
  });

  test("permanently deleting one slice keeps the worktree another slice still uses (#4084)", async ({ page }) => {
    const handle = await install(
      page,
      workspace(
        { id: "sess-a", groupPath: "alpha", trashed: false, deleteToTrash: false, cleanableWorktree: true },
        { id: "sess-b", groupPath: "beta", trashed: false },
      ),
    );
    await page.goto("/");

    const dialog = await openDeleteDialogFromRow(page, sessionRows(page).filter({ hasText: "sess-a" }));
    await expect(dialog.locator('[data-testid="delete-session-shared-worktree"]')).toContainText(
      'Worktree and branch are kept: "sess-b" still uses it.',
    );
    await expect(dialog.locator('[data-testid="delete-session-checkbox-worktree"]')).toHaveCount(0);
    await confirmDelete(dialog);
    await expect
      .poll(() => handle.deleteBodies, { timeout: 10_000 })
      .toEqual([expect.objectContaining({ session_ids: ["sess-a"], delete_worktree: false, delete_branch: false })]);
  });

  test("Escape closes the trash row menu and leaves Trash open", async ({ page }) => {
    await install(page, workspace({ id: "sess-a", groupPath: "alpha", trashed: true }));
    await page.goto("/");
    await openTrash(page);
    await trashRows(page).first().click({ button: "right" });
    const menu = page.getByTestId("sidebar-trash-context-menu");
    await expect(menu).toBeVisible();
    await page.keyboard.down("Escape");
    await expect(menu).toBeHidden();
    // A second keydown without a keyup is a repeat.
    await page.keyboard.down("Escape");
    await page.keyboard.up("Escape");
    await expect(page.getByTestId("sidebar-trash-menu")).toBeVisible();
  });

  test("Escape on a trash menu item returns focus to the button that opened the menu", async ({ page }) => {
    await install(page, workspace({ id: "sess-a", groupPath: "alpha", trashed: true }));
    await page.goto("/");
    await openTrash(page);
    const menu = page.getByTestId("sidebar-trash-context-menu");
    const restore = trashRows(page).first().getByTestId("sidebar-trash-restore");
    await restore.focus();
    // The menu key fires contextmenu on the focused button.
    await restore.evaluate((el) =>
      el.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 200, clientY: 300 })),
    );
    await menu.getByTestId("sidebar-trash-context-menu-open").focus();
    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
    await expect(restore).toBeFocused();

    await trashRows(page)
      .first()
      .click({ button: "right", position: { x: 4, y: 4 } });
    await menu.getByTestId("sidebar-trash-context-menu-open").focus();
    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
    await expect(trashRows(page).first().getByTestId("sidebar-trash-open")).toBeFocused();
    await expect(page.getByTestId("sidebar-trash-menu")).toBeVisible();
  });

  test("permanent Delete purges every session of a trashed workspace (#2530)", async ({ page }) => {
    const handle = await install(
      page,
      workspace(
        { id: "sess-a", groupPath: "alpha", trashed: true },
        { id: "sess-b", groupPath: "beta", trashed: true },
      ),
    );
    await page.goto("/");
    await openTrash(page);

    const dialog = await openPurgeDialog(page, trashRows(page).first());
    await expect(dialog.locator("#delete-session-dialog-title")).toContainText("Delete Workspace");
    await expect(dialog).toContainText("Permanently delete this workspace?");
    await expect(affected(dialog).count).toContainText("all 2 sessions");
    await expect(affected(dialog).list).toContainText("sess-a");
    await expect(affected(dialog).list).toContainText("sess-b");
    await confirmDelete(dialog);

    await expect.poll(() => [...handle.deletedIds].sort(), { timeout: 10_000 }).toEqual(["sess-a", "sess-b"]);
    // One request carries the whole workspace; ordering is covered by the Rust order_workspace_deletion tests.
    expect([...(handle.deleteBodies.at(-1)?.session_ids ?? [])].sort()).toEqual(["sess-a", "sess-b"]);
  });
});

// #3167: Empty Trash confirms with the count and purges each trashed workspace
// with one atomic DELETE.
test.describe("Empty Trash", () => {
  async function confirmEmptyTrash(page: Page) {
    await page.locator('[data-testid="sidebar-trash-empty"]').click();
    const dialog = page.locator('[data-testid="empty-trash-dialog"]');
    await expect(dialog).toBeVisible({ timeout: 5_000 });
    return dialog;
  }

  test("purges every trashed workspace after confirm (#3167)", async ({ page }) => {
    const keptMessage = "Worktree preserved at /tmp/sess-a; 'main' is a default branch of its repository";
    const handle = await installTrashMocks(
      page,
      [
        {
          id: "sess-a",
          branch: "feat/a",
          mainRepoPath: "/tmp/sess-a",
          trashed: true,
          cleanableWorktree: true,
          sandboxed: true,
        },
        { id: "sess-b", branch: "feat/b", mainRepoPath: "/tmp/sess-b", trashed: true },
      ],
      {
        deleteMessages: {
          "sess-a": [keptMessage],
          "sess-b": ["Worktree kept; another session references /tmp/sess-b"],
        },
      },
    );
    await page.goto("/");
    await openTrash(page, 2);

    const dialog = await confirmEmptyTrash(page);
    await expect(dialog).toContainText("Permanently delete 2 trashed sessions? This cannot be undone.");
    await dialog.locator('[data-testid="empty-trash-confirm"]').click();

    await expect.poll(() => [...handle.deletedIds].sort(), { timeout: 10_000 }).toEqual(["sess-a", "sess-b"]);

    // Forced like the TUI, with each workspace's cleanup flags.
    const byId = new Map(handle.deleteBodies.map((b) => [(b.session_ids ?? [])[0], b]));
    expect(byId.get("sess-a")).toMatchObject({
      session_ids: ["sess-a"],
      force_delete: true,
      delete_worktree: true,
      delete_branch: true,
      delete_sandbox: true,
    });
    expect(byId.get("sess-b")).toMatchObject({
      session_ids: ["sess-b"],
      force_delete: true,
      delete_worktree: false,
      delete_branch: false,
      delete_sandbox: false,
    });
    await expect(page.getByText("Emptied trash", { exact: true })).toBeVisible();
    await expect(
      page.getByText(`Files or branches were kept for 2 trash entries. One: ${keptMessage}`, { exact: true }),
    ).toBeVisible();
    await expect(trashRows(page)).toHaveCount(0);
    await expect(trashToggle(page)).toHaveCount(0, { timeout: 10_000 });
  });

  test("a partial failure keeps the failed workspace in Trash and reports one summary (#3167)", async ({ page }) => {
    const handle = await installTrashMocks(
      page,
      [
        { id: "sess-a", branch: "feat/a", mainRepoPath: "/tmp/sess-a", trashed: true },
        { id: "sess-b", branch: "feat/b", mainRepoPath: "/tmp/sess-b", trashed: true },
      ],
      { failDeleteIds: ["sess-b"] },
    );
    await page.goto("/");
    await openTrash(page, 2);

    const dialog = await confirmEmptyTrash(page);
    await dialog.locator('[data-testid="empty-trash-confirm"]').click();

    // Every workspace is still attempted; one summary reports the failure.
    await expect(page.getByTestId("error-line")).toContainText("Some trashed sessions could not be deleted", {
      timeout: 10_000,
    });
    await expect.poll(() => [...handle.deletedIds], { timeout: 10_000 }).toEqual(["sess-a"]);
    expect(handle.deleteBodies.length).toBe(2);
    await expect(trashToggle(page)).toHaveCount(1, { timeout: 10_000 });
  });
});

// Deleting the session you are viewing: the row disappears and the route falls
// back to the dashboard. The dialog's checkbox-to-DELETE-body mapping is
// covered by the DeleteSessionDialog vitest.
test.describe("Delete active session", () => {
  test("deleting the active session removes the row and falls back to /", async ({ page }) => {
    const handle = await installTrashMocks(page, [
      {
        id: "sess-active",
        title: "story-delete-active",
        projectPath: "/tmp/story",
        groupPath: "/tmp",
        trashed: false,
        deleteToTrash: false,
      },
    ]);
    await page.goto("/session/sess-active");
    await expect(page).toHaveURL(/\/session\/sess-active/);

    const row = sessionRows(page).filter({ hasText: "story-delete-active" }).first();
    await confirmDelete(await openDeleteDialogFromRow(page, row));

    await expect.poll(() => handle.deleteBodies.length, { timeout: 10_000 }).toBe(1);
    await expect(page).not.toHaveURL(/\/session\/sess-active/, { timeout: 10_000 });
    await expect(row).toHaveCount(0, { timeout: 10_000 });
  });
});

test("palette Trash shows a failed relocation reason and a refused Restore keeps the row in Trash", async ({
  page,
}) => {
  const reason = "Trash destination is occupied; move those files before retrying";
  const refusal = "Could not restore the worktree: original path is occupied; move it before retrying";
  const handle = await installTrashMocks(
    page,
    [{ id: "blocked-relocation", title: "blocked relocation", trashed: false }],
    {
      trashRelocationFailures: { "blocked-relocation": reason },
      restoreRefusals: { "blocked-relocation": refusal },
    },
  );
  await page.goto("/session/blocked-relocation");
  await expect(sessionRows(page).filter({ hasText: "blocked relocation" })).toBeVisible();
  await pressShortcut(page, "ControlOrMeta+k");
  await page.getByPlaceholder("Search actions, sessions, settings…").fill("Trash blocked relocation");
  await page.keyboard.press("Enter");
  await expect.poll(() => handle.trashedIds).toEqual(["blocked-relocation"]);
  await expect(page.getByText(reason, { exact: true })).toBeVisible();

  await openTrash(page, 1);
  const row = trashRows(page).filter({ hasText: "blocked relocation" });
  await row.getByTestId("sidebar-trash-restore").click();
  await expect.poll(() => handle.restoredIds).toEqual(["blocked-relocation"]);
  await expect(page.getByRole("button", { name: refusal, exact: true })).toBeVisible();
  await expect(row).toBeVisible();
  await expect(sessionRows(page).filter({ hasText: "blocked relocation" })).toHaveCount(0);
  expect(handle.deletedIds).toEqual([]);
});

test("mixed workspace recovery targets only its unfinished Trash member", async ({ page }) => {
  const shared = { projectPath: "/tmp/mixed-recovery", branch: "main", groupPath: "/tmp" };
  const handle = await installTrashMocks(
    page,
    [
      {
        ...shared,
        id: "mixed-pending",
        title: "pending member",
        trashed: true,
        pendingTrash: true,
      },
      { ...shared, id: "mixed-live", title: "live member", trashed: false },
    ],
    { groupAxis: true },
  );
  await page.goto("/session/mixed-live");
  const live = page.getByRole("navigation", { name: "Sessions sidebar" }).locator('a[href="/session/mixed-live"]');
  await expect(live).toBeVisible();
  await openTrash(page);
  const pending = trashRows(page).filter({ hasText: "pending member" });
  await expect(pending).toBeVisible();
  await expect(trashRows(page).filter({ hasText: "live member" })).toHaveCount(0);
  await pending.getByTestId("sidebar-trash-retry").click();
  await expect.poll(() => handle.trashedIds).toEqual(["mixed-pending"]);
  await expect(pending.getByTestId("sidebar-trash-retry")).toBeEnabled();
  await expect(live).toBeVisible();
  await expect(page).toHaveURL(/\/session\/mixed-live/);
  expect(handle.restoredIds).toEqual([]);
  expect(handle.deletedIds).toEqual([]);
  await expect(pending.getByTestId("sidebar-trash-forget")).toHaveCount(0);
  await expect(page).toHaveURL(/\/session\/mixed-live/);
});
