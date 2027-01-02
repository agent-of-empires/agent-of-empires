// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useTrashActions } from "../app/useTrashActions";
import { deleteWorkspace, restoreSession, retryTrashSession, trashSession } from "../../lib/api";
import type * as Api from "../../lib/api";
import { toastBus } from "../../lib/toastBus";
import { makeToast } from "../../components/__tests__/toastFixture";
import { trashRecoveryTarget } from "../../lib/trashActions";
import type { Workspace } from "../../lib/types";
import { sessionResponse } from "../../../tests/helpers/sessions";

vi.mock("../../lib/api", async (original) => ({
  ...(await original<typeof Api>()),
  deleteWorkspace: vi.fn(),
  restoreSession: vi.fn(),
  retryTrashSession: vi.fn(),
  trashSession: vi.fn(),
}));

const error = vi.fn();
const info = vi.fn();
const row = sessionResponse({
  id: "a",
  title: "alpha",
  trashed_at: "2026-01-01T00:00:00Z",
  trash_lifecycle_id: "life",
});
const mutation = { session: row, cursor: { epoch: "e", revision: 1 } };

beforeEach(() => {
  vi.resetAllMocks();
  toastBus.handler = makeToast({ error, info });
});
afterEach(() => {
  toastBus.handler = null;
});

function setup(session = row) {
  const deps = {
    sessions: [session],
    activeSessionId: "a",
    setSessionStatus: vi.fn(),
    clearDeletingStatus: vi.fn(),
    applySession: vi.fn(),
    applySessionMutation: vi.fn(),
    leaveActiveSession: vi.fn(),
    refreshSessions: vi.fn(),
    runtimeEpoch: "e",
    readOnly: false,
  };
  return { deps, hook: renderHook(() => useTrashActions(deps)) };
}

describe("useTrashActions", () => {
  it.each([
    ["success", row, "Stopped", info, "Moved to trash"],
    ["failure", null, "Error", error, "Failed to move session to trash"],
  ] as const)("reports a move to Trash's %s and leaves the open Session", async (_n, answer, status, toast, msg) => {
    vi.mocked(trashSession).mockResolvedValue(answer);
    const { deps, hook } = setup();
    await act(() => hook.result.current.moveToTrash([row]));
    expect(deps.leaveActiveSession).toHaveBeenCalled();
    expect(deps.setSessionStatus).toHaveBeenLastCalledWith("a", status);
    expect(toast).toHaveBeenCalledWith(msg);
  });

  it.each([
    ["success", mutation, info, "Session restored"],
    ["failure", null, error, "Failed to restore session"],
  ] as const)("reports a restore's %s", async (_name, answer, toast, message) => {
    vi.mocked(restoreSession).mockResolvedValue(answer);
    const { hook } = setup();
    await act(async () => void (await hook.result.current.restore(["a"])));
    expect(toast).toHaveBeenCalledWith(message);
  });

  it.each([
    ["success", { ok: true, deleted: ["a"] }, info, "Emptied trash"],
    ["failure", { ok: false }, error, "Some trashed sessions could not be deleted"],
  ] as const)("reports emptying the Trash's %s", async (_name, answer, toast, message) => {
    vi.mocked(deleteWorkspace).mockResolvedValue(answer);
    const { hook } = setup();
    await act(() => hook.result.current.emptyTrash([{ sessions: [row] } as Workspace]));
    expect(deleteWorkspace).toHaveBeenCalledWith(["a"], expect.objectContaining({ expected_trash: true }));
    expect(toast).toHaveBeenCalledWith(message);
  });

  it.each([
    ["finished", row, info, "Moved to trash"],
    [
      "unfinished",
      { ...row, lifecycle_reservation: { op: "trash" as const, generation: 0, at: row.created_at } },
      error,
      "Moved to trash",
    ],
  ])("applies a committed retry and reports it %s", async (_name, session, toast, message) => {
    const pending = { ...row, lifecycle_reservation: { op: "trash" as const, generation: 0, at: row.created_at } };
    const committed = { ...mutation, session };
    vi.mocked(retryTrashSession).mockResolvedValue({ outcome: "committed", mutation: committed, message });
    const { deps, hook } = setup(pending);
    await act(() => hook.result.current.retry(trashRecoveryTarget(pending, "e")!));
    expect(deps.applySessionMutation).toHaveBeenCalledWith(committed);
    expect(toast).toHaveBeenCalledWith(message);
  });

  it("refuses a stale retry and says why an unconfirmed one failed", async () => {
    const pending = { ...row, lifecycle_reservation: { op: "trash" as const, generation: 0, at: row.created_at } };
    const target = trashRecoveryTarget(pending, "e")!;
    const { deps, hook } = setup(pending);
    await act(() => hook.result.current.retry({ ...target, epoch: "older" }));
    expect(error).toHaveBeenLastCalledWith("The Trash session changed. Reopen its recovery actions.");
    expect(retryTrashSession).not.toHaveBeenCalled();

    vi.mocked(retryTrashSession).mockResolvedValue({ outcome: "uncertain" });
    await act(() => hook.result.current.retry(target));
    expect(error).toHaveBeenLastCalledWith("Trash retry was not confirmed. Refresh before retrying.");
    expect(deps.refreshSessions).toHaveBeenCalledOnce();
    expect(deps.applySessionMutation).not.toHaveBeenCalled();
  });
});
