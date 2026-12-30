// Session/workspace trash mocks: the sessions list plus the trash, restore and
// workspace-DELETE endpoints the Trash panel drives.

import { randomUUID } from "node:crypto";
import { expect, type Locator, type Page } from "@playwright/test";
import { mockSessionShellApis, mockStaticApis } from "./apiMocks";
import { sessionResponse } from "./sessions";

export interface TrashSession {
  id: string;
  title?: string;
  trashed: boolean;
  /** Defaults to Stopped when trashed, else Running. */
  status?: string;
  groupPath?: string;
  projectPath?: string;
  branch?: string | null;
  mainRepoPath?: string | null;
  deleteToTrash?: boolean;
  /** A cleanup flag reaches the DELETE only when the session flag and its cleanup_defaults entry are both set. */
  cleanableWorktree?: boolean;
  sandboxed?: boolean;
  pendingTrash?: boolean;
}

interface TrashState extends TrashSession {
  createdAt: string;
  trashedAt: string | null;
  trashLifecycleId: string | null;
  lifecycleGeneration: number;
}

export interface DeleteBody {
  session_ids?: string[];
  force_delete?: boolean;
  delete_worktree?: boolean;
  delete_branch?: boolean;
  delete_sandbox?: boolean;
}

export interface TrashHandle {
  trashedIds: string[];
  restoredIds: string[];
  deletedIds: string[];
  deleteBodies: DeleteBody[];
  /** The `state` scope of each list read, in request order. */
  listScopes: string[];
  failTrash: boolean;
}

export interface TrashMockOptions {
  failDeleteIds?: string[];
  deleteMessages?: Record<string, string[]>;
  /** Trash metadata commits, but relocating the worktree fails with this reason. */
  trashRelocationFailures?: Record<string, string>;
  /** Restore refuses before changing the trashed session. */
  restoreRefusals?: Record<string, string>;
  /** Ids another lifecycle operation holds: reported under `busy`, never deleted. */
  busyDeleteIds?: string[];
  /** Mirror the server's owner-last teardown: reorder ids and abort on the first failure. */
  ownerLast?: boolean;
  /** Slice the sidebar by group_path instead of repo. */
  groupAxis?: boolean;
}

function sessionPayload(s: TrashState) {
  const cleanable = s.cleanableWorktree ?? false;
  const sandboxed = s.sandboxed ?? false;
  return sessionResponse({
    id: s.id,
    title: s.title,
    project_path: s.projectPath,
    group_path: s.groupPath ?? s.projectPath ?? `/tmp/${s.id}`,
    status: s.status ?? (s.trashed ? "Stopped" : "Running"),
    branch: s.branch ?? null,
    main_repo_path: s.mainRepoPath ?? null,
    is_sandboxed: sandboxed,
    has_cleanable_worktree: cleanable,
    has_managed_worktree: false,
    created_at: s.createdAt,
    trashed_at: s.trashedAt,
    trash_lifecycle_id: s.trashLifecycleId,
    lifecycle_generation: s.lifecycleGeneration,
    lifecycle_reservation: s.pendingTrash
      ? {
          op: "trash",
          generation: s.lifecycleGeneration,
          at: new Date(Date.parse(s.createdAt) - 3_600_000).toISOString(),
        }
      : null,
    cleanup_defaults: {
      delete_to_trash: s.deleteToTrash ?? true,
      delete_worktree: cleanable,
      delete_branch: cleanable,
      delete_sandbox: sandboxed,
    },
  });
}

