import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../api", () => ({
  trashSession: vi.fn(),
  restoreSession: vi.fn(),
  deleteWorkspace: vi.fn(),
}));

import { deleteWorkspace, restoreSession, trashSession } from "../api";
import {
  deleteWorkspaceSessions,
  keptFilesNotice,
  restoreSessions,
  sessionsSharingWorktree,
  trashedWorkspaceRestoreIds,
  trashSessions,
  workspaceCleanupDefaults,
} from "../trashActions";
import type { SessionResponse, Workspace } from "../types";

const snap = (id: string) => ({ id, title: id }) as unknown as SessionResponse;
const ws = (id: string, sessionIds: string[]) =>
  ({ id, sessions: sessionIds.map((sid) => ({ id: sid })) }) as unknown as Workspace;
const trashMock = vi.mocked(trashSession);
const restoreMock = vi.mocked(restoreSession);
const deleteMock = vi.mocked(deleteWorkspace);

beforeEach(() => {
  trashMock.mockReset();
  restoreMock.mockReset();
  deleteMock.mockReset();
});

afterEach(() => vi.clearAllMocks());

describe("keptFilesNotice", () => {
  it("counts the entries that left something on disk and ignores what was removed", () => {
    const removed = [
      "Worktree removed",
      "Workspace (kept) worktree removed",
      "Branch 'fix/kept-files' deleted",
      "Branch 'b' (retained) deleted",
    ];
    const kept = ["Files at /a and the branch were kept", "Branch 'b' kept; its worktree was preserved"];
    expect(keptFilesNotice([removed])).toBeNull();
    expect(keptFilesNotice([removed, kept])).toBe(kept[0]);
    expect(keptFilesNotice([kept, ["Worktree preserved at /c"]])).toBe(
      `Files or branches were kept for 2 trash entries. One: ${kept[0]}`,
    );
  });
});

describe("trash and restore loops (#2489)", () => {
  const notifier = () => ({ info: vi.fn(), error: vi.fn() });

  it("trashSessions applies snapshots, flags failures, and toasts the aggregate", async () => {
    trashMock.mockImplementation(async (id: string) => (id === "bad" ? null : snap(id)));
    const applySession = vi.fn();
    const onError = vi.fn();
    const notify = notifier();
    expect(await trashSessions(["a", "b"], { applySession, onError, notify })).toBe(true);
    expect(applySession).toHaveBeenCalledTimes(2);
    expect(notify.info).toHaveBeenCalledWith("Moved to trash");
    expect(await trashSessions(["good", "bad"], { applySession, onError, notify })).toBe(false);
    expect(applySession).toHaveBeenCalledTimes(3);
    expect(onError).toHaveBeenCalledExactlyOnceWith("bad");
    expect(notify.error).toHaveBeenCalledWith("Failed to move session to trash");
  });

  it("restoreSessions applies snapshots and toasts the aggregate", async () => {
    restoreMock.mockImplementation(async (id: string) =>
      id === "bad"
        ? { ok: false }
        : { ok: true, mutation: { session: snap(id), cursor: { epoch: "boot", revision: 12n } } },
    );
    const applySessionMutation = vi.fn();
    const notify = notifier();
    expect(await restoreSessions(["a", "b"], { applySessionMutation, notify })).toBe(true);
    expect(applySessionMutation).toHaveBeenCalledTimes(2);
    expect(notify.info).toHaveBeenCalledWith("Session restored");
    expect(await restoreSessions(["bad"], { applySessionMutation, notify })).toBe(false);
    expect(notify.error).toHaveBeenCalledWith("Failed to restore session");
  });

  it("toasts a worktree restore refusal without applying a mutation for that session", async () => {
    const message = "Could not restore the worktree: original path is occupied; move it before retrying";
    const mutation = { session: snap("a"), cursor: { epoch: "boot", revision: 12n } };
    restoreMock.mockResolvedValueOnce({ ok: true, mutation }).mockResolvedValueOnce({ ok: false, message });
    const applySessionMutation = vi.fn();
    const notify = notifier();

    expect(await restoreSessions(["a", "b"], { applySessionMutation, notify })).toBe(false);
    expect(applySessionMutation).toHaveBeenCalledExactlyOnceWith(mutation);
    expect(notify.error).toHaveBeenCalledExactlyOnceWith(message);
    expect(notify.info).not.toHaveBeenCalled();
  });

  it("surfaces the warnings of a landed trash or restore", async () => {
    const warned = { ...snap("a"), warnings: ["submodule x is not repointed"] } as SessionResponse;
    trashMock.mockResolvedValue(warned);
    restoreMock.mockResolvedValue({
      ok: true,
      mutation: { session: warned, cursor: { epoch: "boot", revision: 12n } },
    });
    const notify = notifier();
    await trashSessions(["a"], { applySession: vi.fn(), onError: vi.fn(), notify });
    await restoreSessions(["a"], { applySessionMutation: vi.fn(), notify });
    expect(notify.info.mock.calls.filter(([m]) => m === "submodule x is not repointed")).toHaveLength(2);
  });
});

describe("trashedWorkspaceRestoreIds (#2593)", () => {
  it("restores trashed members without targeting a live sibling", () => {
    const first = ws("w1", ["a", "b"]);
    first.sessions[0]!.trashed_at = "2026-01-01T00:00:00Z";
    const workspaces = [first, ws("w2", ["c"])];
    expect(trashedWorkspaceRestoreIds(workspaces, "a")).toEqual(["a"]);
    expect(trashedWorkspaceRestoreIds(workspaces, "c")).toEqual([]);
    expect(trashedWorkspaceRestoreIds(workspaces, "orphan")).toEqual(["orphan"]);
  });
});

describe("deleteWorkspaceSessions (#2536)", () => {
  const ok = (over: { deleted?: string[]; failed?: { id: string; error: string }[]; messages?: string[] } = {}) => ({
    ok: true as const,
    ...over,
  });
  const sessions = (...ids: string[]) => ids.map((id) => ({ id }) as unknown as SessionResponse);
  const deps = () => ({
    setStatus: vi.fn(),
    clearDeleting: vi.fn(),
    purgeLocal: vi.fn(),
    navigateHome: vi.fn(),
    notify: { info: vi.fn(), error: vi.fn() },
  });

  it("keeps retained sessions and clears only their deletion progress", async () => {
    deleteMock.mockResolvedValue(ok({ deleted: ["a"], failed: [] }));
    const d = deps();

    await deleteWorkspaceSessions(sessions("a", "b"), {}, null, d);

    expect(d.purgeLocal).toHaveBeenCalledTimes(1);
    expect(d.purgeLocal).toHaveBeenCalledWith("a");
    expect(d.setStatus).not.toHaveBeenCalledWith("b", "Error");
    expect(d.clearDeleting).toHaveBeenCalledExactlyOnceWith(sessions("b"));
    expect(d.notify.info).toHaveBeenCalledWith("Some selected sessions changed and were not deleted");
  });

  it("flags every session Error and does not navigate when the call fails", async () => {
    deleteMock.mockResolvedValue({ ok: false, error: "dirty" });
    const d = deps();

    await deleteWorkspaceSessions(sessions("a", "b"), {}, "b", d);

    expect(d.purgeLocal).not.toHaveBeenCalled();
    expect(d.navigateHome).not.toHaveBeenCalled();
    expect(d.setStatus).toHaveBeenCalledWith("a", "Error");
    expect(d.setStatus).toHaveBeenCalledWith("b", "Error");
    expect(d.notify.error).toHaveBeenCalledWith("dirty");
  });

  it("reports a Busy sibling distinctly after another session was deleted", async () => {
    deleteMock.mockResolvedValue({
      ok: true,
      deleted: ["a"],
      failed: [],
      busy: [{ id: "b", error: "busy with restore" }],
    });
    const d = deps();

    const result = await deleteWorkspaceSessions(sessions("a", "b"), {}, null, d);

    expect(d.purgeLocal).toHaveBeenCalledExactlyOnceWith("a");
    expect(d.setStatus).not.toHaveBeenCalledWith("b", "Error");
    expect(d.clearDeleting).toHaveBeenCalledWith([expect.objectContaining({ id: "b" })]);
    expect(d.notify.error).toHaveBeenCalledWith(expect.stringContaining("busy with another operation"));
    expect(d.notify.info).not.toHaveBeenCalled();
    expect(result.busy).toEqual([{ id: "b", error: "busy with restore" }]);
    expect(result.kept).toEqual([]);
  });

  it("does not mark rows Error when the whole batch is Busy", async () => {
    deleteMock.mockResolvedValue({ ok: false, error: "busy", busy: [{ id: "a", error: "busy" }] });
    const d = deps();

    await deleteWorkspaceSessions(sessions("a"), {}, null, d);

    expect(d.setStatus).not.toHaveBeenCalledWith("a", "Error");
    expect(d.clearDeleting).toHaveBeenCalledTimes(1);
    expect(d.notify.error).toHaveBeenCalledWith(expect.stringContaining("busy with another operation"));
  });

  it("reports a partial failure: purges the deleted id, flags the failed one Error", async () => {
    deleteMock.mockResolvedValue(ok({ deleted: ["a"], failed: [{ id: "b", error: "boom" }] }));
    const d = deps();

    await deleteWorkspaceSessions(sessions("a", "b"), {}, null, d);

    expect(d.purgeLocal).toHaveBeenCalledTimes(1);
    expect(d.purgeLocal).toHaveBeenCalledWith("a");
    expect(d.setStatus).toHaveBeenCalledWith("b", "Error");
    expect(d.notify.error).toHaveBeenCalledWith("Some sessions could not be deleted");
  });
});