export async function installTrashMocks(
  page: Page,
  sessions: TrashSession[],
  opts: TrashMockOptions = {},
): Promise<TrashHandle> {
  const handle: TrashHandle = {
    trashedIds: [],
    restoredIds: [],
    deletedIds: [],
    deleteBodies: [],
    listScopes: [],
    failTrash: false,
  };
  const createdAt = new Date().toISOString();
  const state = new Map<string, TrashState>(
    sessions.map((s) => [
      s.id,
      {
        ...s,
        createdAt,
        trashedAt: s.trashed ? createdAt : null,
        trashLifecycleId: s.trashed ? randomUUID() : null,
        lifecycleGeneration: s.trashed ? 1 : 0,
      },
    ]),
  );
  const failDelete = new Set(opts.failDeleteIds ?? []);
  const busyDelete = new Set(opts.busyDeleteIds ?? []);
  let revision = 1;

  await mockStaticApis(page);
  await mockSessionShellApis(page);

  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    const scope = new URL(r.request().url()).searchParams.get("state");
    handle.listScopes.push(scope ?? "unscoped");
    const rows = sessions.filter((s) => !handle.deletedIds.includes(s.id)).map((s) => sessionPayload(state.get(s.id)!));
    const scoped = rows.filter(
      (row) => scope === null || scope === "all" || (scope === "trashed") === (row.trashed_at != null),
    );
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": String(revision) },
      json: {
        sessions: scoped,
        workspace_ordering: [],
        trashed_count: rows.filter((row) => row.trashed_at != null).length,
        ...(opts.groupAxis && { sidebar_view: { group_by: "group", sort: "custom" } }),
      },
    });
  });

  for (const s of sessions) {
    for (const [verb, log, trashed] of [
      ["trash", handle.trashedIds, true],
      ["restore", handle.restoredIds, false],
    ] as const) {
      await page.route(`**/api/sessions/${s.id}/${verb}`, (r) => {
        if (r.request().method() !== "POST") return r.fulfill({ status: 400 });
        log.push(s.id);
        if (trashed && handle.failTrash) return r.fulfill({ status: 500, body: "boom" });
        const refusal = !trashed && opts.restoreRefusals?.[s.id];
        if (refusal) {
          return r.fulfill({
            status: 409,
            headers: { "AoE-Error-Code": "worktree_restore_failed" },
            json: { error: "worktree_restore_failed", message: refusal },
          });
        }
        const previous = state.get(s.id)!;
        const next = {
          ...previous,
          trashed,
          pendingTrash: trashed && previous.pendingTrash,
          trashedAt: trashed ? new Date().toISOString() : null,
          trashLifecycleId: trashed ? randomUUID() : null,
          lifecycleGeneration: previous.lifecycleGeneration + 1,
        };
        state.set(s.id, next);
        revision += 1;
        const reason = trashed && opts.trashRelocationFailures?.[s.id];
        return r.fulfill({
          headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": String(revision) },
          json: {
            ...sessionPayload(next),
            ...(reason && { outcome: { relocation: { status: "failed", reason } } }),
          },
        });
      });
    }
  }

  await page.route("**/api/workspaces", (r) => {
    if (r.request().method() !== "DELETE") return r.fulfill({ status: 400 });
    const body = JSON.parse(r.request().postData() || "{}") as DeleteBody;
    handle.deleteBodies.push(body);
    const ids = body.session_ids ?? [];
    // Owner-last: the opener is deleted after its siblings, and the first
    // failure aborts the rest.
    const ordered = opts.ownerLast && ids.length > 0 ? [...ids.slice(1), ids[0]!] : ids;
    const deleted: string[] = [];
    const failed: Array<{ id: string; error: string }> = [];
    const busy: Array<{ id: string; error: string }> = [];
    for (const id of ordered) {
      if (busyDelete.has(id)) {
        busy.push({ id, error: "busy with restore" });
        if (opts.ownerLast) break;
        continue;
      }
      if (failDelete.has(id)) {
        failed.push({ id, error: "worktree locked" });
        if (opts.ownerLast) break;
        continue;
      }
      handle.deletedIds.push(id);
      deleted.push(id);
    }
    // Owner-last teardown answers 500 when nothing was removed; the per-workspace
    // path stays 2xx so a partial keeps its rows without a fetch-error toast.
    if (opts.ownerLast && deleted.length === 0 && failed.length > 0) {
      return r.fulfill({
        status: 500,
        json: { error: "deletion_failed", message: failed.map((f) => f.error).join("; "), failed },
      });
    }
    // Like the server: nothing completed and only Busy blocked it is a 409.
    if (deleted.length === 0 && failed.length === 0 && busy.length > 0) {
      return r.fulfill({
        status: 409,
        json: { error: "lifecycle_busy", message: "Sessions are busy with another operation", busy },
      });
    }
    if (deleted.length > 0) revision += 1;
    return r.fulfill({
      json: {
        status: failed.length || busy.length ? "partial" : "deleted",
        deleted,
        failed,
        busy,
        messages: deleted.flatMap((id) => opts.deleteMessages?.[id] ?? []),
      },
    });
  });

  return handle;
}

export const sessionRows = (page: Page) => page.locator('[data-testid="sidebar-session-row"]');
export const trashToggle = (page: Page) => page.locator('[data-testid="sidebar-trash-toggle"]');
export const trashRows = (page: Page) => page.locator('[data-testid="sidebar-trash-row"]');
export const deleteDialog = (page: Page) => page.locator('[data-testid="delete-session-dialog"]');

/** Open the Trash panel and wait for its rows. */
export async function openTrash(page: Page, count?: number) {
  await trashToggle(page).click();
  if (count !== undefined) await expect(trashRows(page)).toHaveCount(count, { timeout: 10_000 });
  else await expect(trashRows(page).first()).toBeVisible({ timeout: 10_000 });
}

/** Right-click a sidebar row and pick Delete, landing on the confirm dialog. */
export async function openDeleteDialogFromRow(page: Page, row: Locator) {
  await expect(row).toBeVisible({ timeout: 10_000 });
  await row.click({ button: "right" });
  await page.locator('[data-testid="sidebar-context-menu-delete"]').click();
  const dialog = deleteDialog(page);
  await expect(dialog).toBeVisible({ timeout: 5_000 });
  return dialog;
}

/** Click a trashed row's Delete, landing on the permanent-delete dialog. */
export async function openPurgeDialog(page: Page, row: Locator) {
  await expect(row).toBeVisible({ timeout: 10_000 });
  await row.locator('[data-testid="sidebar-trash-purge"]').click();
  const dialog = deleteDialog(page);
  await expect(dialog).toBeVisible({ timeout: 5_000 });
  return dialog;
}

export const confirmDelete = (dialog: Locator) => dialog.getByRole("button", { name: /^Delete$/ }).click();