describe("workspaceCleanupDefaults (#3167)", () => {
  const s = (over: Partial<SessionResponse>, worktree = false, branch = false, sandbox = false): SessionResponse =>
    ({
      has_cleanable_worktree: false,
      is_sandboxed: false,
      cleanup_defaults: { delete_worktree: worktree, delete_branch: branch, delete_sandbox: sandbox },
      ...over,
    }) as unknown as SessionResponse;
  const flags = (delete_worktree: boolean, delete_branch: boolean, delete_sandbox: boolean) => ({
    delete_worktree,
    delete_branch,
    delete_sandbox,
  });

  it.each<[string, SessionResponse[], ReturnType<typeof flags>]>([
    ["empty", [], flags(false, false, false)],
    ["no cleanable worktree suppresses worktree/branch", [s({}, true, true)], flags(false, false, false)],
    [
      "a cleanable worktree honors the defaults",
      [s({ has_cleanable_worktree: true }, true, true)],
      flags(true, true, false),
    ],
    ["sandbox gates on is_sandboxed", [s({ is_sandboxed: true }, false, false, true)], flags(false, false, true)],
    [
      "any session opting in flips the flag",
      [s({ has_cleanable_worktree: true }, true), s({ is_sandboxed: true }, false, false, true)],
      flags(true, false, true),
    ],
  ])("%s", (_name, sessions, expected) => {
    expect(workspaceCleanupDefaults(sessions)).toEqual(expected);
  });
});

describe("sessionsSharingWorktree (#4084)", () => {
  const at = (id: string, project_path: string, has_cleanable_worktree = false) =>
    ({ id, project_path, has_cleanable_worktree }) as unknown as SessionResponse;

  it("finds unselected sessions in or under a worktree the selection would clean up", () => {
    const owner = at("owner", "/wt/feat/", true);
    const all = [
      owner,
      at("same", "/wt/feat"),
      at("nested", "/wt/feat/sub"),
      at("prefix", "/wt/feature"),
      at("other", "/repo"),
    ];
    expect(sessionsSharingWorktree([owner], all).map((s) => s.id)).toEqual(["same", "nested"]);
    expect(sessionsSharingWorktree([owner, all[1]!, all[2]!], all)).toEqual([]);
    expect(sessionsSharingWorktree([at("plain", "/wt/feat")], all)).toEqual([]);
  });
});
